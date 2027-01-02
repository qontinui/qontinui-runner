//! Durable, backend-owned terminal-session lifecycle registry, keyed by
//! `claudeSessionId`.
//!
//! ## Problem
//!
//! The frontend grid previously tracked "which Claude sessions exist and
//! which zone each belongs to" in a `localStorage` snapshot. That snapshot
//! is fragile: it duplicates sessions across restarts (a fresh terminal id
//! per launch keys a new row), and it can't observe a session that died
//! while the UI wasn't looking. The result is ghost / duplicate session
//! tiles in the grid.
//!
//! ## Fix
//!
//! Make the runner backend the source of truth. Each terminal that hosts a
//! Claude session records a [`TerminalSessionRecord`] keyed by the *stable*
//! `claude_session_id`. Re-opening the same Claude session (same id) updates
//! the existing record in place rather than appending a duplicate — the
//! structural dedup-by-key is what kills the duplicate-session bug. A slow
//! liveness poll ([`classify`]) lazily flips dead sessions to `closed`,
//! never closing on uncertainty.
//!
//! ## Storage
//!
//! Mirrors [`crate::session::pane_store::PaneSessionStore`]: a single JSON
//! file at `<.qontinui>/runner/terminal-sessions.json` (an object map
//! `claude_session_id -> record`), rewritten atomically via temp-file +
//! rename. Missing / corrupt file → empty map (a fresh registry is the safe
//! default; the poll re-discovers live sessions).
//!
//! Durability is a **write-ahead log of per-record deltas** compacted into that
//! snapshot — see [`LifecycleDelta`] and [`SessionLifecycleStore::compact`].
//!
//! ## Durability scope — PROCESS crash, not power loss
//!
//! The WAL survives the runner process dying: an appended line is one
//! `write_all` into an append-mode handle, so a crash can only truncate the
//! tail (which [`replay_wal`] drops), and compaction writes the snapshot before
//! truncating the log, so a crash in between replays deltas the snapshot
//! already holds — idempotent.
//!
//! It is deliberately NOT power-loss durable. Appends are **not `fsync`ed**:
//! they sit in the OS page cache, so a host power cut or kernel panic can lose
//! recently appended deltas even though the `write_all` returned. That is the
//! accepted trade — an `fsync` per mutation would put a disk flush back on the
//! terminal spawn path, which is exactly the cost this design removed, and the
//! failure mode is bounded (a session record loses at most its latest state and
//! the liveness poll re-discovers live sessions). Do not read the crash-safety
//! ordering above as a power-loss guarantee.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, warn};

use crate::session::observation_epoch::{ObservationEpoch, Observed};
use crate::session::restore_record_emitter::RestoreRecordEmitter;
use crate::session::run_record_emitter::{
    begin_next_interval, begin_run_if_due, boot_restore_boundary, carry_boot_resume_facts,
    claim_start, end_evicted_run, end_run_if_due, process_boot_ms, valid_first_command,
    PendingSpawn, RunAccounting, RunEvent, RunRecordEmitter, SpawnFacts,
};
use crate::session::run_seq_counter::RunSeqCounter;
use crate::session::snapshot_history::{SnapshotHistory, SnapshotSession, TranscriptProbe};

mod identity_cas;
pub use identity_cas::{IdentityCas, RekeyOutcome, SuccessorOutcome};
pub(crate) mod run_ends;
use run_ends::{carry_owed_ends, owe_end_of_closed, OwedEnd, RunEndHolds, OWED_END_RETENTION_MS};
mod running_id_adoption;
pub use running_id_adoption::{AdoptionGuard, OpenConfirmed};

/// The runner's own app-data root, `~/.qontinui/runner`, keeping the existing
/// "." fallback for a home-less environment. Base for the instance-scoped
/// path helpers below.
fn runner_dir() -> PathBuf {
    qontinui_runner_lib::ambient::runner_dir_or_cwd()
}

/// Canonical, instance-scoped lifecycle-store path — the single source of
/// truth every consumer must resolve through (boot writer, fleet publishers,
/// message poller, session bus, the test-fixture control routes).
///
/// - Primary (`instance::data_subdir() == None`) → the legacy UNSCOPED
///   `~/.qontinui/runner/terminal-sessions.json`, byte-for-byte identical to
///   the pre-fix primary path, so its crash-recovery reattach is unchanged.
/// - Named/temp secondary → `~/.qontinui/runner/instance-<name>/terminal-sessions.json`.
///
/// This replaces the previous API-PORT keying. Temp-runner ports (9877-9899)
/// are RECYCLED across unrelated spawns, so a fresh runner on a reused port
/// used to `open()` the previous occupant's `terminal-sessions-<port>.json`
/// and auto-restore its foreign PTYs. The durable instance identity is unique
/// per spawn and stable per named runner, so no such inheritance is possible.
/// Mirrors the #788 `window-assignments` convention (scope the DIRECTORY via
/// `instance::scope_path`, keep the filename plain) and reuses its fail-closed
/// `instance-unnamed-<port>` quarantine for free.
pub fn store_path() -> PathBuf {
    crate::instance::scope_path(&runner_dir()).join("terminal-sessions.json")
}

/// Canonical, instance-scoped snapshot-history path, sibling to
/// [`store_path`]: primary →
/// `~/.qontinui/runner/session-restore/session-snapshots.jsonl`; secondary →
/// `~/.qontinui/runner/instance-<name>/session-restore/session-snapshots.jsonl`.
///
/// DELIBERATELY re-derives the `session-restore/` segment under the scoped
/// base rather than calling `crate::session::claude_hook::session_restore_dir()`:
/// that dir is ALSO the Claude SessionStart-hook materialization dir and must
/// stay UNSCOPED (scoping it globally would move hook delivery — out of scope).
/// Do NOT "consolidate" the two into one call.
pub fn snapshot_history_path() -> PathBuf {
    crate::instance::scope_path(&runner_dir())
        .join("session-restore")
        .join("session-snapshots.jsonl")
}

/// Closed records older than this are pruned (24h in millis).
pub(crate) const CLOSED_RETENTION_MS: i64 = 86_400_000;
/// Open records not seen for this long are pruned (7d in millis).
const OPEN_STALE_MS: i64 = 604_800_000;

/// The raw close reason the run ledger reports for a stale OPEN record the
/// prune deletes (its end is its last sighting).
pub const PRUNED_STALE_OPEN_CLOSE_REASON: &str = "pruned-stale-open";
/// A record closed with reason `"pty-exit"` (its PTY died) is still restorable
/// when it closed within this long of the registry's LAST MOMENT OF LIFE (the
/// restore anchor — see [`restore_admissible`]), NOT of wall-clock now: a
/// graceful stop stamps every close at the shutdown instant, so a rebuild of
/// any length still restores them. A close further back than the window, or
/// a reason outside the restorable three (`pty-exit`, `poll-dead`,
/// `launch-failed`) — an explicit user close, say — is NOT restorable. 10
/// minutes in millis.
///
/// A runner shutdown no longer writes these rows: `TerminalManager::close_all`
/// latches shutdown, and `terminal_session_record_close` then refuses a
/// `pty-exit`, so a shutdown leaves its rows `open` by construction. Before the
/// latch the webview's `handleExit` could close every live PTY's row at the
/// shutdown instant (plan
/// `2026-10-28-force-exited-runner-restore-set-follow-ups` Phase 2's verdict,
/// coord finding `9d26f909`), which is
/// why a close stamped that way is still admitted here: rows written by a
/// pre-latch runner are in the store.
pub const RESTORABLE_PTY_EXIT_MS: i64 = 600_000;
/// A record closed with reason `"poll-dead"` (the liveness poll saw a live
/// shell with zero descendants for several consecutive idle ticks) is still
/// restorable when it closed within this long of the registry's LAST MOMENT OF
/// LIFE (the restore anchor — see [`restore_admissible`]), not of wall-clock
/// now. A `poll-dead` close is far less
/// certain than a `pty-exit` (the shell pty is, by definition, still alive —
/// the session was merely idle between tool calls), so an immediate restart
/// should bring it back rather than silently drop it. Beyond the window it is
/// NOT restorable (a genuinely abandoned session should not resurrect days
/// later). 10 minutes in millis.
const RESTORABLE_POLL_DEAD_MS: i64 = 600_000;
/// A record closed with reason `"launch-failed"` (its pane's Claude CLI never
/// launched, [`crate::terminal::launch_failure`]) is restorable within this
/// long of the restore anchor, exactly like `"poll-dead"`: nothing ran, so the
/// conversation is as it was, and an immediate restart should bring it back.
/// 10 minutes in millis.
const RESTORABLE_LAUNCH_FAILED_MS: i64 = 600_000;
/// Anchored-recency grace for `state == "open"` rows in
/// [`SessionLifecycleStore::restorable_records`]. An open row is restorable
/// iff `anchor - last_seen_at <= grace`, where `anchor` is the EARLIER of
/// the registry's LAST MOMENT OF LIFE (max of every row's `last_seen_at` /
/// `closed_at`, plus the prior shutdown marker's `at`) and the OBSERVATION
/// EPOCH — the last poll tick whose process snapshot succeeded
/// ([`crate::session::observation_epoch`]; see [`RestoreAnchors`]).
///
/// A row's `last_seen_at` only advances when a SUCCESSFUL poll tick touches
/// it, so its staleness is evidence of death only while the poll could see.
/// A stretch of failed snapshots freezes every stamp; measuring against the
/// last observation keeps that unobservable stretch from reading as "dead"
/// (the 2026-10-27 force-exit stranded 64 of 65 sessions that way: no touch
/// landed for 77 minutes before the clean marker). Recency relative to the
/// anchor — not wall-clock now — survives arbitrary downtime: a crash
/// followed by an hours-later boot still restores the rows that were fresh
/// when the previous process last looked, while a multi-day ghost row (one
/// successful ticks kept NOT finding alive) stays excluded on EVERY boot
/// kind. 10 minutes in millis (matches the close-grace windows).
pub(crate) const RESTORABLE_OPEN_ANCHOR_GRACE_MS: i64 = 600_000;
/// Number of consecutive claude-absent ticks a *live* shell (`Some(true)` with
/// no Claude in its inclusive subtree) must accumulate before the poll closes
/// it `poll-dead`. A live Claude in the subtree is KeepAlive immediately and
/// never reaches this debounce. The debounce only governs the claude-absent
/// case: it absorbs a transient process-snapshot miss and gives an in-flight
/// relaunch a window, so a momentary blip doesn't drop a session. Requiring
/// several ticks (≈ N × 45s poll interval) only closes shells that are
/// claude-absent for an extended, unambiguous stretch (operator quit claude;
/// bare shell lingers). A `Some(false)` (pty actually dead) shell still closes
/// immediately — that path is unambiguous and bypasses this debounce entirely.
const LIVE_SHELL_DEAD_TICKS: u32 = 3;
/// Number of consecutive NO-MATCHING-TERMINAL ticks an open record must
/// accumulate before the poll closes it `"no-terminal"`. A record whose
/// terminal id (and fallback triple) matches nothing in THIS instance for
/// many consecutive ticks is not "uncertainty" — it is an orphan (e.g. a
/// stale ghost row inherited from a previous process) that would otherwise
/// stay `open` for up to 7 days and re-qualify for restore at every boot.
/// The close fires on tick N+1 (≈ 4 ticks × 45s ≈ 3 min), debounced so a
/// just-created record whose terminal is still registering never closes.
/// `"no-terminal"` is automatically NON-restorable: the restore grace match
/// only covers `"pty-exit"` / `"poll-dead"`.
const NO_TERMINAL_ORPHAN_TICKS: u32 = 3;

/// The provider every pre-provider-aware record is assumed to belong to. Used
/// as the `#[serde(default)]` for [`TerminalSessionRecord::provider`]: existing
/// on-disk records have no `provider` field and are all Claude today.
pub const DEFAULT_PROVIDER: &str = "claude";

/// `#[serde(default)]` source for [`TerminalSessionRecord::provider`].
fn default_provider() -> String {
    DEFAULT_PROVIDER.to_string()
}

/// Authoritative origin: the runner KNOWS the session id exactly (pre-pinned
/// `--session-id`, lifted from a typed flag, or a provider hook POSTed it).
pub const ORIGIN_AUTHORITATIVE: &str = "authoritative";
/// Reconciled origin: the id was recovered by a backstop and may name a foreign
/// session — restore treats it conservatively.
pub const ORIGIN_RECONCILED: &str = "reconciled";
/// Observed origin: a claude-process-start-anchored, uniquely-correlated
/// transcript bind — the transcript proves the session exists, so restore
/// treats a CONFIRMED observed row the same as confirmed authoritative
/// (auto-resume-eligible), unlike the conservative `reconciled`/mtime guess.
pub const ORIGIN_OBSERVED: &str = "observed";

/// The `zone_index` sentinel for "this session sits in no zone".
///
/// It carries TWO meanings and the writer decides which: the frontend writes it
/// to ASSERT that a tab was dragged out of every zone (past the 9-zone ceiling a
/// live tab is genuinely unassigned), while a backstop that simply has no view
/// of the grid means "unknown". Only the asserting writer may persist it —
/// [`crate::session::reconcile`] carries the terminal's existing zone forward
/// instead, because an unknown that overwrites a known value is not a default,
/// it is data loss. Mirrors `UNZONED_INDEX` in `src/components/terminal/sessionRecordArgs.ts`.
pub const UNZONED_ZONE_INDEX: i32 = -1;

/// Normalize a possibly-legacy `origin` value to the current vocabulary. Maps
/// the pre-migration `bind_origin` values (`"pinned"`→`"authoritative"`,
/// `"guessed"`→`"reconciled"`) and passes the new values through unchanged —
/// including `"observed"`, which has no legacy alias and falls through the `_`
/// arm verbatim. Any other string is left verbatim (forward-compat: a value
/// this build doesn't know is not silently rewritten). Returns `None` for
/// `None`.
fn normalize_origin(origin: Option<String>) -> Option<String> {
    origin.map(|o| match o.as_str() {
        "pinned" => ORIGIN_AUTHORITATIVE.to_string(),
        "guessed" => ORIGIN_RECONCILED.to_string(),
        _ => o,
    })
}

// ---------------------------------------------------------------------------
// `close_reason` vocabulary — every value a runner writer records.
//
// The two FRONTEND reasons arrive through the `terminal_session_record_close`
// Tauri command (`FrontendSessionCloseReason` in
// `src/components/terminal/sessionRecordArgs.ts`); the rest are minted by the
// backend alone. `crate::session::stop_reason` maps each of these to a stop
// code, a next action and glossary terms, and renders any other string as
// `unknown` with the raw value — so a writer that records a new reason must
// add it here AND there, or it surfaces as `unknown`, never as a guess.
// ---------------------------------------------------------------------------

/// The operator closed the session's tab (frontend).
pub const CLOSE_REASON_EXPLICIT: &str = "explicit";
/// The session's process exited while its tab was live (frontend).
pub const CLOSE_REASON_PTY_EXIT: &str = "pty-exit";
/// The liveness poll found no agent in the terminal for the full debounce.
pub const CLOSE_REASON_POLL_DEAD: &str = "poll-dead";
/// A tile a restore brought back terminal-only idled out with no agent — see
/// [`close_reason_for_dead_shell`].
pub const CLOSE_REASON_TERMINAL_ONLY_IDLE: &str = "terminal-only-idle";
/// A provisional record whose provider never started (a bare shell).
pub const CLOSE_REASON_NEVER_STARTED: &str = "never-started";
/// The record's terminal no longer exists (an orphan row).
pub const CLOSE_REASON_NO_TERMINAL: &str = "no-terminal";
/// An UNCONFIRMED record evicted when a new session bound its terminal.
pub const CLOSE_REASON_SUPERSEDED: &str = "superseded";
/// A CONFIRMED record retired because its terminal now hosts a newer
/// confirmed session.
pub const CLOSE_REASON_SUPERSEDED_TERMINAL_REUSE: &str = "superseded-terminal-reuse";
/// The orchestration loop could not bind its worker and tore it down
/// (`orchestration_loop::ai_session_executor::teardown_unbound_worker`).
pub const CLOSE_REASON_WORKER_BIND_FAILED: &str =
    "orchestration dispatch could not bind the worker";
/// A death close (`poll-dead` / `pty-exit`) of a pane whose Claude CLI never
/// launched, rewritten on positive evidence by
/// `terminal::launch_failure::close_reason_for_launch` (plan
/// `2026-11-10-migration-holds-for-missing-claude-cli`, D3). Restorable.
/// `terminal::launch_failure::LAUNCH_FAILED` is this constant.
pub const CLOSE_REASON_LAUNCH_FAILED: &str = "launch-failed";

/// [`TerminalSessionRecord::wind_down_outcome`] — the graceful exit landed and
/// the pane was closed.
pub const WIND_DOWN_CLOSED: &str = "closed";
/// [`TerminalSessionRecord::wind_down_outcome`] — `claude` outlived the
/// graceful-exit deadline. Nothing was killed; the session is STILL RUNNING.
pub const WIND_DOWN_EXIT_STUCK: &str = "exit_stuck";
/// [`TerminalSessionRecord::wind_down_outcome`] — `claude` left, but the pane
/// could not be proven clear at the moment of the close, so the tab was left
/// open (see `terminal::graceful_exit::CloseTabResult`).
pub const WIND_DOWN_CLOSE_REFUSED: &str = "close_refused";
/// [`TerminalSessionRecord::wind_down_outcome`] — the close was attempted and
/// what it achieved is NOT known. Distinct from
/// [`WIND_DOWN_CLOSE_REFUSED`], which is the positive statement that the pane
/// was left untouched.
pub const WIND_DOWN_CLOSE_UNKNOWN: &str = "close_unknown";
/// [`TerminalSessionRecord::wind_down_outcome`] — the pane was not in a state
/// where `/exit` was safe to submit, or the write failed. Nothing was closed,
/// but the pane MAY have been written to (see
/// `terminal::graceful_exit::GracefulExitOutcome::Refused`), which is why this
/// is recorded rather than treated as a non-event.
pub const WIND_DOWN_NOT_ATTEMPTED: &str = "exit_not_submitted";
/// [`TerminalSessionRecord::wind_down_outcome`] — a live `claude` was in the
/// pane and the executor presented no close authority, so the primitive
/// refused before typing anything (plan
/// `2026-10-28-one-session-lifecycle-authority`, Phase 14 / R0a). Nothing was
/// written and nothing was closed. The session is STILL RUNNING.
///
/// What the DRAIN arm records on every live session: it presents no authority.
/// The closer of finished sessions (`session::closing`) presents one, made from
/// its own decision, and is not refused here. It is the read-back that the gate
/// is armed on a box that restarted into it.
pub const WIND_DOWN_NO_CLOSE_AUTHORITY: &str = "no_close_authority";

/// [`TerminalSessionRecord::wind_down_arm`] — the close was made by the
/// executor's DRAIN arm: coord held this device drained.
pub const WIND_DOWN_ARM_DRAIN: &str = "drain";
/// [`TerminalSessionRecord::wind_down_arm`] — the close was made by the closer
/// of finished sessions (`session::closing`), with no drain involved.
pub const WIND_DOWN_ARM_FINISHED_CLOSE: &str = "finished_close";

/// Restore tier: the session was brought back with `claude --resume` and the
/// provider handshake landed — the transcript continues.
pub const RESTORE_TIER_RESUMED: &str = "resumed";
/// Restore tier: only the PTY/terminal came back (no transcript to resume, or
/// resume was deliberately not attempted). The tile exists; the conversation
/// does not.
pub const RESTORE_TIER_TERMINAL_ONLY: &str = "terminal-only";
/// Restore tier: a resume was attempted for this record and did not land.
pub const RESTORE_TIER_FAILED: &str = "failed";

/// How long a `restore_pending_at` marker may stand before the rendered verdict
/// stops calling the restore "in flight" and starts calling it timed out.
///
/// Derived from the frontend's own resume-verification budget, which is the
/// only thing that can legitimately hold the marker open. `typeResumeAndVerify`
/// (`src/components/terminal/resumeVerification.ts`) spends at most
/// `attempts` (2) x `waitForClaudeHandshake`'s `timeoutMs` (15 s) plus the
/// inter-attempt `settleMs` pauses — the file's own header calls it the
/// "~31 s scrollback poll" budget. The backend's liveness poll, whose
/// `PollAction::KeepAlive` arm self-heals a stale marker via
/// [`SessionLifecycleStore::clear_restore_pending`], runs on a 3 s cadence on
/// top of that.
///
/// Five minutes is roughly an order of magnitude above that ~31 s worst case,
/// which is deliberate: the cost of being too GENEROUS is a marker that reads
/// "pending" for a few extra minutes, while the cost of being too tight is
/// calling a slow-but-live restore a failure. A loaded box has been measured
/// taking 10 s for a single local `/health` probe, so the margin is not
/// theoretical.
pub const RESTORE_PENDING_TTL_MS: i64 = 300_000;

/// The rendered restore verdict for one record — what a reader should be TOLD,
/// as opposed to the raw `restore_tier` byte that is stored.
///
/// `mark_restore_pending` deliberately stamps [`RESTORE_TIER_FAILED`] the
/// instant a resume is ATTEMPTED, because the census must never claim a
/// restore landed when it might not have. That pessimism is right for the
/// stored value and wrong for the rendered one: every reader — the session-info
/// projection, the restore-health report — printed the bare word `failed` while
/// the resume was still in flight, which reads as a terminal verdict on a
/// restore that is merely unfinished. An operator seeing `failed` reaches for
/// recovery; the honest statement is "not yet confirmed".
///
/// `restore_pending_at` is the discriminator, and it is already durable and
/// backend-owned. `failed` survives as the verdict only once the pending
/// marker is CLEARED without the tier being upgraded to
/// [`RESTORE_TIER_RESUMED`] — i.e. the attempt really is over and really did
/// not land.
///
/// ## The marker AGES OUT ([`RESTORE_PENDING_TTL_MS`])
///
/// "Pending" is only honest while the resume verification could still be
/// running. Nothing guarantees it finishes: the frontend can be killed
/// mid-handshake, and the backend self-heal that would clear the marker fires
/// only on `PollAction::KeepAlive` — i.e. only for a session observed
/// confidently ALIVE. A record whose verification silently died therefore held
/// its marker forever and was reported as a restore in flight forever, which is
/// a worse lie than the pessimistic `failed` this rendering exists to soften.
///
/// So a marker older than [`RESTORE_PENDING_TTL_MS`] renders
/// `"failed (verification timed out)"` — a statement of what is actually known
/// (a resume was attempted, and nothing ever confirmed it) rather than a claim
/// that something is still happening. `now_ms` is passed in rather than read
/// here so one projection renders every row against a single instant, and so
/// the rule is testable without sleeping.
pub fn describe_restore_status(
    restore_tier: Option<&str>,
    restore_pending_at: Option<i64>,
    now_ms: i64,
) -> String {
    // `saturating_sub` so a marker stamped in the FUTURE (clock skew between
    // the stamping and the rendering) reads as age 0 — in flight — rather than
    // wrapping into a huge age and reporting a timeout that has not happened.
    let stale = |at: i64| now_ms.saturating_sub(at) > RESTORE_PENDING_TTL_MS;
    match (restore_tier, restore_pending_at) {
        // A restore whose verification never came back. The attempt is over in
        // every sense that matters; say so.
        (Some(RESTORE_TIER_FAILED), Some(at)) if stale(at) => {
            "failed (verification timed out)".to_string()
        }
        // A restore in flight. `failed` here means "attempt recorded, landing
        // unproven" — say exactly that.
        (Some(RESTORE_TIER_FAILED), Some(_)) => "pending (not yet confirmed)".to_string(),
        (Some(tier), _) => tier.to_string(),
        // Never restored is NOT a failed restore — but an ancient marker on
        // such a record is just as stale as one on a `failed`-tier row.
        (None, Some(at)) if stale(at) => "failed (verification timed out)".to_string(),
        (None, Some(_)) => "pending (not yet confirmed)".to_string(),
        (None, None) => "not-restored".to_string(),
    }
}

/// Reap the restore-pending marker on a record that is about to become
/// `closed`, demoting a still-pessimistic `failed` tier to
/// [`RESTORE_TIER_TERMINAL_ONLY`].
///
/// ## Why a close is the right place to do this
///
/// [`SessionLifecycleStore::mark_restore_pending`] stamps `restore_pending_at`
/// + [`RESTORE_TIER_FAILED`] the instant a resume is ATTEMPTED, and exactly one
/// thing ever retires that pair: [`SessionLifecycleStore::clear_restore_pending`],
/// reached from the frontend's verified handshake or from the liveness poll's
/// `PollAction::KeepAlive` self-heal. `KeepAlive` requires the session to be
/// observed confidently ALIVE, which a closed record can never be. So once a
/// record goes `closed` the marker is unreachable: it is being held for a
/// retry that cannot occur, and the restore-health report keeps announcing a
/// restore in flight on a session that ended — forever.
///
/// ## Why BOTH fields have to move
///
/// Clearing `restore_pending_at` alone is not enough. `?include=failed` selects
/// on the stored TIER (`RestoreHealthFilter::matches`), so a closed row that
/// kept `restore_tier: "failed"` would still be pulled into the failed bucket
/// and still be reported as a broken restore needing attention. The demotion
/// target is [`RESTORE_TIER_TERMINAL_ONLY`] because that is the honest residual
/// verdict — a terminal was restored, a conversation was not — and because
/// `failed` must not survive as a permanent accusation against a session that
/// simply ended before its resume could be confirmed.
///
/// Every other tier is left verbatim: [`RESTORE_TIER_RESUMED`] is a landed
/// restore whose truth a close does not change, [`RESTORE_TIER_TERMINAL_ONLY`]
/// is already the value we would write, and `None` means no restore was ever
/// recorded — a close must not invent one.
fn reap_restore_marker_on_close(rec: &mut TerminalSessionRecord) {
    // A close also ends any wait for an account choice. Cleared here, the one
    // helper every close path calls (`record_close_checked`, both `record_open`
    // supersede arms, the boot collision repair), so no close can leave a
    // stamp behind for a later re-open to mistake for a running hold.
    rec.awaiting_account_since = None;
    rec.restore_pending_at = None;
    if rec.restore_tier.as_deref() == Some(RESTORE_TIER_FAILED) {
        rec.restore_tier = Some(RESTORE_TIER_TERMINAL_ONLY.to_string());
    }
}

/// Whether `occupant` — an open record keyed by the id a re-key or a
/// successor re-bind is about to write — may be EVICTED instead of refusing
/// the write as occupied. The one rule for both evicting paths
/// ([`SessionLifecycleStore::rekey_identity_over_dead_pane_if_unchanged`],
/// [`SessionLifecycleStore::open_successor_if_unchanged`]), checked under the
/// store's lock. All of:
///
/// - it is open on exactly `dead_terminal_id`, a non-blank terminal the
///   caller found absent from its live set (a blank one is a record held for
///   an account choice, detached from any pane — never gone);
/// - it carries no `task_run_id`: a Phase-2 orchestration worker's record
///   sits on its task run id, which no live-terminal set lists — absence from
///   one says nothing about the worker;
/// - THIS process never bound it to a terminal or matched it by id
///   (`bound_by_this_process` false — see
///   [`SessionLifecycleStore::bound_by_this_process`]): it is a leftover the
///   PRIOR process left. A record this process opened or re-asserted with
///   a non-blank terminal (`record_open`, a successor open), re-keyed, re-terminaled
///   (`rebind_terminal`), or that the liveness poll found alive ON ITS OWN
///   terminal id, is never evicted, so a live set that missed such a pane
///   cannot evict its record. The membership is held in memory for the
///   process, not compared on the wall clock, so a clock step does not move
///   it. Two writes deliberately do NOT count: the poll's
///   `(page_id, title, working_dir)` fallback KeepAlive (that match is some
///   tab sharing the record's triple — a restored tab named after it — not
///   the record's own terminal), and the boot restore's
///   `mark_restore_pending` (it stamps the record without binding it). A
///   restored session's record is therefore still evictable onto the pane
///   that runs it, which is the hookless-restore convergence the eviction
///   exists for; [`inherit_session_fields`] carries this boot's restore
///   stamps across so the restore census and the verified-resume promotion
///   still see it. This is checked under the store's lock, so it is also the
///   write's re-check of the caller's read: a record bound since is refused.
pub(crate) fn evictable_dead_occupant(
    occupant: &TerminalSessionRecord,
    dead_terminal_id: Option<&str>,
    bound_by_this_process: bool,
) -> bool {
    dead_terminal_id.is_some_and(|dead| {
        !dead.trim().is_empty() && occupant.state == "open" && occupant.terminal_id == dead
    }) && occupant.task_run_id.is_none()
        && !bound_by_this_process
}

/// Carry a session's own fields from `occupant` — a record keyed by the same
/// session id, left on a pane that no longer exists — onto `rec`, the record
/// written to that id over it ([`SessionLifecycleStore::rekey_where`],
/// [`SessionLifecycleStore::open_successor_if_unchanged`]). The ONE eviction
/// carry, so every path that replaces such a record agrees.
///
/// The occupant is the session's earlier record, so what belongs to the
/// SESSION comes from it when it has a value: its name, fleet handle, tenant,
/// gate continuation, relaunch flags, first-open time, adoption provenance,
/// and its finish
/// (`finished_at` with `finish_reason`, `finish_synced`,
/// `finish_coord_session_id`, `finish_coord_readdressed`, carried as one
/// group). The finish is carried for the same reason the other paths keep it:
/// re-opening a CLOSED record under the id (`open_locked`'s merge — the
/// SessionStart hook, the closed-occupant arm of a successor re-bind) leaves
/// it in place, and only an explicit unmark
/// ([`SessionLifecycleStore::set_finished`] with `None`) clears it. Dropping
/// it here alone would make a resumed finished session's state depend on
/// which path bound it, and leave coord saying finished with no unmark sent.
///
/// The session's spawn-time device default is carried too (when the occupant
/// has one, over whatever the new pane's seam set): it is set once, at the
/// session's own spawn, and a re-open keeps it. The eviction arm then opens
/// the record with [`PaneInherit::Never`], so an occupant that recorded NO
/// default (or no tenant) stays without one rather than taking the live
/// pane's through `open_locked`'s W-B inherit — as the closed-occupant arm,
/// which re-opens an existing record, also leaves it.
///
/// Restore stamps follow the boot they belong to. When the occupant's
/// `restored_from_boot_at` is THIS boot's (`>= boot_ms`), this process is
/// restoring the session and the pane `rec` sits on is the restore's own tab
/// (or the pane the operator resumed it in): `restored_from_boot_at`,
/// `restore_tier` and `restore_pending_at` are carried, so the restore census
/// ([`crate::session::restore_census::observe_restored`]) still lists the
/// session and the verified resume's
/// [`SessionLifecycleStore::clear_restore_pending`] can still promote its
/// tier. A PRIOR boot's restore stamps record a restore of a run that is over
/// and are not carried.
///
/// What belongs to the PANE (terminal, page, zone, title, account, grade,
/// the wind-down stamps) stays `rec`'s. `task_run_id` is never carried: an
/// occupant carrying one is never evicted ([`evictable_dead_occupant`]), and
/// a PTY pane's record must not gain a worker's task run. Without this carry
/// the eviction would drop a continuation's gate identity, and the session
/// could no longer report it.
pub(crate) fn inherit_session_fields(
    rec: &mut TerminalSessionRecord,
    occupant: &TerminalSessionRecord,
    boot_ms: i64,
) {
    fn prefer<T: Clone>(slot: &mut Option<T>, from: &Option<T>) {
        if from.is_some() {
            *slot = from.clone();
        }
    }
    prefer(&mut rec.session_name, &occupant.session_name);
    prefer(&mut rec.name_source, &occupant.name_source);
    prefer(&mut rec.handle, &occupant.handle);
    prefer(&mut rec.tenant_id, &occupant.tenant_id);
    // The relaunch flags were derived from the session's FIRST launch, which
    // only the occupant saw; the fresh pin's `None` would let the next
    // non-startup report close the slot for good (review A1 on #3707).
    prefer(&mut rec.resume_flags, &occupant.resume_flags);
    // The dispatch episode travels WITH the gate (it is the episode THAT
    // gate was claimed under): carried exactly when the gate is, `None`
    // included, so an evicted continuation never loses its episode and never
    // pairs with the pin's.
    if occupant.gate_id.is_some() {
        rec.gate_dispatched_at = occupant.gate_dispatched_at.clone();
    }
    prefer(&mut rec.gate_id, &occupant.gate_id);
    prefer(
        &mut rec.gate_consuming_device_id,
        &occupant.gate_consuming_device_id,
    );
    prefer(&mut rec.gate_bound_boot_ms, &occupant.gate_bound_boot_ms);
    prefer(&mut rec.adopted_from, &occupant.adopted_from);
    prefer(
        &mut rec.spawn_device_default,
        &occupant.spawn_device_default,
    );
    if occupant
        .restored_from_boot_at
        .is_some_and(|at| at >= boot_ms)
    {
        rec.restored_from_boot_at = occupant.restored_from_boot_at;
        rec.restore_tier = occupant.restore_tier.clone();
        rec.restore_pending_at = occupant.restore_pending_at;
    }
    if occupant.finished_at.is_some() {
        rec.finished_at = occupant.finished_at;
        rec.finish_reason = occupant.finish_reason.clone();
        rec.finish_synced = occupant.finish_synced;
        rec.finish_coord_session_id = occupant.finish_coord_session_id;
        rec.finish_coord_readdressed = occupant.finish_coord_readdressed;
    }
    rec.opened_at = rec.opened_at.min(occupant.opened_at);
    // Run ledger: `run_seq` counts the SESSION's runs, so the next run is the
    // occupant's `seq + 1`. Restarting at 1 would reuse a number coord already
    // holds, and its first-start-wins merge would drop the new run. The
    // occupant's own open run is ended by the caller (`end_evicted_run`).
    rec.run.seq = rec.run.seq.max(occupant.run.seq);
    prefer(&mut rec.run.first_command, &occupant.run.first_command);
    carry_owed_ends(&mut rec.run, &occupant.run);
    carry_boot_resume_facts(rec, occupant, boot_ms);
}

/// [`TerminalSessionRecord::name_source`] value meaning "an operator chose this
/// name" (a `/rename`, or a launch-time name).
pub const NAME_SOURCE_OPERATOR: &str = "operator";
/// [`TerminalSessionRecord::name_source`] value meaning "Claude Code invented
/// this name itself" (its `<dir>-<2hex>` auto-derivation).
pub const NAME_SOURCE_DERIVED: &str = "derived";
/// Claude Code's registry `nameSource` for an AI-generated session title
/// (measured on the live registry 2026-12-13, plan
/// `2026-12-05-session-info-oracle-answers-gates-after-confirm-and-reads-a-laid-out-page`
/// Phase 2b). Claude chose the name, exactly as with [`NAME_SOURCE_DERIVED`].
pub const CLAUDE_NAME_SOURCE_AUTO: &str = "auto";
/// Claude Code's registry `nameSource` for an operator `/rename`.
pub const CLAUDE_NAME_SOURCE_USER: &str = "user";

/// THE one rule for "did Claude Code choose this name itself?" — its cwd
/// derivation (`derived`) or its AI title (`auto`). Every consumer that prefers
/// an operator-chosen name over Claude's own asks this, so the two spellings
/// cannot drift apart between the wire, the identity stamp, the registry merge
/// and the ledger's display name. Absent or any other value is NOT Claude's
/// choice (absent is the old CLI's spelling of a `/rename`).
pub fn is_claude_chosen_name_source(source: Option<&str>) -> bool {
    matches!(
        source.map(str::trim),
        Some(NAME_SOURCE_DERIVED | CLAUDE_NAME_SOURCE_AUTO)
    )
}

/// Map Claude Code's live-registry `nameSource` into the durable vocabulary.
///
/// The registry spells Claude's own naming `derived` (cwd) or `auto` (AI
/// title) and an operator `/rename` `user`; older CLIs spelled the rename by
/// the key's ABSENCE. Storing that absence as `None`
/// would be a genuine ambiguity here, because `None` on the durable record
/// already means "never observed" — and under the stickiness rule a `None`
/// never overwrites, so a session that was auto-named and then `/rename`d
/// would keep its stale `"derived"` marker forever.
///
/// Resolving absence to an explicit [`NAME_SOURCE_OPERATOR`] at the moment of
/// observation removes both problems: the rename overwrites `"derived"`, and a
/// stored `None` keeps its one honest meaning, "not observed".
///
/// A present value is passed through VERBATIM rather than collapsed — a future
/// CLI variant is not this function's to interpret. Consumers classify it with
/// [`is_claude_chosen_name_source`]; the session-info wire maps an unrecognized
/// value to `unknown`.
pub fn durable_name_source(registry_value: Option<&str>) -> String {
    match registry_value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => v.to_string(),
        None => NAME_SOURCE_OPERATOR.to_string(),
    }
}

/// Trim a possibly-empty incoming string to `None`.
///
/// The stickiness rule below reads `None` as "the writer reported nothing —
/// keep what is stored". An empty/whitespace-only string is the same statement
/// spelled differently, so it must normalize to `None` BEFORE the merge, or a
/// blank would clobber a known-good value (exactly the trap `config_dir`
/// already normalizes away at the top of [`SessionLifecycleStore::record_open`]).
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty())
}

/// The `finished_at` a new mark gets when an earlier stamp of the same session
/// exists — a RESTAMP ([`SessionLifecycleStore::set_finished`] re-finishing an
/// already-finished mark) or a re-mark after an unmark. `prev` is the highest
/// such stamp. The answer is `now`, unless `now` is at `prev` or less than one
/// second behind it, in which case it is one past `prev`.
///
/// The ACK matcher ([`SessionLifecycleStore::mark_finish_synced`]) compares
/// stamps for equality, so a late ACK of an old mark must never match the
/// new one. That needs every new stamp to clear EVERY earlier one, not only
/// differ from the last: a rule that only avoided equality with `prev` let a
/// burst inside one millisecond cycle t, t+1, t, so a late ACK of the first
/// mark synced the third. The one-second bound keeps a clock stepped well
/// backwards from dating the new finish in the future. The accepted cost: a
/// stamp may run up to ~1 s ahead of the wall clock, which can put a pane bound
/// inside that window on the wrong side of a `finished_at` comparison such as
/// the re-offer's revival guard. Pure.
fn restamp_at(prev: i64, now: i64) -> i64 {
    if now <= prev && prev - now < 1_000 {
        prev.saturating_add(1)
    } else {
        now
    }
}

/// Best-effort identity overlay for an existing record — the D1 "who is this
/// session" fields that live outside the spawn-time record.
///
/// Every field is `Option` and every `None` means **"not reported"**, never
/// "clear it": [`SessionLifecycleStore::update_identity`] merges stickily, so a
/// live-registry read that misses a session can never blank the account or name
/// the runner already knows. That is the same rule `config_dir` has always
/// followed, and it is what makes the stored identity survive the process that
/// produced it (Claude Code deletes its per-process registry file on exit).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionIdentityUpdate {
    /// Claude account label (`account.label`, e.g. `"gmail"`).
    pub account_label: Option<String>,
    /// CLI wrapper for that account (`account.wrapper`, e.g. `"clp"`).
    pub account_wrapper: Option<String>,
    /// The name the operator actually sees in the session window / `/resume`.
    pub session_name: Option<String>,
    /// Provenance of `session_name` (`"derived"` = Claude Code's own
    /// `<dir>-<2hex>` auto-name; anything else, including absent, = operator).
    pub name_source: Option<String>,
    /// Coord tenant this session was spawned under.
    pub tenant_id: Option<String>,
    /// Orchestration task-run id — set only for worker sessions.
    pub task_run_id: Option<String>,
    /// Whether this session runs with provider permissions bypassed.
    pub bypass_permissions: Option<bool>,
    /// The account root the live process runs under, from pid-exact evidence
    /// (the pane's own provider row — `session::reconcile::identity_repair`).
    pub config_dir: Option<String>,
}

impl SessionIdentityUpdate {
    /// True when the overlay reports nothing at all — the caller can skip the
    /// store round-trip entirely.
    fn is_empty(&self) -> bool {
        self.account_label.is_none()
            && self.account_wrapper.is_none()
            && self.session_name.is_none()
            && self.name_source.is_none()
            && self.tenant_id.is_none()
            && self.task_run_id.is_none()
            && self.bypass_permissions.is_none()
            && self.config_dir.is_none()
    }

    /// Normalize every empty/whitespace-only string to `None` so the sticky
    /// merge treats "reported blank" and "reported nothing" identically.
    fn normalized(self) -> Self {
        Self {
            account_label: non_empty(self.account_label),
            account_wrapper: non_empty(self.account_wrapper),
            session_name: non_empty(self.session_name),
            name_source: non_empty(self.name_source),
            tenant_id: non_empty(self.tenant_id),
            task_run_id: non_empty(self.task_run_id),
            bypass_permissions: self.bypass_permissions,
            config_dir: non_empty(self.config_dir),
        }
    }

    /// Apply the overlay to `rec` in place, sticky. Returns true iff anything
    /// actually changed (so callers can skip a durable write on a no-op tick).
    fn apply(&self, rec: &mut TerminalSessionRecord) -> bool {
        let mut changed = false;
        macro_rules! sticky {
            ($field:ident) => {
                if self.$field.is_some() && self.$field != rec.$field {
                    rec.$field = self.$field.clone();
                    changed = true;
                }
            };
        }
        sticky!(account_label);
        sticky!(account_wrapper);
        sticky!(session_name);
        sticky!(name_source);
        sticky!(tenant_id);
        sticky!(task_run_id);
        sticky!(bypass_permissions);
        sticky!(config_dir);
        changed
    }
}

/// Which lane hosts a session (plan
/// `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
/// Phase 6). Wire spelling `"pty"` / `"structured"`, mirrored by the frontend
/// `SessionLane` union in `src/components/terminal/types.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLane {
    /// The CLI's TUI in a PTY, driven by keystrokes.
    #[default]
    Pty,
    /// The CLI's machine protocol (Claude's stream-json) — no PTY.
    Structured,
}

/// One persisted terminal-session lifecycle record, keyed by
/// `claude_session_id`. Timestamps are unix epoch millis.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSessionRecord {
    /// Stable Claude session id — the map key and the source of truth for
    /// session identity across restarts.
    pub claude_session_id: String,
    /// `CLAUDE_CONFIG_DIR` / config dir the session was launched under, if
    /// known.
    pub config_dir: Option<String>,
    /// Working directory of the session, if known.
    pub working_dir: Option<String>,
    /// The grid page this session's tile belongs to.
    pub page_id: String,
    /// The grid zone index this session's tile belongs to.
    pub zone_index: i32,
    /// Human-readable title shown in the grid tile, if known.
    pub title: Option<String>,
    /// The runner terminal id currently hosting this session.
    pub terminal_id: String,
    /// Unix millis when this session was first opened.
    pub opened_at: i64,
    /// Unix millis of the most recent liveness/touch.
    pub last_seen_at: i64,
    /// `"open"` | `"closed"` — the TERMINAL-HOSTING lifecycle of this session,
    /// not its work and not its liveness.
    ///
    /// `open` means the registry last saw the session bound to a runner
    /// terminal; it flips to `closed` (with `closed_at` / `close_reason`) on a
    /// PTY exit, an explicit close, or the liveness poll (`poll-dead`,
    /// `no-terminal`, …), which runs about every 45 s and debounces over
    /// several ticks. Two consequences a reader must not miss:
    ///
    /// - **It is independent of `finished_at`.** `POST /sessions/{id}/finish`
    ///   records the WORK axis only and never touches the process, so a row
    ///   reading `"state":"open"` beside a set `finishedAt` is the expected
    ///   shape right after a finish: the work is done, the pane is still up.
    /// - **It is not a liveness probe.** An `open` row can outlive its process
    ///   until the poll closes it (minutes), and a row from a dead runner stays
    ///   `open` on disk. To ask "is anything running here?" use
    ///   `GET /restart-readiness`, the live census.
    pub state: String,
    /// Unix millis when this session was closed, if closed.
    pub closed_at: Option<i64>,
    /// Why the session was closed (e.g. `"poll-dead"`, an explicit reason).
    pub close_reason: Option<String>,
    /// Which AI-CLI provider owns this session (`"claude"`, `"gemini"`, …).
    /// `#[serde(default)]` makes every existing record — written before the
    /// runner was provider-aware — deserialize as `"claude"` (see
    /// [`default_provider`]); they are all Claude today.
    #[serde(default = "default_provider")]
    pub provider: String,
    /// Which lane hosts the session: a PTY-hosted TUI, or the structured
    /// (stream-json) lane. `#[serde(default)]`: every record written before the
    /// field existed was a PTY session's, and reads back as `pty`.
    #[serde(default)]
    pub lane: SessionLane,
    /// How `claude_session_id` was bound:
    ///
    /// - `"authoritative"` — the runner KNOWS the id exactly (it pre-pinned
    ///   `--session-id`, lifted it from a typed `--resume`/`--session-id`, or
    ///   a provider hook POSTed it). Safe to auto-resume unattended.
    /// - `"reconciled"` — the id was recovered by a backstop (freshest-
    ///   transcript mtime / process-start-anchored reconcile) and may name a
    ///   foreign session. Restore treats it conservatively.
    ///
    /// Migration: on-disk records written by the previous schema carried this
    /// field as `bindOrigin` with the values `"pinned"`/`"guessed"`. The
    /// `alias = "bindOrigin"` reads the old JSON key, and [`load_map`]
    /// normalizes the legacy values (`pinned`→`authoritative`,
    /// `guessed`→`reconciled`) at load. Records predating the field entirely
    /// deserialize as `None`, which consumers read as `"reconciled"`.
    #[serde(default, alias = "bindOrigin", skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Unix millis when a boot-restore began re-typing this session's
    /// `claude --resume` (set via [`SessionLifecycleStore::mark_restore_pending`],
    /// cleared via [`SessionLifecycleStore::clear_restore_pending`] once the
    /// resume handshake is verified). While set, the liveness poll must NEVER
    /// flip the record `poll-dead` — a restore whose resume command silently
    /// failed to land needs its durable `open` state intact for the next
    /// attempt (operator retry or next boot), not destroyed mid-restore. The
    /// marker is backend-owned and durable so a frontend crash mid-restore
    /// can't lose it. Self-heals: the poll clears a stale marker the moment it
    /// observes the session confidently alive (KeepAlive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_pending_at: Option<i64>,
    /// The row's `last_seen_at` when it FIRST started waiting for an account
    /// choice ([`SessionLifecycleStore::mark_awaiting_account`]) — its last
    /// moment of genuine life. While set on an open, unfinished row and no
    /// older than the open-row prune age ([`awaiting_account_hold`]), it IS the
    /// hold: the row stays on the roster and in the restore set, and the poll
    /// never closes it `no-terminal`. The hold never refreshes `last_seen_at`,
    /// so a held row can never move the restore anchor. Durable, so the hold
    /// survives any number of restarts without a re-mark. Cleared by
    /// [`SessionLifecycleStore::record_open`] (a verified resume is new life),
    /// a close, Finish, and the poll once the hold has expired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting_account_since: Option<i64>,
    /// Unix millis when a provider's SessionStart hook CONFIRMED that a real
    /// session actually started in this terminal (session-restore-redesign
    /// Phase 2 coordinator refinement). `None`/unset = PROVISIONAL.
    ///
    /// ## Why a provisional→confirmed distinction
    ///
    /// The spawn-time authoritative record ([`apply_identity_seam`]) is written
    /// for EVERY terminal — including a plain shell that never runs a provider
    /// (the runner can't know at spawn whether the user will type `claude`, run
    /// `ls`, or just sit at a prompt). Restoring those phantom shell "sessions"
    /// as `claude --resume <unused-uuid>` would manufacture failed resumes. The
    /// provider's SessionStart hook firing — POSTed to `/control/session-open`
    /// with `source:"startup"|"resume"` — is the observable proof that a REAL
    /// provider started here. The hook write sets this; the spawn-time write
    /// leaves it unset. Phase 4's restore classifier uses `confirmed_at`
    /// (OR a real transcript on disk) to gate auto-resume vs treat-as-plain-shell
    /// — this phase only PROVIDES the signal; it does NOT change the classifier.
    ///
    /// `#[serde(default)]`: every pre-Phase-2 on-disk record deserializes as
    /// `None` (provisional) — a confirming hook (or Phase 4's transcript check)
    /// re-establishes confirmation; nothing is lost, the field is purely
    /// additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_at: Option<i64>,
    /// Coord-minted stable fleet session handle (`fsh_…`) for this session
    /// (session-identity fabric Phase 1, plan
    /// `2026-07-05-session-identity-messaging-restore-fabric.md` §4). Persisted
    /// next to `claude_session_id` so a restart re-presents the SAME handle on
    /// restore-rebind instead of re-minting. The registry is
    /// SERVER-authoritative — rebind is keyed on the durable
    /// `claude_session_id`, so a divergent local value is overwritten (server
    /// wins; see [`SessionLifecycleStore::set_handle`]).
    ///
    /// `#[serde(default)]`: every pre-fabric on-disk record deserializes as
    /// `None` (no handle acquired yet) — purely additive; legacy rows load
    /// cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// Claude account label this session runs under (`account.label` from the
    /// live registry, e.g. `"gmail"`; falls back to the account derived from
    /// `config_dir` at spawn).
    ///
    /// ## Why it is stored at all
    ///
    /// The name and account an operator sees live ONLY in Claude Code's own
    /// per-process registry (`<config_dir>/sessions/<pid>.json`), which Claude
    /// Code DELETES when the process exits. After a restart the operator
    /// therefore cannot tell which account a restored session belongs to. The
    /// D1 fields below (`account_label` … `name_source`) copy that
    /// process-lifetime data into the durable record so it survives the process
    /// that produced it.
    ///
    /// ## Stickiness (the load-bearing rule)
    ///
    /// Written at three points — spawn, `POST /control/session-open`
    /// confirmation, and every liveness-poll tick that finds the session in the
    /// live registry. Last write wins, but a read that does NOT see the session
    /// must never blank a stored value: **absent ⇒ keep**. Enforced in
    /// [`SessionLifecycleStore::record_open`] and
    /// [`SessionLifecycleStore::update_identity`], both of which take an
    /// incoming value only when it is `Some` and non-blank. This is exactly the
    /// `config_dir` rule.
    ///
    /// `#[serde(default)]`: every record written before this field existed
    /// deserializes as `None` — purely additive, no on-disk migration. There is
    /// no legacy VALUE vocabulary to normalize at load (unlike `origin`), and
    /// no writer can persist a blank, because every write path normalizes
    /// empty→`None` first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    /// CLI wrapper for [`Self::account_label`] (`account.wrapper`, e.g.
    /// `"clp"`) — the half of the resume command that names the account, so a
    /// restored session can be reproduced verbatim. Sticky, see
    /// [`Self::account_label`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_wrapper: Option<String>,
    /// The session name the operator actually sees (the live registry's `name`
    /// — verbatim what the session window and `/resume` show). Sticky, see
    /// [`Self::account_label`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    /// Provenance of [`Self::session_name`], verbatim from the live registry's
    /// `nameSource`. `Some("derived")` marks Claude Code's own `<dir>-<2hex>`
    /// auto-name; anything else — INCLUDING absent — means the name is
    /// operator-chosen (`/rename`). Sticky, see [`Self::account_label`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_source: Option<String>,
    /// Coord tenant this session was spawned under (`Intent.tenant_id`, stamped
    /// from `terminal_create`). Already carried on the frontend `TerminalTab`;
    /// durable here so a restart still knows it. Sticky.
    ///
    /// CALLER-CHOSEN ONLY: never write a resolved or default tenant here —
    /// `policy_tenant::live_read_then_recorded` promotes it to `Owned` on a
    /// multi-bound device. The device default sampled at spawn goes to
    /// [`Self::spawn_device_default`] instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    /// Orchestration task-run id — present only for WORKER sessions (the
    /// in-process FSM worker records itself keyed by its task run). Marks the
    /// record as machine-spawned rather than operator-opened. Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_run_id: Option<String>,
    /// Whether the session runs with provider permissions bypassed
    /// (`--dangerously-skip-permissions` / `--permission-mode
    /// bypassPermissions`) — the same signal the `terminal-bypass-permissions`
    /// Tauri event carries to the frontend. Safety-relevant, so it belongs on
    /// the durable identity record rather than only in process-lifetime UI
    /// state. Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypass_permissions: Option<bool>,
    /// Unix millis when a BOOT-RESTORE re-materialized this record, as opposed
    /// to the session being freshly created. Set by the boot-restore path via
    /// [`SessionLifecycleStore::mark_restored_from_boot`].
    ///
    /// Load-bearing for the restore census: it is the only marker that
    /// distinguishes "this session came back" from "this session was opened
    /// again", and the census's `restored` set is exactly the records carrying
    /// it. Backend-owned and durable (like `restore_pending_at`) so a frontend
    /// crash mid-restore cannot lose it. Sticky — a later re-record must not
    /// erase the fact that the record was restored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_from_boot_at: Option<i64>,
    /// The honest tier the restore achieved: [`RESTORE_TIER_RESUMED`],
    /// [`RESTORE_TIER_TERMINAL_ONLY`] or [`RESTORE_TIER_FAILED`]. Mirrors the
    /// frontend `TerminalTab`'s `resumeFailed` / `restoreTerminalOnly` flags,
    /// which are process-lifetime only. `None` = this record was never restored
    /// (or predates the field) — which is a DIFFERENT statement from
    /// `Some("failed")` and must not be collapsed into it. Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_tier: Option<String>,
    /// Unix millis when this session was marked **FINISHED** — the operator (or
    /// `/unattended`) declaring its work complete. `None` = not finished.
    ///
    /// ## What it is, and what it is NOT
    ///
    /// This is the WORK axis, and it is **orthogonal to `state`**. A live
    /// `open` session can be finished (its work is done; the terminal is still
    /// there), and a `closed` session is usually NOT finished (it crashed, or
    /// the PTY exited mid-task). Collapsing the two is the mistake this field
    /// exists to avoid — `state`/`close_reason` answer *is it running*, this
    /// answers *is there anything left to do*.
    ///
    /// Marking is **pure metadata**: it never touches the process. A finished
    /// session keeps running until it exits on its own, and unmarking restores
    /// it exactly.
    ///
    /// ## Why it changes restore
    ///
    /// [`SessionLifecycleStore::restorable_records`] excludes it, so a rebuilt
    /// runner brings back only the UNFINISHED sessions. That is the entire point
    /// of plan `2026-09-01-session-finished-marker-and-unfinished-resume`.
    ///
    /// Sticky, like every field above it: absent ⇒ keep. Clearing it requires an
    /// explicit unmark ([`SessionLifecycleStore::set_finished`] with `None`),
    /// never a report that merely omits it.
    ///
    /// `#[serde(default)]` is load-bearing rather than decorative: every record
    /// already on disk predates this field, and without it the WHOLE registry
    /// fails to deserialize on the first boot after the upgrade — losing exactly
    /// the sessions this feature exists to preserve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// What an automatic close did to this session: the wind-down executor's on
    /// a drained runner (plan `2026-09-13-drained-runner-never-reaches-idle`,
    /// Phase 4), or the closer of finished sessions (`session::closing`).
    /// [`Self::wind_down_arm`] says which. One of the SIX `WIND_DOWN_*` words,
    /// and they say different things:
    ///
    /// * [`WIND_DOWN_CLOSED`] — `claude` left and the pane was closed;
    /// * [`WIND_DOWN_EXIT_STUCK`] — `claude` outlived the deadline, nothing was
    ///   killed, the session is STILL RUNNING;
    /// * [`WIND_DOWN_CLOSE_REFUSED`] — `claude` left, but the pane could not be
    ///   proven clear at the close, so the tab was left open;
    /// * [`WIND_DOWN_CLOSE_UNKNOWN`] — `claude` left and the close was
    ///   attempted, and what it achieved is NOT known. This one asserts nothing
    ///   about the pane either way and must not be read as either of the two
    ///   above;
    /// * [`WIND_DOWN_NOT_ATTEMPTED`] — `/exit` was never submitted (the pane was
    ///   not in a safe state, or the write failed). Nothing was closed, but the
    ///   pane MAY have been written to;
    /// * [`WIND_DOWN_NO_CLOSE_AUTHORITY`] — a live `claude` was found and no
    ///   close authority was presented, so NOTHING was written and nothing was
    ///   closed. The session is STILL RUNNING.
    ///
    /// It is the OUTCOME axis of an automatic close, and it is orthogonal to
    /// both `state` and `finished_at`: a session can be `closed` for a dozen
    /// other reasons, and an `exit_stuck` one is still `open` and still
    /// running. `None` = wind-down never acted on this record, which is a
    /// different statement from "it tried and failed" and must not be collapsed
    /// into it.
    ///
    /// Sticky for the life of one run; cleared (with
    /// [`Self::wind_down_at`]) when a CLOSED record re-opens, because a resumed
    /// session is a new run. `#[serde(default)]`: every record already on disk
    /// predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wind_down_outcome: Option<String>,
    /// Unix millis when [`Self::wind_down_outcome`] was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wind_down_at: Option<i64>,
    /// WHICH automatic close produced [`Self::wind_down_outcome`]:
    /// [`WIND_DOWN_ARM_DRAIN`] or [`WIND_DOWN_ARM_FINISHED_CLOSE`]. Written
    /// together with the outcome, so the two always describe the same act.
    /// `None` on a record no arm acted on — and on every outcome recorded
    /// before the field existed, all of which were the drain arm's.
    ///
    /// Not [`Self::origin`]: that is session-id bind provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wind_down_arm: Option<String>,
    /// Free-text reason recorded alongside [`Self::finished_at`] (e.g.
    /// `"unattended: 6 units, all landed"`). Sticky; searchable in the
    /// Previous-sessions view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    /// `true` once coord has ACKed this session's finished marker.
    ///
    /// The local mark is authoritative for RESUME the instant it is written —
    /// the runner must never wait on the network to know what to bring back —
    /// but coord is authoritative for the FACT. This flag is what lets the two
    /// disagree safely: the boot reconcile may clear a local mark that coord
    /// contradicts **only when it is synced**, because an unsynced mark is a
    /// write coord has not seen yet and reverting it would silently undo the
    /// operator's action.
    ///
    /// **This is a runner-local ACK flag, not coord's state**: stamped only by
    /// the outbox drain on an observed ack or by the finish heal sweep. `false`
    /// or absent is NOT evidence coord is unfinished; coord's row is the
    /// authority — read it via `coord.observed` on `GET /sessions/{id}`.
    ///
    /// `false` on a finished record therefore means "coord write still owed".
    /// The write is enqueued when the mark is made, again when a re-finish
    /// RESTAMPS it (`set_finished` with a reason, which clears this flag), again
    /// on any no-op re-finish of the still-unsynced mark (`set_finished`'s retry
    /// door), AND
    /// again when the session next gets a coord row in this process — a FRESH
    /// registration (`AiCoordRegistrar::register_inner`) or, for the terminal
    /// plane, its terminal being bound to its coord row
    /// (`AiCoordRegistrar::deliver_owed_finish`). That late delivery covers
    /// only the IN-PROCESS window between `record_open` and the coord bind: a
    /// finished session is not restored on boot, so no terminal re-binds for
    /// it after a runner restart and a mark still unsynced then is carried
    /// only by an outbox row already queued (or a re-run). A write coord
    /// REFUSES (4xx) is ACK-dropped and not retried until the next
    /// registration or re-run — the flag stays `false`, which is the honest
    /// reading.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub finish_synced: bool,
    /// The coord row (`coord.sessions.id`) that CONFIRMED this mark, else the
    /// last row a finish for it was SENT to — recorded when the drain's
    /// observed ACK stamps [`Self::finish_synced`] (confirmed), and when the
    /// drain gives up on a finish coord answered without moving the row (sent,
    /// never confirmed; recorded only while the mark is unsynced, so a sent row
    /// never replaces a confirmed one). Kept until an unmark; a restamp keeps
    /// it (plan
    /// `2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-move-session-status`,
    /// review F2/F3). Durable, so the finish heal knows the mark's OWN row after
    /// a runner restart, when the in-process resolvers know nothing about a
    /// finished session. `None` on a mark no finish was recorded for since this
    /// field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_coord_session_id: Option<uuid::Uuid>,
    /// [`Self::finish_coord_session_id`] was set by the finish heal's
    /// RE-ADDRESS (plan
    /// `2026-11-07-a-runner-finish-is-addressed-to-a-stale-coord-row-after-a-pane-respawn`,
    /// Phase 4): coord named it as the session's live row while the
    /// in-process resolvers still name a stale one. While the mark is unsynced
    /// the registrar sends its finish to THAT row, not to the in-process
    /// resolution (`AiCoordRegistrar::forward_finish_change`). Cleared on an
    /// unmark, and when a different sent row is recorded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub finish_coord_readdressed: bool,
    /// The machine's default tenant for new sessions AS READ WHEN THIS SESSION
    /// WAS SPAWNED (plan
    /// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`,
    /// review follow-up W-B).
    ///
    /// It is the expected tenant of a spawn that chose none, and the session-info
    /// tenancy report compares a tenant-less session against it. It used to
    /// live only in a process-lifetime map, so after a runner restart a restored
    /// session was compared against the RESTORE-time default — a default switch
    /// between the two made a correct session read diverged, or a wrong one read
    /// agreeing. Persisting it here, beside the record restore already reads,
    /// keeps the value of the spawn.
    ///
    /// `None` = NOT RECORDED (a record written before the field, or a session
    /// whose spawn this runner did not see) — reported as UNKNOWN, never as
    /// agreement. `Some({tenantId: None})` = recorded, and the machine named no
    /// default then. SET ONCE: [`SessionLifecycleStore::record_spawn_device_default`]
    /// writes it only onto a record the spawn itself created, and neither a
    /// re-record nor a restore re-spawn overwrites it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_device_default: Option<SpawnDeviceDefault>,
    /// The terminal whose PANE this record's spawn facts (`tenant_id`,
    /// `spawn_device_default`) are — the mark that makes it a DONOR to
    /// [`SessionLifecycleStore::open_locked`]'s W-B inherit for a new id on
    /// that terminal. Set on a record opened BRAND-NEW on the terminal
    /// through the ordinary open (the spawn seam's pin, a hook row, a binder
    /// row, a `/clear` successor — each carried the pane's facts or inherited
    /// them there), carried by a non-evicting re-key (the pin renamed to the
    /// id the pane's `claude` runs), and set by
    /// [`SessionLifecycleStore::mark_pane_native`] on an EXISTING session's
    /// record re-opened on a pane the runner created to run it: the pane was
    /// spawned for this session, so the session's own spawn facts stand as
    /// the pane's. Those panes are exactly the ones `spawn_resumed_pane`
    /// creates (the account migration's respawn, the resume door, the respawn
    /// receiver), a pane whose spawn argv names the id (the spawn seam), and
    /// the tab the frontend creates for the session and types the resume
    /// into, noted as created for it before the typing
    /// ([`SessionLifecycleStore::note_pane_created_for`]: the boot restore's
    /// cold `claude --resume`, Resume-in-new-tab) — marked once the session is
    /// reported running there by its SessionStart hook (the intended sender
    /// of a route that takes no credential) or by the verified-resume
    /// re-assert. NOT marked: a resume typed into any other tab (a
    /// zone-profile resume into the tab its zone holds, a resume typed after
    /// a failed restore, a shell of the operator's own), any other re-open of
    /// the session (a capture bind, the zone backstop — on the noted tab
    /// included), and the terminal-only restore rebind (no process of the
    /// session runs on that pane). Cleared
    /// on either eviction, on a `PaneInherit::Never` open, and whenever the
    /// record opens or is re-bound onto a different terminal until one of the
    /// marks above names it again. Persisted, so a
    /// restart (or a holder adoption, which keeps the terminal id) keeps the
    /// pane's donors; a record written before the field reads unmarked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_native_terminal: Option<String>,
    /// The harness id this session was ADOPTED FROM — the session that most
    /// recently started on the same terminal
    /// ([`SessionLifecycleStore::latest_open_on_terminal`]) when the provider's
    /// SessionStart hook reported this id with `source: "clear"` (`/clear` inside a running
    /// provider mints a new harness id inside the SAME process).
    /// [`SessionLifecycleStore::mark_adopted_from`] is the one writer.
    ///
    /// It records WHOSE session was cleared, not merely which terminal it
    /// ran on. Every restored session is a typed `claude --resume X` in a
    /// pane pinned to some OTHER id P, so the terminal alone cannot say
    /// whether a `/clear` continued P (the pane's own coord row) or X (X's
    /// own row, registered by `AiCoordRegistrar::register_sniffed_session`).
    /// A finished marker therefore resolves its coord row as its predecessor
    /// does, walking this chain
    /// ([`crate::claude_session::coord_register::resolve_adoption_chain`]).
    ///
    /// Not recorded — so the session resolves by its own id alone, and its
    /// mark stays local-only until that id has a coord row — when the id
    /// changed without a `clear` hook: the in-process `/resume` picker, or an
    /// adoption whose hook posted `startup` (the Windows `.cmd` shim).
    ///
    /// Sticky: written only by a `clear` hook for this id, never rewritten by
    /// `record_open`. `None` = not adopted, or the record predates the
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted_from: Option<String>,
    /// Unix millis of the most recent provider SessionStart hook that reported
    /// this id ([`SessionLifecycleStore::note_session_start_hook`]) — when its
    /// process last started (or resumed into) its terminal. The durable half of
    /// [`SessionLifecycleStore::latest_open_on_terminal`]'s ranking, and an
    /// input to [`open_authority_key`], so a pane whose operator ran `/resume`
    /// still resolves to the resumed session after a restart — in the terminal
    /// lookups, the boot repair and the restore read alike. `None` = no hook
    /// seen, or the record predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_session_start_at: Option<i64>,
    /// The `coord.gates` row this session is a continuation of — the same value
    /// injected into its PTY as `QONTINUI_GATE_ID` (plan
    /// `2026-10-03-a-runner-crash-leaves-its-continuations-spawned-forever-…`,
    /// D1). `None` for every session that is not a gate continuation, and for a
    /// work-unit DAG dispatch (which has no gate row).
    ///
    /// ## Why the durable record carries it
    ///
    /// Both in-process `work_unreported` producers (the PTY exit hook and the
    /// continuation reaper) die with the runner. After an unclean restart the
    /// only component that observes the continuation's death is the lifecycle
    /// poll closing THIS record — and without the gate identity here it could
    /// not say which gate died, so the gate stayed `spawned` forever.
    ///
    /// STICKY in [`SessionLifecycleStore::record_open`]: the session-open hook
    /// and the boot-restore re-record write this record again carrying no gate,
    /// and must not blank it. `#[serde(default)]`: older rows read `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_id: Option<String>,
    /// The device id that CLAIMED [`Self::gate_id`]'s continuation — the value
    /// injected as `QONTINUI_GATE_DEVICE_ID`. coord's outcome UPDATE is keyed
    /// `AND continuation_consumed_by = $3`, so a report after a restart must
    /// present THIS id, never the booting process's local one. Sticky, like
    /// [`Self::gate_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_consuming_device_id: Option<String>,
    /// Unix millis of the boot of the runner process that bound
    /// [`Self::gate_id`] to this record (the spawn, or a boot restore that
    /// re-registered the resumed session). Compared against the CURRENT
    /// process's boot instant to tell a continuation orphaned by a prior
    /// process generation (no in-process producer can report it) from one this
    /// process owns (its exit hook / reaper will). Deliberately NOT `opened_at`,
    /// which `record_open` preserves across a restore. Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_bound_boot_ms: Option<i64>,
    /// Why this session was launched, as the launcher knew it — the run
    /// ledger's raw spawn facts (plan
    /// `2026-10-23-session-duration-by-work-type-and-per-device-session-load`,
    /// Phase 4 / D2). Stamped by the launch site through
    /// [`SessionLifecycleStore::record_spawn_facts`] right after its terminal
    /// is created; a brand-new record binding a terminal inherits the facts an
    /// open record on that terminal already carries (the account launcher's
    /// typed `claude --session-id` row inherits the seam row's facts, as it
    /// inherits [`Self::spawn_device_default`]). `None` = no launcher stated
    /// one, which coord classifies `unknown` — never a default.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::run_record_emitter::known_facts"
    )]
    pub spawn: Option<SpawnFacts>,
    /// The record's run counter (same plan). Every open→close interval that
    /// is confirmed is one run; a re-open after a close is `seq + 1`.
    /// Persisted so `seq` survives a restart. See [`RunAccounting`].
    #[serde(default, skip_serializing_if = "RunAccounting::is_empty")]
    pub run: RunAccounting,
    /// The dispatch EPISODE [`Self::gate_id`] was claimed under — the
    /// `dispatched_at` coord served in `pending-continuations`, verbatim
    /// (`continuation_outcome_outbox::remember_episode`). The in-memory
    /// episode book dies with the process, so without this the two
    /// after-a-restart producers (the close observer's runner-restart report
    /// and a boot-restored continuation's exit fallback) post with no episode,
    /// and coord's stale-episode guard cannot stop a late report from landing
    /// on a NEWER dispatch of the same gate. Travels WITH [`Self::gate_id`]:
    /// rebinding the gate replaces it (including with `None`), and a gate-less
    /// re-record keeps it. `None` = unknown, which posts coord's pre-guard
    /// shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_dispatched_at: Option<String>,
    /// The flags a `--resume` relaunch of this session replays — DERIVED once
    /// from its launch argv when its `SessionStart` hook POSTed
    /// `/control/session-open` with `source: "startup"` (plan
    /// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// Phase 6 / D11): the allowlisted, shell-inert flags, or a refusal (the
    /// relaunch then falls back to the default resume command). See
    /// [`crate::session::resume_argv::derive_resume_flags`].
    ///
    /// NEVER the raw argv: an argv can carry an initial prompt or an inline
    /// secret, and this file is plaintext (review r1, H1). Written ONLY by
    /// [`SessionLifecycleStore::set_resume_flags`] — first write wins — and
    /// never by `record_open`: a re-record carries no flags and must not erase
    /// them. A re-key over the session's record on a dead pane carries the
    /// stored value across ([`inherit_session_fields`]), never derives one.
    /// `None` = never derived (a record that predates the field, a launch
    /// with no identity shim in the chain, a session first seen on a resume):
    /// the relaunch then uses the default resume command, exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_flags: Option<crate::session::resume_argv::ResumeFlags>,
}

/// Close reasons after which a record is FINAL — never resumed by a boot
/// restore (`restorable_records` grace-matches only `pty-exit` / `poll-dead` /
/// `launch-failed`).
/// `terminal-only-idle` ([`close_reason_for_dead_shell`]) is one of them: it
/// exists precisely so that the next restore pass does NOT pick the record up.
///
/// A gate continuation whose record closes with one of these, and whose gate
/// was bound by a PRIOR process generation, has no producer left that could
/// report its outcome; the close observer reports it `work_unreported`
/// (see [`runner_restart_unreported_report`]). `poll-dead` and `launch-failed`
/// are deliberately ABSENT: both are restorable, so the session may still be
/// resumed.
pub const NON_RESTORABLE_CLOSE_REASONS: &[&str] =
    &["no-terminal", "never-started", "terminal-only-idle"];

/// What the close observer posts for a continuation lost to a runner restart:
/// the gate, the device that claimed it, and the outcome detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerRestartUnreported {
    pub gate_id: uuid::Uuid,
    pub consuming_device_id: uuid::Uuid,
    pub detail: String,
    /// The episode the gate was claimed under ([`TerminalSessionRecord::gate_dispatched_at`]),
    /// so coord's episode guard refuses this report if the gate has since been
    /// re-dispatched. `None` when the record never learned it.
    pub dispatched_at: Option<String>,
}

/// The durable deltas of one open: the merged record plus every sibling it
/// superseded — O(1) in the number of sessions, never the whole map.
fn open_deltas(
    merged: &TerminalSessionRecord,
    superseded: &[TerminalSessionRecord],
) -> Vec<LifecycleDelta> {
    let mut deltas = Vec::with_capacity(1 + superseded.len());
    deltas.push(LifecycleDelta::Upsert {
        rec: Box::new(merged.clone()),
    });
    deltas.extend(superseded.iter().map(|r| LifecycleDelta::Upsert {
        rec: Box::new(r.clone()),
    }));
    deltas
}

/// Pure decision for the close observer (plan D2): should this just-closed
/// record be reported `work_unreported` because a runner restart orphaned its
/// continuation?
///
/// `Some` only when ALL hold:
/// - the record is closed with a reason in [`NON_RESTORABLE_CLOSE_REASONS`];
/// - it carries a full, parseable gate identity (gate id + consuming device);
/// - the gate was bound by a prior process generation
///   (`gate_bound_boot_ms < current_boot_ms`). A missing stamp is NOT read as
///   "prior": a record that cannot say when its gate was bound is UNKNOWN, and
///   a post would race this process's own exit hook.
///
/// The detail uses the exit-class grammar proposed by runner#1902, class first,
/// so that once coord#2729 lands it classifies the loss as `crashed` and
/// re-delivers it (both PRs are still open).
pub fn runner_restart_unreported_report(
    rec: &TerminalSessionRecord,
    current_boot_ms: i64,
) -> Option<RunnerRestartUnreported> {
    if rec.state != "closed" {
        return None;
    }
    let close = rec.close_reason.as_deref()?;
    if !NON_RESTORABLE_CLOSE_REASONS.contains(&close) {
        return None;
    }
    let gate_id = uuid::Uuid::parse_str(rec.gate_id.as_deref()?.trim()).ok()?;
    let consuming_device_id =
        uuid::Uuid::parse_str(rec.gate_consuming_device_id.as_deref()?.trim()).ok()?;
    if rec.gate_bound_boot_ms? >= current_boot_ms {
        return None;
    }
    let after_s = (rec.last_seen_at - rec.opened_at).max(0) / 1000;
    let detail = format!(
        "exit=crashed code=none after={after_s}s terminal={} reason=runner_restart close={close}",
        rec.terminal_id
    );
    Some(RunnerRestartUnreported {
        gate_id,
        consuming_device_id,
        detail,
        dispatched_at: rec.gate_dispatched_at.clone(),
    })
}

/// The close observer's D2 step, as production runs it: read the
/// just-closed record back through the observer's `Weak` store handle and
/// decide via [`runner_restart_unreported_report`]. `main.rs`'s close-observer
/// closure calls exactly this, so a test of it tests the production path.
/// `None` when the store is gone, the record absent, or the decision says no.
pub fn runner_restart_report_on_close(
    store: &std::sync::Weak<SessionLifecycleStore>,
    claude_session_id: &str,
    current_boot_ms: i64,
) -> Option<RunnerRestartUnreported> {
    let rec = store.upgrade()?.get(claude_session_id)?;
    runner_restart_unreported_report(&rec, current_boot_ms)
}

/// `true` when a closed record carries a gate whose outcome something other
/// than this record already owns. Either this process bound it, so its exit
/// hook or reaper reports it, or D2's decision holds, so the close observer
/// reported it or the process that bound it owned it. See
/// [`SessionLifecycleStore::release_gate_identity`].
fn gate_outcome_is_owned(rec: &TerminalSessionRecord, current_boot_ms: i64) -> bool {
    if rec.gate_id.is_none() {
        return false;
    }
    rec.gate_bound_boot_ms.is_some_and(|b| b >= current_boot_ms)
        || runner_restart_unreported_report(rec, current_boot_ms).is_some()
}

/// The PANE a session record is bound to — the fields that belong to the
/// terminal, not to the conversation running in it. See
/// [`TerminalSessionRecord::bound_to_pane`].
#[derive(Debug, Clone)]
pub struct PaneBinding {
    pub terminal_id: String,
    pub working_dir: Option<String>,
    pub page_id: String,
    pub zone_index: i32,
    pub title: Option<String>,
}

impl TerminalSessionRecord {
    /// A fresh open record for `session_id` under `config_dir`, bound to
    /// `pane`, with EVERY session-scoped field unset: no coord handle, task
    /// run, gate binding, finish / wind-down / restore stamps, account label
    /// or name — the same values the binder's own record literal carried
    /// before this constructor existed.
    ///
    /// The one constructor for "this pane now runs a different session" —
    /// the binder's bind/re-bind (`reconcile::bind_record`; the re-bind of a
    /// confirmed record writes it through
    /// [`SessionLifecycleStore::open_successor_if_unchanged`]) and the account
    /// migration's `Rebound` correction — so the two never disagree about
    /// what carries over. Copying the old session's record instead carried
    /// its `finished_at` / `handle` / `task_run_id` onto the new id (round-12
    /// review W2): a pane `/clear`ed out of a finished session then read
    /// finished, dropped out of restore and could be wound down. A caller
    /// that knows further PANE-scoped facts (provider, tenant, bypass flag,
    /// spawn-time device default) sets them on the result.
    pub fn bound_to_pane(
        session_id: &str,
        config_dir: &str,
        origin: &str,
        confirmed_at: Option<i64>,
        pane: PaneBinding,
    ) -> Self {
        TerminalSessionRecord {
            claude_session_id: session_id.to_string(),
            config_dir: Some(config_dir.to_string()),
            working_dir: pane.working_dir,
            page_id: pane.page_id,
            zone_index: pane.zone_index,
            title: pane.title,
            terminal_id: pane.terminal_id,
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: DEFAULT_PROVIDER.to_string(),
            lane: SessionLane::Pty,
            origin: Some(origin.to_string()),
            restore_pending_at: None,
            awaiting_account_since: None,
            confirmed_at,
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
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
            pane_native_terminal: None,
            resume_flags: None,
        }
    }
}

/// The run-ledger events one open made due, decided under the map lock and
/// emitted by [`SessionLifecycleStore::finish_open`] after it is released.
pub(super) struct OpenRuns {
    /// The opened record's run START is due now.
    began: bool,
    /// The run ENDS the same write recorded as owed: superseded siblings', and
    /// that of a record evicted from a gone pane.
    ends: Vec<OwedEnd>,
}

/// Whether [`SessionLifecycleStore::open_locked`] lets a brand-new record
/// take the pane's spawn facts from the open records already on its terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneInherit {
    /// The ordinary open: a BRAND-NEW id on a pane inherits from that pane's
    /// donors (`pane_native_terminal` naming it) — nothing when the donors
    /// carrying a tenant disagree, else each field every donor carrying it
    /// agrees on — and becomes a donor itself. An existing record never
    /// inherits, and keeps its mark only while it stays on the marked
    /// terminal.
    FromPane,
    /// Never: the record carries its own session's facts (the dead-pane
    /// eviction arm, after [`inherit_session_fields`]).
    Never,
}

/// What the `Some`s among a set of donor values say: none carries one, they
/// all carry the same one, or two disagree. Order-independent, so a HashMap
/// walk is deterministic through it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Agreement<T> {
    None,
    Agree(T),
    Disagree,
}

impl<T: PartialEq + Clone> Agreement<T> {
    fn of<'a>(values: impl Iterator<Item = Option<&'a T>>) -> Self
    where
        T: 'a,
    {
        let mut agreed: Option<&T> = None;
        for v in values.flatten() {
            match agreed {
                None => agreed = Some(v),
                Some(a) if a == v => {}
                Some(_) => return Agreement::Disagree,
            }
        }
        agreed.map_or(Agreement::None, |a| Agreement::Agree(a.clone()))
    }

    /// The agreed value; `None` for no carrier or a disagreement.
    fn value(self) -> Option<T> {
        match self {
            Agreement::Agree(v) => Some(v),
            Agreement::None | Agreement::Disagree => None,
        }
    }
}

/// The launch facts the open records of `terminal_id` other than `session`
/// agree on: this pane's own records (`pane_native_terminal`) are asked first,
/// the others only when none of those carries any. Two that disagree leave it
/// unknown which launch this is, and so give none.
fn pane_spawn_facts(
    m: &HashMap<String, TerminalSessionRecord>,
    terminal_id: &str,
    session: &str,
) -> Option<SpawnFacts> {
    let of = |native: bool| {
        Agreement::of(
            m.values()
                .filter(|o| {
                    open_on_terminal(o, terminal_id)
                        && o.claude_session_id != session
                        && (o.pane_native_terminal.as_deref() == Some(terminal_id)) == native
                })
                .map(|o| o.spawn.as_ref()),
        )
    };
    let facts = match of(true) {
        Agreement::None => of(false),
        own => own,
    };
    if facts == Agreement::Disagree {
        info!(
            terminal_id,
            claude_session_id = session,
            "run ledger: the records on this terminal name different launches — the run gets no launch facts"
        );
    }
    facts.value()
}

pub use crate::session::resume_argv::CLOSED_NOT_STARTUP;

/// What [`SessionLifecycleStore::set_resume_flags`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeFlagsWrite {
    /// Persisted.
    Written,
    /// The record already carries flags — the first write wins (review r1,
    /// M2: a later report cannot swap in other flags).
    AlreadySet,
    /// The FIRST report was not a `startup`: the slot was CLOSED with a
    /// refusal (the relaunch uses the default resume command), so no later
    /// report — a spoofed `startup` included — can fill it (review r2, N4).
    ClosedNotStartup,
    /// No OPEN record for that session on that terminal — nothing written.
    NoOpenRecordOnTerminal,
}

/// See [`TerminalSessionRecord::spawn_device_default`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnDeviceDefault {
    /// The default tenant read at spawn, or `None` when the machine named none.
    pub tenant_id: Option<String>,
    /// The machine's pin could NOT be read at spawn (`machine.json` unresolvable).
    /// Kept so the report says UNKNOWN (`unresolvable`) rather than reading the
    /// absent tenant as "no default". Set once like the rest of the value.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unresolvable: bool,
}

/// One durable, self-contained mutation appended to the write-ahead log.
///
/// The registry used to durably record a mutation by rewriting the WHOLE map
/// (`to_vec_pretty` → `.json.tmp` → `rename`), making every terminal spawn
/// O(total sessions) and the aggregate O(N²). A delta is O(1) in the number
/// of sessions: one `write_all` of one line.
///
/// Both variants are IDEMPOTENT and last-writer-wins per key, so replaying a
/// suffix that the snapshot already contains (the crash-between-snapshot-and-
/// truncate window) is harmless.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum LifecycleDelta {
    /// Insert-or-replace the record under its own `claude_session_id`.
    /// `Box`ed so the enum stays small (the record is ~20 fields).
    Upsert { rec: Box<TerminalSessionRecord> },
    /// Delete the record stored under `id`.
    Remove { id: String },
}

/// Append this many deltas before forcing a compaction, regardless of whether
/// the idle/heartbeat compaction has had a chance to run. Bounds both the WAL
/// file size and the boot replay cost under a spawn burst.
const WAL_COMPACT_APPENDS: usize = 512;

/// Open-in-append WAL handle plus its compaction bookkeeping.
///
/// The handle is kept open across appends (re-opening per mutation would put a
/// directory lookup + create back on the spawn path) and is dropped on
/// compaction, which truncates the file.
#[derive(Debug, Default)]
struct WalWriter {
    file: Option<std::fs::File>,
    /// Deltas appended since the last successful compaction.
    appends: usize,
    /// A mutation landed in the in-memory map but did NOT reach the WAL
    /// (serialize failure, open failure, `write_all` failure, poisoned lock).
    ///
    /// Without this the store would be silently dirty-but-uncounted: the map is
    /// already mutated, `appends` never moved, and `compact_if_dirty` gates on
    /// `appends > 0` — so if that mutation were the LAST one before a crash it
    /// would be lost outright. (The whole-map rewrite this replaced had no such
    /// hole: the next mutation's rewrite carried the earlier one along.) Cleared
    /// by a successful [`SessionLifecycleStore::compact`], which writes the
    /// whole map and therefore captures it.
    dirty: bool,
}

/// Durable map of `claude_session_id -> TerminalSessionRecord`.
///
/// Cheap to clone-share via `Arc`. Durability is a **write-ahead log of
/// per-record deltas** (`terminal-sessions.wal.jsonl`) compacted into the JSON
/// snapshot (`terminal-sessions.json`); a mutation costs one appended line, not
/// a whole-map rewrite. See [`LifecycleDelta`] and [`SessionLifecycleStore::compact`].
#[derive(Debug)]
pub struct SessionLifecycleStore {
    path: PathBuf,
    /// Sibling write-ahead log — `<path>` with the extension replaced by
    /// `wal.jsonl`. Derived once at [`Self::open`].
    wal_path: PathBuf,
    /// WAL append handle.
    ///
    /// LOCK ORDER — `map` then `wal`, never the reverse. Every delta is written
    /// while its mutation still holds the map lock, so the WAL order is exactly
    /// the mutation order and replay is last-writer-wins with no sequence
    /// numbers. (The old whole-map `persist` ran OUTSIDE the lock and could
    /// therefore let a stale snapshot land after a fresher one, silently losing
    /// a mutation; deltas under the lock remove that race outright.)
    /// [`Self::compact`] takes both in the same order, so an appender is either
    /// entirely inside the snapshot it truncates or entirely after it.
    wal: Mutex<WalWriter>,
    map: Mutex<HashMap<String, TerminalSessionRecord>>,
    /// Terminal ids whose session has MOVED to another terminal while the
    /// old PTY was still alive — the account-migration order is spawn the
    /// replacement first, then close the source, so for a moment two PTYs
    /// carry one session. [`Self::record_open`] re-keys the row onto the new
    /// terminal; the old PTY's later exit-close names `(session id, old
    /// terminal)`, which no open row owns any more, and would otherwise read
    /// as a MIS-BOUND close (`NotFound`, a `warn!`) on the fleet's most
    /// routine interruption. [`Self::mark_terminal_superseded`] records the
    /// hand-off and [`Self::record_close_checked`] answers that close with
    /// [`CloseOutcome::TerminalSuperseded`] — no mutation, no observer, no nonce
    /// release, because the session lives on. Process-local by design: a
    /// superseded PTY cannot outlive the runner that spawned it, so there is
    /// nothing to persist. Consumed on first match.
    superseded_terminals: Mutex<HashSet<String>>,
    /// Claude sessions a respawn is moving RIGHT NOW
    /// ([`Self::hold_session_closes`]). A close of such a session on any of its
    /// terminals — the panes under proof and a migration's old pane alike —
    /// is HELD (unless it names a terminal in the superseded register, which
    /// is answered `TerminalSuperseded` first): answered
    /// [`CloseOutcome::HeldInFlight`], nothing mutated — and remembered per
    /// terminal, so the respawn can decide once who owns the row. Without it, a
    /// respawned child that exits 127 has its pty-exit close land on the row
    /// that is still bound to it, enqueue a coord `Closed` and revoke the
    /// workdir nonce the old pane uses. Keyed by SESSION, not by terminal, so it
    /// is in force BEFORE the spawn re-keys the row onto a terminal id nobody
    /// knows yet. Process-local, like `superseded_terminals`. LOCK ORDER —
    /// never held together with `map`.
    held_sessions: Mutex<HashMap<String, SessionHold>>,
    /// Sessions whose run ends wait for the outcome of a person's order
    /// ([`Self::hold_run_end`]).
    run_end_holds: Mutex<RunEndHolds>,
    /// Test seam: run once at the START of the next hold release, before its
    /// lock is taken — a close "landing" at exactly that instant.
    #[cfg(test)]
    release_hook: Mutex<Option<ReleaseHook>>,
    /// Terminals a HANDOFF close detached from their PTY holder (plan
    /// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
    /// Phase 0 probe 6): the process is still running and the next runner's
    /// boot sweep adopts it under the SAME record, so a close for one of them —
    /// a webview `pty-exit`, a late poll — is answered
    /// [`CloseOutcome::TerminalHandedOff`]: no mutation, no coord `Closed`, no
    /// workdir nonce revocation. Process-local and NOT consumed: this runner is
    /// exiting, and every close it still sees for such a terminal is wrong.
    handed_off_terminals: Mutex<HashSet<String>>,
    /// Process-local ORDER of provider SessionStart hooks: a monotonic counter
    /// and, per session id, the counter value of the most recent hook that
    /// reported it ([`Self::note_session_start_hook`]). It answers "which of the
    /// open sessions on this terminal STARTED most recently", which
    /// [`Self::latest_open_on_terminal`] needs: `confirmed_at` is monotonic (a
    /// typed `claude --resume X` of a session confirmed earlier keeps X's OLD
    /// stamp) and `last_seen_at` is bumped by every liveness touch of every
    /// open record. The durable twin is
    /// [`TerminalSessionRecord::last_session_start_at`], which carries the
    /// order across a restart — a holder-adopted pane fires no new hook. This
    /// counter only breaks that stamp's ties and wall-clock steps.
    /// LOCK ORDER — `map` then this, never the reverse.
    session_start_hooks: Mutex<(u64, HashMap<String, u64>)>,
    /// Optional write-only sink for the append-only snapshot HISTORY
    /// ([`crate::session::snapshot_history`], Phase 4 of the session-restore
    /// shim-fix plan). When attached, every layout-meaningful mutation
    /// (open/close/rename/rekey/remove/confirm) appends one complete
    /// snapshot of the registry to the durable JSONL audit trail. The
    /// history is DERIVED from this store — never read back by it or by the
    /// restore path.
    snapshot_history: OnceLock<Arc<SnapshotHistory>>,
    /// Optional observation epoch ([`crate::session::observation_epoch`]): the
    /// last instant the liveness poll could see the process table, for the
    /// prior process (latched at boot) and for this one. Restore admission
    /// bounds the open-row anchor by it ([`RestoreAnchors`]). Unattached →
    /// no prior epoch, and this process has never observed.
    observation_epoch: OnceLock<Arc<ObservationEpoch>>,
    /// Whether the prior shutdown marker attests a FINISHED teardown
    /// ([`crate::session::shutdown_marker::BootClassification::teardown_complete`]),
    /// attached at boot beside the epoch. It decides whether the marker may
    /// anchor open rows ([`RestoreAnchors`]). Unattached → the marker the
    /// caller passes is used as it always was.
    prior_teardown_complete: OnceLock<bool>,
    /// Optional restore-registry → coord mirror (plan
    /// `2026-07-09-runner-session-history-cloud-sync` §3.4, Phase 4). When
    /// attached, every open-record write/refresh ([`record_open`](Self::record_open))
    /// and every confirmation flip ([`confirm_session`](Self::confirm_session)
    /// — confirmation changes the record's honest `restore_tier`) hands the
    /// merged record to the emitter, which gates (`session_metadata_sync_enabled`),
    /// debounces on the material wire fields, and enqueues a
    /// `restore-record` session event via the outbox. Best-effort by
    /// construction: the emitter swallows every failure and never blocks the
    /// registry write on the network (the drain loop does the pushing).
    /// Unattached (tests, ephemeral fallbacks) → no-op.
    restore_emitter: OnceLock<Arc<RestoreRecordEmitter>>,
    /// Optional session RUN emitter (plan
    /// `2026-10-23-session-duration-by-work-type-and-per-device-session-load`,
    /// Phase 4). When attached, every transition that begins a run (an open
    /// confirmed record — [`Self::record_open`], [`Self::confirm_session`]),
    /// every fact learned mid-run ([`Self::record_spawn_facts`],
    /// [`Self::note_first_command`]) and every close of a counted run (the
    /// explicit / pty-exit / poll-dead close, `record_open`'s supersede arms,
    /// the boot collision repair) hands the record to the emitter, which gates,
    /// debounces and enqueues a `session_run` outbox row. Emitted AFTER the
    /// durable local write and outside the map lock. Unattached → no-op.
    run_emitter: OnceLock<Arc<RunRecordEmitter>>,
    /// Optional transcript-existence probe. Read at two points: write time, to
    /// stamp every snapshot-history entry ([`SnapshotSession::restorable`] /
    /// `transcript_exists`), and list time, by callers going through
    /// [`Self::probe_transcript_exists`].
    ///
    /// The registry's own SELECTION logic never consults it: `restorable_records`
    /// and the reconcile paths are unchanged by an attached probe, so it cannot
    /// add or remove restore candidates. What it does feed is the honest
    /// restore TIER the frontend classifier picks — a candidate with no
    /// transcript is still restored as a terminal, just never `--resume`d.
    /// Unattached → every read is `None` ("not probed"), never `false`.
    transcript_probe: OnceLock<Arc<dyn TranscriptProbe>>,
    /// Optional close observer (session-identity fabric Phase 3, review W2):
    /// invoked with the `claude_session_id` AFTER a record actually flips
    /// open→closed (never on a repeat/absent close). main.rs attaches a
    /// closure that calls `AiCoordRegistrar::close_session_of_record` (through a Weak,
    /// avoiding the Arc cycle with the registrar's attached store), so
    /// sniffed-registered sessions don't accrue as never-closing
    /// `coord.sessions` rows when their terminal dies. A csid the registrar
    /// never registered no-ops inside `close_session_of_record` (index miss).
    /// Unattached (tests, ephemeral fallbacks) → no-op.
    close_observer: OnceLock<CloseObserver>,
    /// Optional finish observer (plan
    /// `2026-09-01-session-finished-marker-and-unfinished-resume` §5.2):
    /// invoked with the resulting record AFTER [`Self::set_finished`] durably
    /// writes a change coord must hear about — a mark coord has not ACKed yet
    /// (`finished_at: Some`), or an unmark (`finished_at: None`). main.rs
    /// attaches a closure that enqueues the matching outbox row through
    /// `AiCoordRegistrar::finish_session` / `unfinish_session`, which is what
    /// makes coord authoritative for the marker rather than blind to it — and
    /// keeps an unmark from leaving coord saying `finished`. Unattached
    /// (tests, ephemeral fallbacks) → every change stays local-only.
    finish_observer: OnceLock<FinishObserver>,
    /// Unix millis at which THIS runner process booted — the line between the
    /// PRIOR process's rows and this one's own activity. The restore anchor
    /// ([`RestoreAnchors`]) judges a row stamped before it against the prior
    /// process's last moment of life, so a restore this process performs (a
    /// `record_open` re-assert stamps `last_seen_at = now`) can never move the
    /// window the rest of that cohort is measured against. Production:
    /// [`crate::session::session_ledger::process_boot_ms`]. Tests:
    /// `i64::MAX` (every fixture row is the prior life) unless a test sets it
    /// with [`Self::set_boot_ms_for_test`].
    boot_ms: AtomicI64,
    /// Serializes [`Self::set_finished`] END TO END — the map mutation AND the
    /// finish-observer hand-off — so the order coord's outbox receives
    /// finished / working rows in is the order the local marker changed in.
    ///
    /// Without it the observer runs after the map guard is released, so a
    /// finish (or a no-op retry carrying a snapshot) and a concurrent unmark
    /// could enqueue in the opposite order to their local writes, leaving
    /// coord `finished` while the local record is unmarked. Taken BEFORE the
    /// map lock, and never taken by the observer or anything it calls, so it
    /// adds no lock cycle.
    ///
    /// The registrar's late-delivery paths (`AiCoordRegistrar::register_inner`'s
    /// re-offer and `deliver_owed_finish`) read and enqueue through
    /// [`SessionLifecycleStore::with_unsynced_finished_records`], which holds
    /// this same lock, so a late delivery cannot land its `Finished` after a
    /// concurrent unmark's `working` either.
    finish_forward: Mutex<()>,
    /// Session ids THIS process bound to a terminal or matched by id — the
    /// line [`evictable_dead_occupant`] draws between "this process's record"
    /// and "a prior-boot leftover". In memory on purpose: it is a fact about
    /// this process, so it needs no persistence and no wall-clock comparison.
    /// Written only while the map lock is held (lock order: map, then this).
    /// See [`Self::bound_by_this_process`].
    bound_this_process: Mutex<HashSet<String>>,
    /// The pane the frontend CREATED to run a session, per Claude session —
    /// the boot restore's and Resume-in-new-tab's new tab, noted before the
    /// resume is typed into it
    /// ([`Self::note_pane_created_for`]). The one proof that a resume's pane
    /// is the session's own (review r13 A1): a restore marker names no pane,
    /// and a capture bind or a zone backstop can re-open the session on any
    /// tab. Keyed by session, not record, so it holds for a CLOSED record the
    /// resume is about to re-open. In memory on purpose: the note and the
    /// open it vouches for happen in one process. Bounded: a note is consumed
    /// by the first mark it vouches for, and each new note drops the notes
    /// whose tab has closed ([`Self::retain_created_panes`]).
    created_panes: Mutex<HashMap<String, String>>,
    /// The highest `finished_at` an UNMARK cleared, per Claude session, so the
    /// next mark of that session is stamped past it ([`restamp_at`]). Without
    /// it an unmark and a re-mark inside one millisecond give the new mark the OLD stamp, and a late ACK of the old
    /// mark (the ACK matcher compares `finished_at`) would sync the new one.
    /// Consumed by the next mark. Process-local by design: it only needs to
    /// outlive a sub-millisecond window. Taken only while the `map` lock is
    /// held (lock order `map` then this).
    unmarked_stamps: Mutex<HashMap<String, i64>>,
    /// Whether, and how, this store's snapshot is DEGRADED ([`load_map`]):
    /// this load, or an earlier one whose marker file
    /// ([`degraded_marker_path`]) is still on disk, could not read the
    /// snapshot in full — the read failed, the file was not a JSON object, or
    /// a malformed row was dropped. Each starts the map without records the
    /// file held, so an id the map does not hold may still be a live session.
    /// Durable by the marker: a compaction that rewrites the snapshot from the
    /// partial map, or a restart, does not clear it — only deleting the marker
    /// does ([`Self::clear_degraded_marker`], or by hand). An encoded
    /// `Option<DegradedLoad>` ([`DegradedLoad::encode`]). Written only under
    /// the `map` lock (or before the store exists), and read under it by
    /// [`Self::get_checked`], so the cause it answers is the cause that held
    /// when the record was found missing. Set at [`Self::open`] and re-set by
    /// [`Self::reload_from_disk`].
    load_degraded: AtomicU8,
    /// Whether this process may write the snapshot. `false` when a degraded
    /// load could not PRESERVE the original snapshot (the marker or the
    /// quarantine copy failed — [`quarantine_degraded_snapshot`]): writing the
    /// partial map over a snapshot whose read failed would destroy the very
    /// records the load could not read. While `false`, [`Self::compact`] and
    /// [`Self::reload_from_disk`] keep the WAL and never touch the snapshot.
    snapshot_writable: AtomicBool,
    /// Where this store's run numbers come from. A leaf lock, taken under
    /// `map`.
    run_counter: Arc<RunSeqCounter>,
}

/// What [`SessionLifecycleStore::redirect_finish`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectFinish<R> {
    /// The mark is no longer finished at the caller's `finished_at` (unmarked,
    /// restamped) or its finish is in flight again: nothing was sent.
    MarkChanged,
    /// The mark's row already is the target (a concurrent redirect won).
    AlreadyOnRow,
    /// The finish heal re-addressed the mark
    /// ([`TerminalSessionRecord::finish_coord_readdressed`]): coord's observed
    /// live row outranks the caller's local inference, so nothing was sent.
    HealReaddressed,
    /// The sender ran, under `finish_forward`; its verdict.
    Ran(R),
}

/// Boxed close-observer callback (see `SessionLifecycleStore::close_observer`).
/// Newtype so the store can keep `#[derive(Debug)]`.
struct CloseObserver(Box<dyn Fn(&str) + Send + Sync>);

/// Boxed finish-observer callback (see `SessionLifecycleStore::finish_observer`).
/// Returns whether the change it was told about reached the coord outbox.
struct FinishObserver(Box<dyn Fn(&TerminalSessionRecord) -> FinishSync + Send + Sync>);

/// Whether a finished-marker change was handed to coord — the verdict
/// `POST /sessions/{id}/finish` reports, so a local-only mark can never read
/// as a coord write.
///
/// Decided at ENQUEUE time: `Queued` means the outbox holds a row addressed to
/// `coord_session_id`, not that coord has applied it. `finishSynced` on the
/// record (stamped by the drain's ACK) is the later, stronger answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishSync {
    /// An outbox row addressed to this coord session is queued.
    Queued { coord_session_id: uuid::Uuid },
    /// Nothing was queued; the change is local-only, for this reason.
    LocalOnly(LocalOnlyReason),
}

/// Why a finished-marker change stayed local-only. See [`FinishSync`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalOnlyReason {
    /// No coord session id resolves for this session on any runner plane.
    NoCoordSession,
    /// A coord id resolved, but the outbox write failed.
    OutboxWriteFailed,
    /// Nothing forwarded the change: no finish observer is attached (tests,
    /// ephemeral stores), or the registrar it forwards to has been dropped.
    NoForwarder,
    /// The mark is already synced (coord ACKed it), so no coord write was
    /// owed and none was queued: a no-op re-run on a synced mark, or a no-op
    /// unmark.
    NotRequeued,
}

impl LocalOnlyReason {
    /// The wire spelling (`coord.reason` in the finish route's response).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoCoordSession => "no_coord_session",
            Self::OutboxWriteFailed => "outbox_write_failed",
            Self::NoForwarder => "no_forwarder",
            Self::NotRequeued => "not_requeued",
        }
    }
}

/// What a [`SessionLifecycleStore::set_finished`] call actually changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishChange {
    /// The marker itself was written: a fresh mark, a RESTAMP of an existing
    /// one (a re-finish that carried a reason — `finished_at` moved to now and
    /// coord is owed the write again), or an unmark.
    Marker,
    /// Nothing was written — the marker was already in the requested state and
    /// no reason was sent (a read-back, or the retry door). The timestamp did
    /// not move.
    None,
}

impl FinishChange {
    /// The wire spelling (`changed` in the finish route's response).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Marker => "marker",
            Self::None => "none",
        }
    }
}

/// Why [`SessionLifecycleStore::set_finished`] produced no [`FinishOutcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetFinishedError {
    /// The id is unknown to this lifecycle registry — and ONLY that. The
    /// finish route answers `404`.
    UnknownSession,
    /// The registry could not be read (its lock is poisoned), so whether the
    /// id is known is itself unknown. Never collapsed into
    /// [`Self::UnknownSession`]: the finish route answers `500`.
    Unavailable,
}

/// The registry could not be read (its lock is poisoned) — returned by the
/// `_checked` readers so "unreadable" is never collapsed into "no record".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistryUnavailable;

/// How a DEGRADED snapshot stands ([`load_map`]) — what an operator may and
/// may not do with the files beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DegradedLoad {
    /// This load could not read the snapshot in full and PRESERVED the
    /// original as a `.quarantine-<ms>` sibling, beside the `.degraded` marker.
    Quarantined,
    /// This load could not read the snapshot in full and could NOT preserve it
    /// (the marker or the quarantine failed). The snapshot on disk is the
    /// ONLY copy of the rows the load lost, and the store will not write it.
    OnlyCopy,
    /// This load read the snapshot in full, but an earlier load's `.degraded`
    /// marker is still on disk. Whatever that load preserved is a
    /// `.quarantine-<ms>` sibling, if anything is.
    FromEarlierLoad,
}

impl DegradedLoad {
    fn encode(state: Option<Self>) -> u8 {
        match state {
            None => 0,
            Some(Self::Quarantined) => 1,
            Some(Self::OnlyCopy) => 2,
            Some(Self::FromEarlierLoad) => 3,
        }
    }

    fn decode(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Quarantined),
            2 => Some(Self::OnlyCopy),
            3 => Some(Self::FromEarlierLoad),
            _ => None,
        }
    }
}

/// Why [`SessionLifecycleStore::get_checked`] cannot say whether it holds a
/// record — decided under the store's lock, so the cause is the one that held
/// when the record was found missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordUnknown {
    /// The store's lock is poisoned: nothing can be read.
    Poisoned,
    /// The snapshot is DEGRADED and does not hold the id: the record may be
    /// one a load lost.
    Degraded(DegradedLoad),
}

/// The result of a [`SessionLifecycleStore::set_finished`] call on a KNOWN
/// session: the record as it now stands, what changed, and whether coord was
/// told.
#[derive(Debug, Clone)]
pub struct FinishOutcome {
    pub record: TerminalSessionRecord,
    pub changed: FinishChange,
    pub coord: FinishSync,
}

impl FinishOutcome {
    /// The wire body both finish doors answer with — `POST
    /// /sessions/{id}/finish` and the `terminal_session_set_finished` Tauri
    /// command:
    ///
    /// ```json
    /// {"success": true, "session": <record>,
    ///  "changed": "marker" | "none",
    ///  "coord": {"queued": bool, "coordSessionId": <uuid|null>,
    ///            "reason": null | "no_coord_session" | "outbox_write_failed"
    ///                      | "no_forwarder" | "not_requeued"}}
    /// ```
    ///
    /// `coord.queued` is decided at enqueue time; `session.finishSynced` is
    /// the later verdict the drain's ACK stamps. A caller that must know coord
    /// APPLIED the mark re-reads `finishSynced`.
    ///
    /// `changed: "marker"` on an already-finished session is a RESTAMP: the
    /// mark's `finishedAt` moved to now and `finishSynced` is `false` again
    /// until coord ACKs the re-sent write. That write carries the new time
    /// (as `last_progress_at`), never the reason text: the `Finished` row's
    /// payload carries no reason, so a reason lives in the local record only.
    pub fn response_json(&self) -> serde_json::Value {
        let coord = match self.coord {
            FinishSync::Queued { coord_session_id } => serde_json::json!({
                "queued": true,
                "coordSessionId": coord_session_id.to_string(),
                "reason": null,
            }),
            FinishSync::LocalOnly(reason) => serde_json::json!({
                "queued": false,
                "coordSessionId": null,
                "reason": reason.as_str(),
            }),
        };
        let mut session = serde_json::to_value(&self.record).unwrap_or_default();
        // The record omits `finishSynced` when false (compact on disk); the
        // response ALWAYS carries it, so a caller never has to read an absent
        // key as `false` — absence would be indistinguishable from a build
        // that predates the field.
        if let Some(obj) = session.as_object_mut() {
            obj.insert(
                "finishSynced".to_string(),
                serde_json::Value::Bool(self.record.finish_synced),
            );
            // What the flag is, so no reader takes it for coord's state.
            obj.insert(
                "finishSyncedIs".to_string(),
                serde_json::Value::String("runner_local_ack_flag".to_string()),
            );
        }
        serde_json::json!({
            "success": true,
            "session": session,
            "changed": self.changed.as_str(),
            "coord": coord,
        })
    }
}

impl std::fmt::Debug for FinishObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FinishObserver")
    }
}

impl std::fmt::Debug for CloseObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CloseObserver")
    }
}

impl SessionLifecycleStore {
    /// Open (or initialize) the store at `path`: load the JSON snapshot, then
    /// replay the sibling write-ahead log over it.
    ///
    /// A TORN TAIL (the process died mid-append) is dropped, never fatal — see
    /// [`replay_wal`]. When the replay found anything it could not use (a torn
    /// tail or an unparsable line), the store is compacted immediately so the
    /// next append can never be concatenated onto a partial line.
    ///
    /// For a reader, or a store that reports no runs: it numbers runs in memory,
    /// and [`Self::attach_run_record_emitter`] refuses it an emitter that counts
    /// by another counter, so no such number ever leaves this process.
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::open_with_counter(path, Arc::new(RunSeqCounter::in_memory()))
    }

    /// [`Self::open`] for the store that reports runs: their numbers come from
    /// `run_counter`, which is raised by every row's number first.
    pub fn open_with_counter(
        path: impl AsRef<Path>,
        run_counter: Arc<RunSeqCounter>,
    ) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Pin this process's run-accounting boot instant now, at boot, before
        // any restore reads it.
        let _ = process_boot_ms();
        let wal_path = wal_path_for(&path);
        let (mut map, load_degraded, snapshot_writable) = load_map(&path);
        let replay = replay_wal(&wal_path, &mut map);
        // A held row is unbound by rule; a file written before the rule (or by
        // hand) may still carry its old terminal id.
        let detached = detach_held_rows(&mut map, Utc::now().timestamp_millis());
        run_counter.raise(map.iter().map(|(id, rec)| (id.as_str(), rec.run.seq)));
        let store = Self {
            path,
            wal_path,
            wal: Mutex::new(WalWriter::default()),
            map: Mutex::new(map),
            superseded_terminals: Mutex::new(HashSet::new()),
            held_sessions: Mutex::new(HashMap::new()),
            run_end_holds: Mutex::new(RunEndHolds::default()),
            #[cfg(test)]
            release_hook: Mutex::new(None),
            handed_off_terminals: Mutex::new(HashSet::new()),
            session_start_hooks: Mutex::new((0, HashMap::new())),
            snapshot_history: OnceLock::new(),
            observation_epoch: OnceLock::new(),
            prior_teardown_complete: OnceLock::new(),
            restore_emitter: OnceLock::new(),
            run_emitter: OnceLock::new(),
            transcript_probe: OnceLock::new(),
            close_observer: OnceLock::new(),
            finish_observer: OnceLock::new(),
            boot_ms: AtomicI64::new(default_boot_ms()),
            finish_forward: Mutex::new(()),
            bound_this_process: Mutex::new(HashSet::new()),
            created_panes: Mutex::new(HashMap::new()),
            unmarked_stamps: Mutex::new(HashMap::new()),
            load_degraded: AtomicU8::new(DegradedLoad::encode(load_degraded)),
            snapshot_writable: AtomicBool::new(snapshot_writable),
            run_counter,
        };
        if replay.applied > 0 || replay.damaged {
            info!(
                applied = replay.applied,
                damaged = replay.damaged,
                path = %store.wal_path.display(),
                "session_lifecycle_store: replayed write-ahead log — folding into the snapshot"
            );
        }
        if detached > 0 {
            info!(
                detached,
                "session_lifecycle_store: detached held rows from their old terminals at load"
            );
        }
        if replay.applied > 0 || replay.damaged || detached > 0 {
            store.compact();
        }
        Ok(store)
    }

    /// Attach the close observer (once, at startup) — invoked with the
    /// `claude_session_id` after every real open→closed transition
    /// ([`Self::record_close`]). See the field doc for the production wiring
    /// (coord session-row closure, fabric Phase 3 / review W2). Without it
    /// every close is local-only, the pre-Phase-3 behavior.
    pub fn attach_close_observer(&self, f: impl Fn(&str) + Send + Sync + 'static) {
        if self.close_observer.set(CloseObserver(Box::new(f))).is_err() {
            warn!("session_lifecycle_store: close observer already attached — ignoring");
        }
    }

    /// Attach the finish observer (once, at startup) — invoked with the
    /// resulting record after every [`Self::set_finished`] write that owes
    /// coord a write: an unsynced mark, or an unmark. See the field doc for
    /// the production wiring. Without it every change is local-only.
    pub fn attach_finish_observer(
        &self,
        f: impl Fn(&TerminalSessionRecord) -> FinishSync + Send + Sync + 'static,
    ) {
        if self
            .finish_observer
            .set(FinishObserver(Box::new(f)))
            .is_err()
        {
            warn!("session_lifecycle_store: finish observer already attached — ignoring");
        }
    }

    /// Attach the append-only snapshot-history sink (once, at startup).
    /// Without an attached sink every history hook is a no-op — the store
    /// works standalone (tests, ephemeral fallbacks).
    pub fn attach_snapshot_history(&self, history: Arc<SnapshotHistory>) {
        if self.snapshot_history.set(history).is_err() {
            warn!("session_lifecycle_store: snapshot history already attached — ignoring");
        }
    }

    /// Attach the observation epoch (once, at startup, BEFORE the restore
    /// census latches — it is an admission input).
    pub fn attach_observation_epoch(&self, epoch: Arc<ObservationEpoch>) {
        if self.observation_epoch.set(epoch).is_err() {
            warn!("session_lifecycle_store: observation epoch already attached — ignoring");
        }
    }

    /// The attached observation epoch — the liveness poll records its
    /// successful ticks through it.
    pub fn observation_epoch(&self) -> Option<&Arc<ObservationEpoch>> {
        self.observation_epoch.get()
    }

    /// Attach whether the prior shutdown's teardown finished (once, at
    /// startup, BEFORE the restore census latches — it is an admission input).
    pub fn attach_prior_teardown_complete(&self, complete: bool) {
        if self.prior_teardown_complete.set(complete).is_err() {
            warn!("session_lifecycle_store: prior teardown bit already attached — ignoring");
        }
    }

    /// Attach the restore-record cloud-mirror emitter (once, at startup).
    /// Without an attached emitter the mirror hooks are no-ops — the store
    /// works standalone (tests, ephemeral fallbacks).
    pub fn attach_restore_record_emitter(&self, emitter: Arc<RestoreRecordEmitter>) {
        if self.restore_emitter.set(emitter).is_err() {
            warn!("session_lifecycle_store: restore-record emitter already attached — ignoring");
        }
    }

    /// Attach the session RUN emitter (once, at startup). Without one every
    /// run hook is a no-op — the store works standalone. One that counts by
    /// another counter than this store is refused: the two planes would give the
    /// same number to two runs.
    pub fn attach_run_record_emitter(&self, emitter: Arc<RunRecordEmitter>) {
        if !Arc::ptr_eq(emitter.counter(), &self.run_counter) {
            error!("session_lifecycle_store: run-record emitter counts by another counter — not attached, this store reports no runs");
            return;
        }
        if self.run_emitter.set(emitter).is_err() {
            warn!("session_lifecycle_store: run-record emitter already attached — ignoring");
        }
    }

    /// Hand one record's run event to the attached emitter, if any. Called
    /// AFTER the durable write, outside the map lock; best-effort by
    /// construction.
    fn emit_run(&self, rec: &TerminalSessionRecord, event: RunEvent) {
        if let Some(emitter) = self.run_emitter.get() {
            emitter.emit(rec, event);
        }
    }

    /// Attach the transcript-existence probe (once, at startup). It stamps the
    /// restorability tuple onto snapshot-history entries AND answers
    /// [`Self::probe_transcript_exists`] for the boot-restore projection. Without
    /// it both read "not probed" — the store works standalone.
    pub fn attach_transcript_probe(&self, probe: Arc<dyn TranscriptProbe>) {
        if self.transcript_probe.set(probe).is_err() {
            warn!("session_lifecycle_store: transcript probe already attached — ignoring");
        }
    }

    /// Ask the attached transcript probe whether `session_id` has a provider
    /// transcript on disk.
    ///
    /// `None` means NOT PROBED (no probe attached) and callers MUST treat it as
    /// UNKNOWN — never as "absent".
    ///
    /// This is what lets the boot-restore projection tell an id whose
    /// conversation exists from one whose does not. `confirmed_at` cannot: it
    /// attests only that a provider session STARTED in the terminal (its
    /// SessionStart hook fired), while the transcript is written once the session
    /// carries messages — so a session launched and never used is confirmed
    /// forever with no transcript, and `claude --resume <id>` on it fails with
    /// "No conversation found" on every boot.
    ///
    /// Also `None` when `working_dir` is absent OR BLANK. A transcript path is
    /// DERIVED from the project dir, so without one the probe has nothing to
    /// stat — [`crate::session::reconcile::DiskTranscriptIndex`] answers a bare
    /// `false` there, which is "could not determine", NOT "does not exist".
    /// Gating on that raw `false` would downgrade a working-dir-less record to
    /// terminal-only and silently lose a resumable conversation, so the
    /// unanswerable case is mapped back to UNKNOWN here.
    ///
    /// Blank matters as much as absent because `""` is reachable: the
    /// hook-confirm merge writes `prior.working_dir.clone().unwrap_or_default()`
    /// (`install_effects_producer`), and unlike `config_dir` the registry does
    /// not normalize an empty `working_dir` away. An empty project path encodes
    /// to `""`, which stats a path that can never exist — a `false` that says
    /// nothing about the session.
    ///
    /// ## Known residual false-negative paths
    ///
    /// A `Some(false)` here is "the probe looked and found nothing at the path it
    /// derived", which is not quite "no transcript exists anywhere". Two ways to
    /// derive the wrong path, both fail-CLOSED (demote to terminal-only) rather
    /// than fail-open:
    ///
    /// 1. The transcript's location follows the PROVIDER PROCESS's cwd, while
    ///    this record carries the PTY's spawn cwd. `cd` then launch, and they
    ///    diverge permanently — the hook-confirm merge deliberately preserves
    ///    `prior.working_dir` (see the 2026-07-13 stranding incident), so it
    ///    never self-heals.
    /// 2. [`crate::session::reconcile::DiskTranscriptIndex::discover`] snapshots
    ///    the config-dir set ONCE at startup and ignores the record's own
    ///    `config_dir`, so a transcript under an account dir added later is
    ///    invisible. Contrast `past_sessions::resolve_transcript_path`, which
    ///    tries the record's `config_dir` first and re-discovers per call.
    ///
    /// Both degrade a restore to terminal-only (right cwd, fresh conversation)
    /// and neither loses data — the session stays resumable by hand from the
    /// Past Sessions surface, which uses the better resolver. Answering by
    /// SESSION ID across all project dirs (a walk of every project dir under
    /// every config dir) would remove the class outright and is the follow-up
    /// worth doing before anything DESTRUCTIVE (e.g. pruning transcript-less
    /// rows) is gated on this.
    pub fn probe_transcript_exists(
        &self,
        session_id: &str,
        working_dir: Option<&str>,
    ) -> Option<bool> {
        let working_dir = working_dir.filter(|s| !s.trim().is_empty())?;
        self.transcript_probe
            .get()
            .map(|p| p.transcript_exists(session_id, Some(working_dir)))
    }

    /// WHICH config dirs hold `session_id`'s transcript — the account
    /// evidence the boot restore uses when a record carries no `config_dir`.
    ///
    /// Guarded exactly like [`Self::probe_transcript_exists`]: `None` (UNKNOWN)
    /// for a missing/blank `working_dir`, for no attached probe, and for a
    /// probe that answers existence only. `Some(vec![])` is a real "no dir
    /// holds it". Shares that method's documented blind spots (the provider
    /// cwd vs the PTY cwd, and a config-dir set snapshotted at startup).
    pub fn probe_transcript_config_dirs(
        &self,
        session_id: &str,
        working_dir: Option<&str>,
    ) -> Option<Vec<std::path::PathBuf>> {
        let working_dir = working_dir.filter(|s| !s.trim().is_empty())?;
        self.transcript_probe
            .get()?
            .transcript_config_dirs(session_id, Some(working_dir))
    }

    /// Project the registry into snapshot entries, stamping restorability from
    /// the attached probe (if any). Shared by the change + heartbeat sinks so
    /// both stamp identically.
    fn snapshot_sessions(
        &self,
        snapshot: impl IntoIterator<Item = TerminalSessionRecord>,
    ) -> Vec<SnapshotSession> {
        let probe = self.transcript_probe.get();
        snapshot
            .into_iter()
            .map(|rec| SnapshotSession::from_record(&rec, probe.map(|p| p.as_ref())))
            .collect()
    }

    /// Mirror one just-written OPEN record to coord via the attached
    /// emitter, if any. Called AFTER the registry persist; best-effort by
    /// construction (the emitter gates, debounces, and swallows failures —
    /// it never fails the registry path).
    ///
    /// The transcript probe result is threaded through so the MIRRORED restore
    /// tier matches what this machine's own restore path will do. Without it the
    /// mirror advertises `restore_tier: "full"` (which `handoff` turns back into
    /// `origin: authoritative` + `confirmed_at`) for exactly the ids the local
    /// classifier now refuses to `--resume`.
    fn mirror_restore_record(&self, rec: &TerminalSessionRecord) {
        if rec.state != "open" {
            return;
        }
        if let Some(emitter) = self.restore_emitter.get() {
            emitter.emit(
                rec,
                self.probe_transcript_exists(&rec.claude_session_id, rec.working_dir.as_deref()),
            );
        }
    }

    /// Append a CHANGE entry for the records this mutation actually touched,
    /// if a history sink is attached. Called by every layout-meaningful
    /// mutation AFTER the registry write; best-effort by construction (the sink
    /// never fails the registry path).
    ///
    /// PER-RECORD, not the full registry: an append used to serialize every
    /// session in the store on every mutation, making the audit trail O(N) per
    /// spawn and the aggregate O(N²) — the same cost class the WAL removed from
    /// the registry itself. The only reader,
    /// [`crate::session::snapshot_history::read_all_snapshot_sessions`], already
    /// merges newest-`ts`-per-session-id across lines, so a delta line and a
    /// whole-registry line reconstruct identically. The 5-minute HEARTBEAT
    /// ([`Self::snapshot_heartbeat`]) still writes the FULL registry and remains
    /// the recovery anchor.
    fn snapshot_change(&self, changed: impl IntoIterator<Item = TerminalSessionRecord>) {
        if let Some(history) = self.snapshot_history.get() {
            let sessions = self.snapshot_sessions(changed);
            if sessions.is_empty() {
                return;
            }
            history.record_change(sessions);
        }
    }

    /// Append a HEARTBEAT snapshot of the full registry to the history sink,
    /// if attached. Called periodically by the liveness poll; the sink
    /// itself enforces the minimum heartbeat spacing, so calling this every
    /// poll tick is cheap.
    pub fn snapshot_heartbeat(&self) {
        // Idle compaction: the liveness poll is the store's periodic tick, so
        // fold any accumulated WAL into the snapshot here. Runs whether or not
        // a history sink is attached, and does nothing when no mutation has
        // landed since the last fold — an idle runner converges on a compact
        // snapshot without any mutation ever paying an O(N) rewrite.
        self.compact_if_dirty();
        let Some(history) = self.snapshot_history.get() else {
            return;
        };
        // Most ticks land inside the spacing: ask first, because building the
        // snapshot looks for every session's transcript in every account dir.
        if !history.heartbeat_due() {
            return;
        }
        // Clone the records OUT of the lock before projecting: the probe stats
        // the disk, and holding the registry mutex across filesystem I/O would
        // let a slow/hung volume block every session write in the runner.
        let records: Vec<TerminalSessionRecord> = match self.map.lock() {
            Ok(m) => m.values().cloned().collect(),
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on snapshot_heartbeat");
                return;
            }
        };
        history.record_heartbeat(self.snapshot_sessions(records));
    }

    /// Insert or refresh a session by `claude_session_id`. If a record
    /// already exists, its `opened_at` is preserved; the record is always
    /// (re-)marked `open` (clearing `closed_at` / `close_reason`), its
    /// mutable fields are refreshed, and `last_seen_at` is bumped to now.
    /// A brand-new record sets `opened_at == last_seen_at == now`. Atomic-
    /// writes after mutating.
    pub fn record_open(&self, rec: TerminalSessionRecord) {
        let now = Utc::now().timestamp_millis();
        let (merged, superseded, runs) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on record_open");
                    return;
                }
            };
            // A bind is the INCOMING write naming a terminal: a re-record with
            // a blank terminal over a bound row (sticky in `open_locked`) binds
            // nothing, so the merged record's terminal is not the test.
            let incoming_terminal = rec.terminal_id.clone();
            let bound = self.bound_by_this_process(&rec.claude_session_id);
            self.continue_held_run(&mut m, &rec);
            let (merged, superseded, runs) = Self::open_locked(
                &mut m,
                rec,
                now,
                PaneInherit::FromPane,
                bound,
                &self.run_counter,
            );
            self.note_bound(&merged.claude_session_id, &incoming_terminal);
            self.persist(m, &open_deltas(&merged, &superseded));
            (merged, superseded, runs)
        };
        self.finish_open(merged, superseded, runs);
    }

    /// The post-write half of every open ([`Self::record_open`],
    /// [`Self::open_successor_if_unchanged`]): the snapshot-history entry and
    /// the Phase 4 cloud mirror, both AFTER the durable local write and both
    /// from the MERGED record (origin/confirmation preservation applied). The
    /// run-ledger events the open made due (`runs`) go out first.
    fn finish_open(
        &self,
        merged: TerminalSessionRecord,
        superseded: Vec<TerminalSessionRecord>,
        runs: OpenRuns,
    ) {
        // Run ledger — the superseded tenants' runs end before the new one
        // starts, the order they happened in on this terminal.
        self.queue_ends(runs.ends);
        if runs.began {
            self.emit_run(&merged, RunEvent::Start);
        }
        self.snapshot_change(std::iter::once(merged.clone()).chain(superseded));
        self.mirror_restore_record(&merged);
    }

    /// The whole mutation of [`Self::record_open`], applied to the map the
    /// caller holds locked: returns the merged record, every sibling it
    /// superseded, and the run-ledger events due. The caller persists [`open_deltas`] of the two under the
    /// same lock, then calls [`Self::finish_open`].
    ///
    /// `inherit` says whether a brand-new record may take the pane's spawn
    /// facts (see the W-B block below): [`PaneInherit::Never`] for a record
    /// that is new to the map only because its own earlier record was just
    /// removed (the dead-pane eviction arm), whose facts are that session's,
    /// never the live pane's.
    ///
    /// `bound` is [`Self::bound_by_this_process`] for `rec`'s id, read before
    /// this write: it decides whether a move off another pane ends that pane's
    /// run (below).
    pub(super) fn open_locked(
        m: &mut HashMap<String, TerminalSessionRecord>,
        rec: TerminalSessionRecord,
        now: i64,
        inherit: PaneInherit,
        bound: bool,
        run_counter: &RunSeqCounter,
    ) -> (TerminalSessionRecord, Vec<TerminalSessionRecord>, OpenRuns) {
        // Normalize a stray empty/whitespace-only config_dir to None: it must
        // never become a bogus `CLAUDE_CONFIG_DIR=""` on resume, and the sticky
        // guard below must treat "no account reported" uniformly as None (so an
        // empty incoming does not clobber a known-good binding).
        // Same normalization for the D1 identity fields: the sticky guards
        // below read `None` as "not reported", so a blank must become `None`
        // here or it would clobber a known-good account/name.
        let rec = TerminalSessionRecord {
            config_dir: non_empty(rec.config_dir),
            account_label: non_empty(rec.account_label),
            account_wrapper: non_empty(rec.account_wrapper),
            session_name: non_empty(rec.session_name),
            name_source: non_empty(rec.name_source),
            tenant_id: non_empty(rec.tenant_id),
            task_run_id: non_empty(rec.task_run_id),
            restore_tier: non_empty(rec.restore_tier),
            gate_id: non_empty(rec.gate_id),
            gate_consuming_device_id: non_empty(rec.gate_consuming_device_id),
            gate_dispatched_at: non_empty(rec.gate_dispatched_at),
            ..rec
        };
        // Captured before `rec`'s fields are moved into the entry below — used
        // after the entry mutation to evict any phantom sibling on the same
        // terminal (see the supersede scan further down).
        let new_id = rec.claude_session_id.clone();
        let new_terminal_id = rec.terminal_id.clone();
        let new_is_authoritative =
            normalize_origin(rec.origin.clone()).as_deref() == Some(ORIGIN_AUTHORITATIVE);
        // A bind that carries confirmation proves a real session owns the
        // terminal, regardless of origin (authoritative OR the launch-agnostic
        // `observed` bind). `confirmed_at` is `Option<i64>` (Copy) — safe to
        // read here before `rec`'s fields are moved into the entry below.
        let new_is_confirmed = rec.confirmed_at.is_some();
        // W-B: a BRAND-NEW record binding a terminal inherits the pane's
        // spawn facts — the tenant the spawn chose (`tenant_id`) and the
        // device default it was spawned under (`spawn_device_default`) — from
        // the open records already on that terminal. The seam records a
        // provisional row at spawn; an account launcher then types `claude
        // --session-id <its own id>`, the SessionStart hook records its row, a
        // binder re-binds, `/clear` opens a successor — and the tenancy report
        // and the session owner read THAT row. Without this a pane spawned
        // choosing B on a device defaulting to A would read, for every later
        // id, "chose nothing, spawned under A" wherever the pane's coord slot
        // names no tenant (the create window before the bind, a failed
        // registration, a holder-adopted pane before its re-bind).
        //
        // DONORS (review r10 A2, r11 A3, r12 A1): only records whose facts
        // are THIS pane's — `pane_native_terminal` naming this terminal, a
        // PERSISTED mark, so a restart or a holder adoption (which keeps the
        // terminal id) keeps the pane's donors — donate. That is a record
        // opened brand-new here, and an EXISTING session's record re-opened
        // on a pane the runner created to run it, which this open leaves
        // unmarked and the spawn marks after it
        // (`SessionLifecycleStore::mark_pane_native`; the field doc lists
        // those spawns). A resume typed into a shell the runner did not
        // create for it keeps the tenant ITS spawn chose, which says nothing
        // about this pane: a pane whose first `claude` was a typed `claude
        // --resume X` holds X alone once the hook's open supersedes the seam
        // pin, and a `/clear` there must not hand X's old tenant C to the new
        // id over the pane's own slot. A record written before the mark
        // existed reads unmarked and donates nothing.
        //
        // UNANIMITY (review r9 A2/A4, r10 A1): among the donors, a field is
        // inherited only when every donor that carries it carries the SAME
        // value — never the first one a HashMap yields. When the donors that
        // carry a TENANT disagree, NEITHER field is inherited: the spawn
        // default is a device fact two sessions usually share, and handing it
        // alone to a new id would make that id resolve, with no data plane, to
        // a default no session there chose. Otherwise the fields are taken
        // per field, not as a pair: the spawn row carries its tenant before
        // `record_spawn_device_default` stamps the default, so a pane can hold
        // a donor with the tenant alone beside one with both, and requiring
        // the pair would make that pane inherit neither. Per field, every
        // inherited value is one each donor carrying it agrees on, so the pair
        // cannot contradict any donor.
        //
        // A record that already EXISTED (a resume/restore) never inherits: its
        // spawn was not this terminal's. Nor does one `inherit` opts out
        // (`PaneInherit::Never`: the dead-pane eviction arm, whose record is
        // new to the map only because its own was just removed). Only a field
        // the incoming record does not carry is inherited.
        let is_new_record = !m.contains_key(&rec.claude_session_id);
        let inherits =
            inherit == PaneInherit::FromPane && is_new_record && !new_terminal_id.trim().is_empty();
        let donors = || {
            m.values().filter(|o| {
                o.state == "open"
                    && o.terminal_id == new_terminal_id
                    && o.pane_native_terminal.as_deref() == Some(new_terminal_id.as_str())
            })
        };
        let (inherited_tenant, inherited_spawn_default) = if inherits {
            match Agreement::of(donors().map(|o| o.tenant_id.as_ref())) {
                Agreement::Disagree => (None, None),
                tenant_agreed => (
                    rec.tenant_id
                        .is_none()
                        .then(|| tenant_agreed.value())
                        .flatten(),
                    if rec.spawn_device_default.is_none() {
                        Agreement::of(donors().map(|o| o.spawn_device_default.as_ref())).value()
                    } else {
                        None
                    },
                ),
            }
        } else {
            (None, None)
        };
        // Run ledger (plan
        // `2026-10-23-session-duration-by-work-type-and-per-device-session-load`,
        // Phase 4). The id's open row sits on ANOTHER pane, left there by a
        // previous process: that run ended with it, as on the eviction paths
        // (`end_evicted_run`). Drawn here because the typed-resume sniff moves
        // the row before the SessionStart hook arrives. A row this process
        // bound — a holder-adopted pane included — kept running past the boot,
        // so its run is not ended at it.
        let left_run = m
            .get_mut(&rec.claude_session_id)
            .filter(|r| {
                !bound
                    && !new_terminal_id.trim().is_empty()
                    && !r.terminal_id.trim().is_empty()
                    && r.terminal_id != new_terminal_id
            })
            .and_then(|r| boot_restore_boundary(r, process_boot_ms(), run_counter));
        // Whether this write RE-OPENS a closed record — a new open
        // interval, so a new run once confirmed (D1: `run_seq + 1`).
        let reopening = m
            .get(&rec.claude_session_id)
            .is_some_and(|e| e.state != "open");
        // Or a CONFIRMED write onto an OPEN record whose run already ended
        // — a provider started again in it (a resume typed into a
        // terminal-only-restored tile, a boot resume's verified
        // handshake). An unconfirmed re-assert of such a tile is not one.
        let run_ended = m
            .get(&rec.claude_session_id)
            .is_some_and(|e| e.state == "open" && e.run.ended);
        let reopen_ended = rec.confirmed_at.is_some() && run_ended;
        // Or a pane taking over a headless worker's open row (a resume typed
        // while the worker runs): a second process, so an interval and launch
        // facts of its own, not the worker's.
        let from_headless = rec.lane == SessionLane::Pty
            && m.get(&rec.claude_session_id).is_some_and(|e| {
                e.state == "open" && e.lane == SessionLane::Structured && !e.run.started
            });
        let new_interval = reopening || from_headless;
        // The launcher's spawn facts: the launch site stamps the seam's
        // provisional row, and the account launcher's own typed row is the
        // one that runs. These describe THIS launch, not the session, so —
        // unlike the W-B fields above — a re-open and an eviction
        // (`PaneInherit::Never`) take the pane's too.
        let inherited_spawn = if (is_new_record || new_interval || run_ended)
            && rec.spawn.is_none()
            && !new_terminal_id.trim().is_empty()
        {
            pane_spawn_facts(m, &new_terminal_id, &rec.claude_session_id)
        } else {
            None
        };
        let launch_spawn = rec.spawn.clone().or_else(|| inherited_spawn.clone());
        // An incoming confirmation says the provider runs, except a handoff's:
        // that one is about the source device.
        let proven = rec.confirmed_at.is_some() && !rec.run.awaiting_proof;
        let entry =
            m.entry(rec.claude_session_id.clone())
                .or_insert_with(|| TerminalSessionRecord {
                    opened_at: now,
                    // The run counter is the store's, never the caller's —
                    // except an eviction's, which carries the counter of the
                    // record it replaces (`inherit_session_fields`).
                    run: match inherit {
                        PaneInherit::Never => rec.run.clone(),
                        PaneInherit::FromPane => RunAccounting {
                            awaiting_proof: rec.run.awaiting_proof,
                            ..RunAccounting::default()
                        },
                    },
                    ..rec.clone()
                });
        if is_new_record || new_interval {
            entry.run.note_opened(now);
            // An earlier interval's confirmation does not say that THIS launch
            // came up. The new interval's facts are this launch's too: the old
            // run's must not ride its start.
            entry.run.awaiting_proof = new_interval || rec.run.awaiting_proof;
            if new_interval {
                entry.spawn = None;
            }
        }
        if proven {
            entry.run.prove(now);
        }
        // The next run has not begun: keep this launch's facts for it.
        if run_ended {
            if let Some(facts) = launch_spawn {
                entry.run.pending_spawn = Some(PendingSpawn {
                    terminal_id: new_terminal_id.clone(),
                    facts,
                });
            }
        }
        // A launcher that states facts wins (it is THIS launch's); absent
        // ⇒ keep, or inherit onto a brand-new / re-opened record.
        if rec.spawn.is_some() {
            entry.spawn = rec.spawn.clone();
        } else if entry.spawn.is_none() {
            entry.spawn = inherited_spawn.clone();
        }
        // Preserve opened_at on an existing record; refresh everything
        // else and re-open.
        // config_dir is STICKY (like the `confirmed_at` monotonic guard
        // below): a later write that omits it — a provider that doesn't
        // report an account, a zone-move backstop, Gemini — must NOT clobber
        // a known-good account binding. Take the incoming value only when it
        // is Some (empty already normalized to None at the top of the fn).
        if rec.config_dir.is_some() {
            entry.config_dir = rec.config_dir;
        }
        entry.working_dir = rec.working_dir;
        entry.page_id = rec.page_id;
        entry.zone_index = rec.zone_index;
        entry.title = rec.title;
        // terminal_id is STICKY against an empty/placeholder incoming (like
        // the `config_dir` guard above): a write that omits the terminal —
        // an empty/whitespace-only id (a provider that didn't report it)
        // — must NOT clobber a real binding. Clobbering it
        // would orphan the row AND dodge the single-tenant-terminal invariant
        // below (which is gated on a non-empty terminal_id). Take the incoming
        // value only when it names a terminal.
        if !rec.terminal_id.trim().is_empty() {
            entry.terminal_id = rec.terminal_id;
        }
        entry.provider = rec.provider;
        // The lane of the latest write: one session id can move between lanes,
        // and the writer knows which one it runs in.
        entry.lane = rec.lane;
        // Unasserted origin (zone-move backstop / boot re-assert) must not
        // degrade an authoritative binding to reconciled — preserve on
        // None. The incoming value is normalized so a legacy caller still
        // passing "pinned"/"guessed" lands as authoritative/reconciled.
        if let Some(origin) = normalize_origin(rec.origin) {
            entry.origin = Some(origin);
        }
        // Confirmation is monotonic: a provisional re-record (the spawn-time
        // writer, a zone-move backstop) must NEVER clear a confirmation a
        // provider hook already set. An incoming `Some` (a hook-sourced write
        // carrying confirmation) DOES set it. So: take the incoming value when
        // present, else preserve the existing one.
        if rec.confirmed_at.is_some() {
            entry.confirmed_at = rec.confirmed_at;
        }
        // The fleet session handle is STICKY like `config_dir`: handle
        // acquisition is a separate best-effort write
        // ([`Self::set_handle`]) and virtually no `record_open` caller
        // knows the handle — a re-record without one (zone-move backstop,
        // boot re-assert, provider hook) must never clear it. Take the
        // incoming value only when present.
        if rec.handle.is_some() {
            entry.handle = rec.handle;
        }
        // The D1 identity fields are STICKY for the same reason
        // `config_dir` is: they come from sources that are absent far more
        // often than they are wrong (the live registry only exists while
        // the process does; the spawn writer knows the account but not the
        // name; the hook knows neither). Absent ⇒ keep. A caller that
        // genuinely wants to CHANGE one passes it — last write wins — but
        // no caller can blank one by omission.
        if rec.account_label.is_some() {
            entry.account_label = rec.account_label;
        }
        if rec.account_wrapper.is_some() {
            entry.account_wrapper = rec.account_wrapper;
        }
        if rec.session_name.is_some() {
            entry.session_name = rec.session_name;
        }
        if rec.name_source.is_some() {
            entry.name_source = rec.name_source;
        }
        if rec.tenant_id.is_some() {
            entry.tenant_id = rec.tenant_id;
        }
        if rec.task_run_id.is_some() {
            entry.task_run_id = rec.task_run_id;
        }
        if rec.bypass_permissions.is_some() {
            entry.bypass_permissions = rec.bypass_permissions;
        }
        // The restore markers are sticky too: a re-record (the frontend's
        // post-restore re-assert, a zone move, the provider hook) must not
        // erase the fact that this record was re-materialized by a boot
        // restore — that fact is the census's only evidence.
        if rec.restored_from_boot_at.is_some() {
            entry.restored_from_boot_at = rec.restored_from_boot_at;
        }
        if rec.restore_tier.is_some() {
            entry.restore_tier = rec.restore_tier;
        }
        // The gate identity (plan 2026-10-03 D1) is STICKY: the
        // session-open hook and the boot-restore re-record write this
        // record again carrying no gate, and blanking it would leave a
        // continuation unreportable after a runner crash.
        if rec.gate_id.is_some() {
            entry.gate_id = rec.gate_id;
            // The episode belongs to the binding: a (re)bind replaces it,
            // even with `None`, so a new gate never inherits the episode
            // an earlier gate on this record was claimed under.
            entry.gate_dispatched_at = rec.gate_dispatched_at;
        }
        if rec.gate_consuming_device_id.is_some() {
            entry.gate_consuming_device_id = rec.gate_consuming_device_id;
        }
        if rec.gate_bound_boot_ms.is_some() {
            entry.gate_bound_boot_ms = rec.gate_bound_boot_ms;
        }
        // W-B: set ONCE — the default a session was spawned under never
        // changes, so a re-record can fill an absent value but never replace
        // a recorded one.
        if entry.spawn_device_default.is_none() {
            entry.spawn_device_default = rec.spawn_device_default.or(inherited_spawn_default);
        }
        // The pane's chosen tenant, by the same unanimity (see above). Only a
        // brand-new record that carried none computes one.
        if entry.tenant_id.is_none() {
            entry.tenant_id = inherited_tenant;
        }
        // The donor mark (`pane_native_terminal`), never taken from the
        // incoming write: a record opened brand-new here through the ordinary
        // open carries this pane's facts; an eviction's record (`Never`)
        // carries its session's; an existing record keeps its mark only while
        // it stays on the terminal the mark names (a resume onto another pane
        // clears it).
        entry.pane_native_terminal = match inherit {
            PaneInherit::FromPane if inherits => Some(new_terminal_id.clone()),
            PaneInherit::Never => None,
            PaneInherit::FromPane if is_new_record => None,
            PaneInherit::FromPane => entry
                .pane_native_terminal
                .take()
                .filter(|t| *t == entry.terminal_id),
        };
        // A CLOSED record re-opening (a resume under the same id) starts a
        // new run: the previous run's wind-down outcome is not this run's,
        // and leaving it would let a later close read as "wound down".
        // An already-open record keeps it (`exit_stuck` / `not_attempted`
        // are recorded on open records).
        if entry.state == "closed" {
            entry.wind_down_outcome = None;
            entry.wind_down_at = None;
            entry.wind_down_arm = None;
        }
        entry.state = "open".to_string();
        entry.closed_at = None;
        entry.close_reason = None;
        // A (re-)opened session BOUND to a terminal is no longer waiting
        // for an account choice — the verified resume that re-asserts it
        // ends the wait. A re-record that leaves the row unbound (a blank
        // incoming terminal over a held, detached row) is not a bind, so
        // the hold stays — the same rule as [`Self::rebind_terminal`].
        if !entry.terminal_id.trim().is_empty() {
            entry.awaiting_account_since = None;
        }
        entry.last_seen_at = now;
        if reopen_ended {
            // The next interval on an open record, with the facts kept above.
            // Facts the write itself states win over a boot resume's.
            begin_next_interval(entry, now, process_boot_ms(), run_counter);
            if rec.spawn.is_some() {
                entry.spawn = rec.spawn.clone();
            }
        } else {
            begin_run_if_due(entry, run_counter);
        }
        // The start goes out now when the run carries its launch facts,
        // else it is HELD for the launcher's stamp (or the first touch).
        let mut runs = OpenRuns {
            began: claim_start(entry, false),
            ends: left_run.into_iter().collect(),
        };
        let merged = entry.clone();

        // Single-tenant-terminal invariant: a PTY terminal hosts at most
        // ONE live provider session. When a new record that PROVES a real
        // session owns the terminal binds it, any OTHER still-open record on
        // the SAME terminal that no provider hook ever confirmed is a
        // superseded phantom — evict it so restore never resurrects a
        // session that never ran.
        //
        // "Proves a real session" = either AUTHORITATIVE (the runner knows
        // the id exactly — a pinned/typed `--session-id`) OR CONFIRMED of
        // ANY origin. The confirmed arm is what closes the launch-agnostic
        // `observed`-orphan class: a process-anchored, uniquely-correlated
        // `observed` bind is confirmed the moment its transcript is found,
        // and that confirmation proves the terminal's real session — so its
        // unconfirmed siblings are phantoms, evicted here while the terminal
        // is still alive.
        //
        // The split this fixes: the always-on identity seam records a fresh
        // pinned id at SHELL spawn, but an account/CLI launcher then TYPES
        // `claude --session-id <its own id>` into that shell, so the seam's
        // row and the launcher's row bind the same terminal under two ids —
        // the seam row is the orphan (unconfirmed, no transcript).
        //
        // Two eviction arms, distinguished so the registry + logs stay
        // readable:
        //   * UNCONFIRMED sibling → `"superseded"` — the phantom seam row
        //     above. Retired by ANY authoritative-or-confirmed incoming.
        //   * CONFIRMED sibling → `"superseded-terminal-reuse"` — a PRIOR
        //     real run whose exit-close never fired (crash / missed poll) on
        //     a PTY that a long-lived shell then reused for the next `claude`
        //     run. A terminal hosts ONE live session at a time, so when a NEW
        //     CONFIRMED session binds it the prior confirmed run is a
        //     superseded previous tenant and must be closed — otherwise these
        //     accumulate as stale `open` confirmed rows and collapse onto one
        //     terminal at restore (the P4 mass-strand). Gated on
        //     `new_is_confirmed`: only a NEW CONFIRMED binding retires a prior
        //     confirmed sibling — an authoritative-but-UNCONFIRMED incoming
        //     (itself not yet proven) must NOT evict a confirmed row.
        let mut superseded: Vec<TerminalSessionRecord> = Vec::new();
        if (new_is_authoritative || new_is_confirmed) && !new_terminal_id.is_empty() {
            for other in m.values_mut() {
                // A row held for an account choice is never a sibling: the
                // hold detached its terminal, so it cannot share this one.
                if other.claude_session_id == new_id
                    || other.terminal_id != new_terminal_id
                    || other.state != "open"
                {
                    continue;
                }
                if other.confirmed_at.is_none() {
                    other.state = "closed".to_string();
                    other.closed_at = Some(now);
                    other.close_reason = Some(CLOSE_REASON_SUPERSEDED.to_string());
                    // Unconfirmed ⇒ never a counted run (`confirmed_at`
                    // is monotonic), so no run end is due here.
                    // A closed record's restore can never be retried — see
                    // `reap_restore_marker_on_close`.
                    reap_restore_marker_on_close(other);
                    superseded.push(other.clone());
                    info!(
                        terminal_id = %new_terminal_id,
                        superseded = %other.claude_session_id,
                        by = %new_id,
                        "session-restore: evicted unconfirmed phantom sibling — new authoritative session bound the terminal"
                    );
                } else if new_is_confirmed {
                    // Count a confirmed-but-uncounted prior run before it
                    // closes, so its end still reaches the run ledger.
                    begin_run_if_due(other, run_counter);
                    let end_due = end_run_if_due(other);
                    other.state = "closed".to_string();
                    other.closed_at = Some(now);
                    other.close_reason = Some(CLOSE_REASON_SUPERSEDED_TERMINAL_REUSE.to_string());
                    if end_due {
                        runs.ends.extend(owe_end_of_closed(other));
                    }
                    // A closed record's restore can never be retried — see
                    // `reap_restore_marker_on_close`.
                    reap_restore_marker_on_close(other);
                    superseded.push(other.clone());
                    info!(
                        terminal_id = %new_terminal_id,
                        superseded = %other.claude_session_id,
                        by = %new_id,
                        "session-restore: retired prior confirmed session on a reused terminal — new confirmed session bound it"
                    );
                }
            }
        }
        (merged, superseded, runs)
    }

    /// Mark an open session closed. No-op (no error) if the session is
    /// absent or already closed.
    ///
    /// Thin wrapper over [`Self::record_close_checked`] with no terminal
    /// expectation — byte-identical behaviour to the pre-`CloseOutcome` close.
    /// Kept for the internal closers that legitimately have no live terminal in
    /// hand (`poll-dead`, `never-started`, `no-terminal`): those
    /// records' terminals are gone by definition, which is the entire meaning of
    /// their close reasons.
    ///
    /// Credential hygiene (Task 5): when this close ends the LAST open session
    /// for its workdir, the workdir's coord-mcp proxy nonce is revoked and its
    /// app-data session-restore config is reaped
    /// ([`crate::coord_mcp::release_workdir_proxy_nonces`]) — a closed
    /// session's credential must not stay live. Skipped for account-migration
    /// closes (the session continues under a new record with the same workdir)
    /// and when a sibling open session still shares the workdir.
    pub fn record_close(&self, claude_session_id: &str, reason: &str) {
        let _ = self.record_close_checked(claude_session_id, None, reason);
    }

    /// Record that `old_terminal_id`'s session now lives on `new_terminal_id`
    /// and the old PTY is about to be closed. The next close naming
    /// `old_terminal_id` is answered with [`CloseOutcome::TerminalSuperseded`] instead
    /// of being resolved against the map (where it would land as a
    /// mis-bound `NotFound`). Call it AFTER the replacement's
    /// [`Self::record_open`] and BEFORE tearing the old PTY down — the
    /// account migration's step 4.
    pub fn mark_terminal_superseded(&self, old_terminal_id: &str, new_terminal_id: &str) {
        let old = old_terminal_id.trim();
        if old.is_empty() {
            return;
        }
        match self.superseded_terminals.lock() {
            Ok(mut set) => {
                set.insert(old.to_string());
                debug!(
                    old_terminal_id = %old,
                    new_terminal_id = %new_terminal_id,
                    "session_lifecycle_store: terminal superseded — its session moved to a new PTY"
                );
            }
            Err(e) => warn!(
                error = %e,
                "session_lifecycle_store: lock poisoned on mark_terminal_superseded"
            ),
        }
    }

    /// Withdraw a [`Self::mark_terminal_superseded`] that will never be
    /// consumed — the old PTY turned out to be gone already, so its exit-close
    /// either arrived before the mark or never will. Keeps the register equal
    /// to "closes still expected". Harmless to call for an id never marked.
    pub fn unmark_terminal_superseded(&self, old_terminal_id: &str) {
        if let Ok(mut set) = self.superseded_terminals.lock() {
            set.remove(old_terminal_id.trim());
        }
    }

    /// Hold every close of `claude_session_id` — of every pane, the old pane
    /// of a migration included — until [`Self::release_session_hold`]. Called
    /// BEFORE a respawn spawns, so the hold is in force for the whole window in
    /// which the row is re-keyed onto a pane that may die at once. See
    /// `held_sessions`.
    pub fn hold_session_closes(&self, claude_session_id: &str) {
        match self.held_sessions.lock() {
            Ok(mut held) => {
                held.insert(
                    claude_session_id.to_string(),
                    SessionHold {
                        arrivals: HashMap::new(),
                    },
                );
            }
            Err(e) => warn!(
                error = %e,
                "session_lifecycle_store: lock poisoned on hold_session_closes"
            ),
        }
    }

    /// Is a respawn proving a pane of `claude_session_id` right now — are its
    /// closes held ([`Self::hold_session_closes`])?
    pub fn is_session_held(&self, claude_session_id: &str) -> bool {
        self.held_sessions
            .lock()
            .is_ok_and(|held| held.contains_key(claude_session_id))
    }

    /// The close held for `terminal_id` of a held session, without taking it.
    pub fn peek_held_close(&self, claude_session_id: &str, terminal_id: &str) -> Option<HeldClose> {
        let held = self.held_sessions.lock().ok()?;
        held.get(claude_session_id)?
            .arrivals
            .get(terminal_id.trim())
            .cloned()
    }

    /// Take the close held for `terminal_id` of a held session (the hold stays).
    pub fn take_held_close(&self, claude_session_id: &str, terminal_id: &str) -> Option<HeldClose> {
        let mut held = self.held_sessions.lock().ok()?;
        held.get_mut(claude_session_id)?
            .arrivals
            .remove(terminal_id.trim())
    }

    /// A USER close held for one of `among` — the panes a respawn spawned
    /// (peek). A user close of a pane the respawn already retired is still the
    /// user's answer, so every pane it spawned is looked at, not only the
    /// current one. A close naming any OTHER terminal (a stale tab still
    /// carrying the session id) is not: it stays held, and is dropped with the
    /// hold.
    pub fn peek_held_user_close(
        &self,
        claude_session_id: &str,
        among: &[String],
    ) -> Option<HeldClose> {
        let held = self.held_sessions.lock().ok()?;
        let arrivals = &held.get(claude_session_id)?.arrivals;
        among
            .iter()
            .filter_map(|t| arrivals.get(t.trim()))
            .find(|c| c.is_user_close())
            .cloned()
    }

    /// Record that `terminal_id` was HANDED OFF — detached, its process left
    /// running for the next runner (see `handed_off_terminals`). Called by
    /// the handoff close BEFORE the detach, so no close the detach provokes
    /// can land first.
    pub fn mark_terminal_handed_off(&self, terminal_id: &str) {
        let t = terminal_id.trim();
        if t.is_empty() {
            return;
        }
        match self.handed_off_terminals.lock() {
            Ok(mut set) => {
                set.insert(t.to_string());
            }
            Err(e) => warn!(
                error = %e,
                terminal_id = %t,
                "session_lifecycle_store: lock poisoned on mark_terminal_handed_off — a close \
                 for this handed-off terminal would NOT be refused"
            ),
        }
    }

    /// Withdraw a [`Self::mark_terminal_handed_off`]: the handoff turned out
    /// to hand nothing off (the holder was gone), or the terminal id is live in
    /// this runner again — either way a close of it is a real close.
    pub fn unmark_terminal_handed_off(&self, terminal_id: &str) {
        if let Ok(mut set) = self.handed_off_terminals.lock() {
            set.remove(terminal_id.trim());
        }
    }

    fn is_terminal_handed_off(&self, terminal_id: &str) -> bool {
        self.handed_off_terminals
            .lock()
            .map(|set| set.contains(terminal_id.trim()))
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub(crate) fn set_release_hook(&self, hook: impl FnOnce(&Self) + Send + 'static) {
        *self.release_hook.lock().unwrap() = Some(ReleaseHook(Box::new(hook)));
    }

    #[cfg(test)]
    fn run_release_hook(&self) {
        let hook = self.release_hook.lock().unwrap().take();
        if let Some(ReleaseHook(h)) = hook {
            h(self);
        }
    }

    /// End a [`Self::hold_session_closes`] and, IN THE SAME LOCK, take the close
    /// held for `terminal_id` — so no close can land between the take and the
    /// release and be lost. Returns `(that close, every other close still held)`.
    pub fn release_session_hold_taking(
        &self,
        claude_session_id: &str,
        terminal_id: Option<&str>,
    ) -> (Option<HeldClose>, Vec<HeldClose>) {
        #[cfg(test)]
        self.run_release_hook();
        match self.held_sessions.lock() {
            Ok(mut held) => match held.remove(claude_session_id) {
                Some(mut h) => {
                    let mine = terminal_id.and_then(|t| h.arrivals.remove(t.trim()));
                    (mine, h.arrivals.into_values().collect())
                }
                None => (None, Vec::new()),
            },
            Err(e) => {
                warn!(
                    error = %e,
                    "session_lifecycle_store: lock poisoned on release_session_hold_taking"
                );
                (None, Vec::new())
            }
        }
    }

    /// End a [`Self::hold_session_closes`]. Returns every close still held, so
    /// the caller decides what each one means; none is applied here.
    pub fn release_session_hold(&self, claude_session_id: &str) -> Vec<HeldClose> {
        #[cfg(test)]
        self.run_release_hook();
        match self.held_sessions.lock() {
            Ok(mut held) => held
                .remove(claude_session_id)
                .map(|h| h.arrivals.into_values().collect())
                .unwrap_or_default(),
            Err(e) => {
                warn!(
                    error = %e,
                    "session_lifecycle_store: lock poisoned on release_session_hold"
                );
                Vec::new()
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn held_session_count(&self) -> usize {
        self.held_sessions.lock().map(|h| h.len()).unwrap_or(0)
    }

    /// Put `rec` back EXACTLY as given, open — the respawn rollback's restore of
    /// the pre-respawn record. Unlike [`Self::record_open`] no field is sticky:
    /// a destination `account_label` / `account_wrapper` / `session_name` the
    /// failed respawn stamped is replaced by the old record's value, including
    /// its `None`. `opened_at` is the old record's own. Not a bind of a NEW
    /// session, so no sibling-eviction scan runs.
    ///
    /// The run is the one exception: `rec` was read before the respawn, and the
    /// session may have begun another run since. The live row's run and launch
    /// facts stay, or the next run would take a number already reported. A run
    /// that has ended stays ended on the row put back open; the next proof of a
    /// process opens the next one ([`begin_next_interval`]).
    pub fn restore_record_exact(&self, rec: TerminalSessionRecord) {
        let now = Utc::now().timestamp_millis();
        let restored = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on restore_record_exact");
                    return;
                }
            };
            let (run, spawn) = match m.get(&rec.claude_session_id) {
                Some(live) => (live.run.clone(), live.spawn.clone()),
                None => (rec.run.clone(), rec.spawn.clone()),
            };
            let restored = TerminalSessionRecord {
                state: "open".to_string(),
                closed_at: None,
                close_reason: None,
                last_seen_at: now,
                run,
                spawn,
                ..rec
            };
            m.insert(restored.claude_session_id.clone(), restored.clone());
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(restored.clone()),
                }],
            );
            restored
        };
        self.snapshot_change(std::iter::once(restored.clone()));
        self.mirror_restore_record(&restored);
    }

    /// The terminals currently marked by [`Self::mark_terminal_superseded`] —
    /// PTYs whose session has moved to a new pane and whose close is still
    /// expected. Read by the duplicate-host detector
    /// ([`crate::session::duplicate_hosts`]) to exclude the account
    /// migration's own hand-off (held for the liveness proof, then a tail
    /// window). Empty on a poisoned lock (the detector
    /// then simply excludes less, never more).
    pub fn superseded_terminal_ids(&self) -> HashSet<String> {
        self.superseded_terminals
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn superseded_terminal_count(&self) -> usize {
        self.superseded_terminals
            .lock()
            .map(|s| s.len())
            .unwrap_or(0)
    }

    /// [`Self::record_close_checked`] behind the runner-shutdown latch. While
    /// `shutting_down` (`TerminalManager::close_all` has begun), a `pty-exit`
    /// close is refused with [`CloseOutcome::IgnoredDuringShutdown`] and the row
    /// is left untouched: the runner's own teardown killed that PTY, so the
    /// session did not end, and a row's state after a shutdown is decided by the
    /// backend rather than by webview timing. `explicit` and `poll-dead` closes
    /// are unaffected.
    ///
    /// A death close of a pane whose Claude CLI never launched records
    /// `launch-failed` instead ([`crate::terminal::launch_failure`], D3),
    /// decided only AFTER the refusal above: rewriting the reason first would
    /// let a shutdown's `pty-exit` through and close rows a shutdown must leave
    /// open. `terminal_created_at_ms` is the caller's terminal's spawn time,
    /// from an exact terminal-id match, or `None`.
    pub fn record_close_gated(
        &self,
        shutting_down: bool,
        claude_session_id: &str,
        terminal_id: Option<&str>,
        reason: &str,
        terminal_created_at_ms: Option<i64>,
    ) -> CloseOutcome {
        if shutting_down && reason == "pty-exit" {
            return CloseOutcome::IgnoredDuringShutdown {
                claude_session_id: claude_session_id.to_string(),
            };
        }
        let Some(target) = self.open_close_target(claude_session_id, terminal_id) else {
            return self.record_close_checked(claude_session_id, terminal_id, reason);
        };
        let launch = crate::terminal::launch_failure::registry();
        let now_ms = Utc::now().timestamp_millis();
        let verdict = launch.verdict(reason, &target, terminal_created_at_ms, now_ms);
        let outcome = self.record_close_checked(claude_session_id, terminal_id, verdict.reason);
        if launch.settle(&verdict, &outcome, now_ms) {
            info!(
                claude_session_id = %target.claude_session_id,
                terminal_id = %target.terminal_id,
                proposed = %reason,
                reason = %verdict.reason,
                detail = %verdict.evidence.as_deref().unwrap_or(""),
                "session-close: closing session whose CLI never launched"
            );
        }
        outcome
    }

    /// The OPEN row a close of (`claude_session_id`, `terminal_id`) would
    /// close — [`resolve_close_target`]'s own choice — or `None` when it would
    /// close nothing.
    fn open_close_target(
        &self,
        claude_session_id: &str,
        terminal_id: Option<&str>,
    ) -> Option<TerminalSessionRecord> {
        let expect = terminal_id.map(str::trim).filter(|t| !t.is_empty());
        let m = self.map.lock().ok()?;
        let (target, _) = resolve_close_target(&m, claude_session_id, expect);
        target.and_then(|t| m.get(&t).cloned())
    }

    /// The hold half of [`Self::record_close_checked`]: `Some(HeldInFlight)`
    /// when the close concerns a session under [`Self::hold_session_closes`].
    fn hold_close_if_moving(
        &self,
        claude_session_id: &str,
        expect: Option<&str>,
        reason: &str,
    ) -> Option<CloseOutcome> {
        if self
            .held_sessions
            .lock()
            .map(|h| h.is_empty())
            .unwrap_or(true)
        {
            return None;
        }
        // Resolve, OUTSIDE the held lock, which session and terminal this close
        // is about: the row that owns the caller's terminal, else the named one.
        let (session, terminal) = match expect {
            Some(t) => (
                self.find_open_by_terminal(t)
                    .map(|r| r.claude_session_id)
                    .unwrap_or_else(|| claude_session_id.to_string()),
                t.to_string(),
            ),
            None => (
                claude_session_id.to_string(),
                self.get(claude_session_id)
                    .filter(|r| r.state == "open")
                    .map(|r| r.terminal_id)
                    .unwrap_or_default(),
            ),
        };
        let mut held = match self.held_sessions.lock() {
            Ok(h) => h,
            Err(e) => {
                warn!(
                    error = %e,
                    "session_lifecycle_store: lock poisoned on the held-session register — treating the close as not held"
                );
                return None;
            }
        };
        let hold = held.get_mut(&session)?;
        let incoming = HeldClose {
            claude_session_id: claude_session_id.to_string(),
            terminal_id: terminal.clone(),
            reason: reason.to_string(),
        };
        match hold.arrivals.get(&terminal) {
            Some(prev) if prev.is_user_close() || !incoming.is_user_close() => {}
            _ => {
                hold.arrivals.insert(terminal.clone(), incoming);
            }
        }
        drop(held);
        info!(
            claude_session_id = %claude_session_id,
            session = %session,
            terminal_id = %terminal,
            reason = %reason,
            "session-close: HELD — a respawn is moving this session; the close is kept for the respawn to decide"
        );
        Some(CloseOutcome::HeldInFlight {
            requested: claude_session_id.to_string(),
            terminal_id: terminal,
        })
    }

    /// Close the record the caller's TERMINAL actually owns, not merely the one
    /// its (possibly stale) `claude_session_id` names.
    ///
    /// ## Why this exists
    ///
    /// The durable binding is established as a `(terminal_id,
    /// claude_session_id)` PAIR by [`Self::record_open`], and was historically
    /// dissolved by `claude_session_id` ALONE. A frontend tab can legitimately
    /// carry a `claudeSessionId` that no longer keys the record for *its own*
    /// terminal — a provisional spawn-seam id, a restored id whose PTY was
    /// respawned under a fresh `--session-id`, or a freshest-mtime `reconciled`
    /// bind that "may be foreign". Every one of those is a well-typed, genuinely
    /// minted id, so nothing rejects it: the close landed on a foreign record
    /// (or on nothing), the live terminal's record stayed `open` forever, and
    /// all three cases reported success identically.
    ///
    /// ## Semantics
    ///
    /// * `Some(t)` and `t` is in the superseded-terminal register
    ///   ([`Self::mark_terminal_superseded`]) — the session moved to another
    ///   PTY and this is the old pane leaving. Consume the entry and answer
    ///   [`CloseOutcome::TerminalSuperseded`] before anything below runs:
    ///   nothing mutated, no observer, no nonce release.
    /// * `expect_terminal_id == None` — today's behaviour exactly: close the
    ///   record at `claude_session_id` if it is open.
    /// * `Some(t)` and the record at `claude_session_id` is open ON `t` —
    ///   close it. [`CloseOutcome::Closed`]. This is the healthy path.
    /// * `Some(t)` and that record belongs to a DIFFERENT terminal (or does not
    ///   exist) — **do not close it.** Resolve the open rows owning `t` and
    ///   close that record instead, reporting [`CloseOutcome::Redirected`] so
    ///   the mis-binding becomes observable rather than silent.
    /// * `Some(t)` with MORE THAN ONE open row on `t` — the per-terminal
    ///   single-open-row invariant is violated (it is enforced at open and at
    ///   boot, never in between). Rank with [`open_authority_key`], breaking
    ///   ties on `claude_session_id` so the choice is DETERMINISTIC, close the
    ///   winner, and report [`CloseOutcome::RedirectedAmbiguous`] naming every
    ///   candidate. A nondeterministic close would be a worse failure than the
    ///   silent no-op it replaces, because it is not reproducible — which is
    ///   why this must not be a first-match `.find()` over the map.
    /// * Nothing resolves — [`CloseOutcome::NotFound`], `warn!` with both ids,
    ///   and **no row is mutated and no observer fires**.
    ///
    /// [`CloseOutcome::AlreadyClosed`] separates a benign repeat close (the
    /// record for this very terminal is already `closed` — an explicit close
    /// followed by the pty-exit close, or a `never-started` retirement of a
    /// provider-less shell) from a genuine resolution failure, so the caller can
    /// report the latter without crying wolf on the former.
    pub fn record_close_checked(
        &self,
        claude_session_id: &str,
        expect_terminal_id: Option<&str>,
        reason: &str,
    ) -> CloseOutcome {
        let now = Utc::now().timestamp_millis();
        // An empty / whitespace terminal id is "no expectation": empty ids
        // are uncorrelatable and already excluded from every terminal-keyed
        // resolver in this file.
        let expect = expect_terminal_id.map(str::trim).filter(|t| !t.is_empty());

        // A close naming a terminal whose session already MOVED to a new PTY
        // (account migration: spawn the replacement, then close the source) is
        // the old pane leaving, not a session ending. Answered BEFORE the map
        // is locked — the register never reads the map, and keeping the two
        // locks un-nested means there is no lock order to get wrong — and
        // before the map resolver, which would otherwise see a session id
        // keyed to a different terminal and report a mis-bound `NotFound`.
        // Consumed on first match so a genuinely stale close of the same id
        // later still surfaces.
        if let Some(t) = expect {
            let superseded = match self.superseded_terminals.lock() {
                Ok(mut set) => set.remove(t),
                Err(e) => {
                    warn!(
                        error = %e,
                        "session_lifecycle_store: lock poisoned on the superseded-terminal register — treating the close as not superseded"
                    );
                    false
                }
            };
            if superseded {
                debug!(
                    claude_session_id = %claude_session_id,
                    terminal_id = %t,
                    reason = %reason,
                    "session-close: terminal was superseded by a migration respawn — the session lives on, no-op"
                );
                return CloseOutcome::TerminalSuperseded {
                    requested: claude_session_id.to_string(),
                    terminal_id: t.to_string(),
                };
            }
        }

        // A close for a HANDED-OFF terminal — named by the caller, or (no
        // expectation) the terminal the named record is open on. Its process
        // is alive in its holder and the next runner adopts this very record:
        // closing it would retire the session, queue a coord `Closed`, and on
        // the workdir's last record revoke the coord-mcp nonce the live
        // `claude` still uses.
        let handed_off_terminal = match expect {
            Some(t) => self.is_terminal_handed_off(t).then(|| t.to_string()),
            None => self
                .map
                .lock()
                .ok()
                .and_then(|m| m.get(claude_session_id).cloned())
                .filter(|r| r.state == "open" && self.is_terminal_handed_off(&r.terminal_id))
                .map(|r| r.terminal_id),
        };
        if let Some(t) = handed_off_terminal {
            info!(
                claude_session_id = %claude_session_id,
                terminal_id = %t,
                reason = %reason,
                "session-close: terminal was HANDED OFF to its PTY holder — its process lives on \
                 for the next runner; close refused (no record close, no coord Closed, no nonce \
                 revocation)"
            );
            return CloseOutcome::TerminalHandedOff {
                requested: claude_session_id.to_string(),
                terminal_id: t,
            };
        }

        // A close of a session a respawn is still moving is held, not
        // applied: until the proof decides, the row may be bound to a pane
        // whose child just exited, and closing it would end a session the retry
        // or the rollback is about to rebind (coord `Closed`, the workdir nonce
        // revoked under the old pane). The session is the one the caller names,
        // or the one that owns the caller's terminal. A terminal-less close (`poll-dead`) is held
        // against the terminal the row is bound to. An `explicit` close (the
        // user) wins the slot over an exit-close, so the respawn can see it.
        if let Some(held) = self.hold_close_if_moving(claude_session_id, expect, reason) {
            return held;
        }

        let (outcome, closed_id, closed, closed_workdir, workdir_still_in_use, run_end) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on record_close");
                    return CloseOutcome::NotFound {
                        requested: claude_session_id.to_string(),
                        terminal_id: expect.map(str::to_string),
                    };
                }
            };

            let (target, outcome) = resolve_close_target(&m, claude_session_id, expect);
            let closing = target.as_deref().unwrap_or(claude_session_id);
            self.note_run_end_arrival(closing, expect, reason, now);

            let Some(target) = target else {
                // Nothing to mutate. Report before dropping the lock.
                match &outcome {
                    CloseOutcome::NotFound { .. } => warn!(
                        claude_session_id = %claude_session_id,
                        terminal_id = %expect.unwrap_or("<none>"),
                        reason = %reason,
                        "session-close: close resolved to no open record — neither the requested session id nor the caller's terminal owns one"
                    ),
                    CloseOutcome::AlreadyClosed { .. } => debug!(
                        claude_session_id = %claude_session_id,
                        reason = %reason,
                        "session-close: record already closed — no-op"
                    ),
                    _ => {}
                }
                return outcome;
            };

            match &outcome {
                CloseOutcome::Redirected { closed, .. } => warn!(
                    requested = %claude_session_id,
                    closed = %closed,
                    terminal_id = %expect.unwrap_or("<none>"),
                    reason = %reason,
                    "session-close: MIS-BOUND close redirected — the tab's claudeSessionId keys a different terminal's record; closing the record this terminal actually owns"
                ),
                CloseOutcome::RedirectedAmbiguous {
                    closed, candidates, ..
                } => warn!(
                    requested = %claude_session_id,
                    closed = %closed,
                    candidates = %candidates.join(","),
                    terminal_id = %expect.unwrap_or("<none>"),
                    reason = %reason,
                    "session-close: MIS-BOUND close redirected onto a terminal carrying MULTIPLE open rows — the per-terminal single-open-row invariant is violated; closed the highest-authority row"
                ),
                _ => {}
            }

            let closed = match m.get_mut(target.as_str()) {
                Some(rec) if rec.state == "open" => {
                    // Count an open+confirmed record that predates run
                    // accounting before it closes (no-op for a counted run).
                    begin_run_if_due(rec, &self.run_counter);
                    let end_due = end_run_if_due(rec);
                    rec.state = "closed".to_string();
                    rec.closed_at = Some(now);
                    rec.close_reason = Some(reason.to_string());
                    // A closed record's restore can never be retried — see
                    // `reap_restore_marker_on_close`.
                    reap_restore_marker_on_close(rec);
                    let end = end_due.then(|| owe_end_of_closed(rec)).flatten();
                    (rec.clone(), end)
                }
                // Unreachable: `resolve_close_target` only names OPEN rows.
                _ => return outcome,
            };
            let (closed, run_end) = closed;
            let workdir = closed.working_dir.clone();
            // Answered under the lock rather than off a full-map clone — the
            // clone existed only to serve this one query.
            let still_in_use = workdir.as_deref().is_some_and(|wd| {
                m.values()
                    .any(|r| r.state == "open" && r.working_dir.as_deref() == Some(wd))
            });
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(closed.clone()),
                }],
            );
            (outcome, target, closed, workdir, still_in_use, run_end)
        };
        // Run ledger: the store's own close time and RAW close reason.
        self.queue_ends(run_end.into_iter().collect());
        self.snapshot_change(std::iter::once(closed));
        // Fabric Phase 3 (review W2): notify AFTER the durable local write,
        // outside the map lock, and only on a REAL open→closed transition
        // (the early return above skips repeat/absent closes). Best-effort:
        // the production observer enqueues a coord `Closed` outbox row.
        //
        // Fired with the id ACTUALLY closed, never the id requested: under a
        // redirect, notifying for the requested id would evict coord's row for
        // the live session while the dead one leaked.
        if let Some(obs) = self.close_observer.get() {
            (obs.0)(closed_id.as_str());
        }

        // Credential hygiene: drop the coord-mcp device nonce bound to this
        // workdir once no OPEN record still uses it. An account migration
        // never reaches here — its row is never closed, only re-keyed — so
        // the nonce the resumed pane still uses is never released under it.
        if let Some(wd) = closed_workdir {
            if !workdir_still_in_use {
                crate::coord_mcp::release_workdir_proxy_nonces(
                    &wd,
                    crate::coord_mcp::RELEASE_CAUSE_SESSION_CLOSE,
                );
            }
        }
        outcome
    }

    /// The session that ended in `terminal_id` was closed on purpose: a restart
    /// does not bring it back. For a person's order to end a tab, whose own close
    /// can come second: the window reports a `pty-exit` as soon as the process is
    /// gone, and that one brings a session back. Leaves an open record alone, and
    /// one that belongs to another terminal by now.
    pub fn closed_on_purpose(&self, claude_session_id: &str, terminal_id: &str) {
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on closed_on_purpose");
                return;
            }
        };
        let changed = match m.get_mut(claude_session_id) {
            Some(rec)
                if rec.state == "closed"
                    && rec.terminal_id == terminal_id
                    && rec.close_reason.as_deref() != Some(CLOSE_REASON_EXPLICIT) =>
            {
                rec.close_reason = Some(CLOSE_REASON_EXPLICIT.to_string());
                rec.clone()
            }
            _ => return,
        };
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed.clone()),
            }],
        );
        self.snapshot_change(std::iter::once(changed));
    }

    /// Note that `claude_session_id` was NOT resumed because its account is
    /// unknown, and is waiting for the operator to choose one: stamps
    /// [`TerminalSessionRecord::awaiting_account_since`] (the row's current
    /// `last_seen_at`) on the first mark, which starts the hold
    /// ([`awaiting_account_hold`]). A re-mark while the hold is running keeps
    /// the original stamp, so a restart cannot reset the hold's clock. A re-mark
    /// after the hold EXPIRED is re-stamped from the current `last_seen_at`; the
    /// hold never refreshes that, so a new hold starts only if the row was seen
    /// since.
    ///
    /// A running hold DETACHES the row's terminal (`terminal_id` cleared): the
    /// row has no pane by design, and its old terminal id may already host
    /// another session — see [`awaiting_account_hold`]. `page_id` and
    /// `zone_index` stay, for placement. Only a bind ends the hold and re-binds
    /// the row ([`Self::record_open`] on a verified resume).
    ///
    /// No write when nothing changes. Absent, closed or finished record (none
    /// of which the hold can hold) → no-op.
    ///
    /// Never holds a LIVE session: when the row is still bound to a terminal
    /// that `terminal_is_live` reports as a live PTY of this process, the mark
    /// is DECLINED (no stamp, no detach) — that pane is the session, and
    /// detaching it would cut a running session off its own terminal. The
    /// liveness is passed in so the store stays free of the `TerminalManager`;
    /// the Tauri command supplies the manager's live set.
    pub fn mark_awaiting_account(
        &self,
        claude_session_id: &str,
        now_ms: i64,
        terminal_is_live: &dyn Fn(&str) -> bool,
    ) {
        let changed = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on mark_awaiting_account");
                    return;
                }
            };
            let Some(rec) = m
                .get_mut(claude_session_id)
                .filter(|r| r.state == "open" && r.finished_at.is_none())
            else {
                debug!(
                    claude_session_id,
                    "session_lifecycle_store: no open, unfinished record — awaiting-account mark dropped"
                );
                return;
            };
            if !rec.terminal_id.trim().is_empty() && terminal_is_live(&rec.terminal_id) {
                warn!(
                    claude_session_id,
                    terminal_id = %rec.terminal_id,
                    "session_lifecycle_store: awaiting-account mark DECLINED — the row's \
                     terminal is a live PTY (a live session is never held or detached)"
                );
                return;
            }
            let before = (rec.awaiting_account_since, rec.terminal_id.clone());
            // A stamp past the prune age is an ENDED hold, not a running one:
            // it is treated as absent, so the mark re-stamps.
            if !awaiting_account_hold(rec, now_ms) {
                rec.awaiting_account_since = Some(rec.last_seen_at);
            }
            if awaiting_account_hold(rec, now_ms) && !rec.terminal_id.is_empty() {
                info!(
                    claude_session_id,
                    terminal_id = %rec.terminal_id,
                    "session_lifecycle_store: held for an account choice — detached from its old terminal"
                );
                rec.terminal_id.clear();
            }
            if (rec.awaiting_account_since, rec.terminal_id.clone()) == before {
                return; // already stamped and unbound — nothing to flush
            }
            let changed = rec.clone();
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(changed.clone()),
                }],
            );
            changed
        };
        self.snapshot_change(std::iter::once(changed));
    }

    /// The liveness poll's hold for a row waiting for an account choice:
    /// `true` when [`awaiting_account_hold`] holds the row at `now_ms`, so the
    /// poll must neither close it `no-terminal` nor count toward closing it.
    /// `false` → classify the row as usual.
    ///
    /// The hold is read from the durable stamp alone and NEVER refreshes
    /// `last_seen_at`: a refresh fed the restore anchor, so an intermediate
    /// boot that held a row for one poll tick moved the next crash boot's
    /// anchor to that tick and stranded every un-held open row of the cohort.
    /// The row stays on the roster and in the restore set by the hold itself
    /// ([`restore_admissible`]).
    ///
    /// Bounded: once the stamp is more than the open-row prune age
    /// ([`OPEN_STALE_MS`], 7 days) old, the wait ends — the stamp is cleared
    /// and the row is classified as usual (closed `no-terminal` like any
    /// orphan).
    pub fn poll_hold_awaiting_account(&self, claude_session_id: &str, now_ms: i64) -> bool {
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on poll_hold_awaiting_account");
                return false;
            }
        };
        let Some(rec) = m.get_mut(claude_session_id) else {
            return false;
        };
        if awaiting_account_hold(rec, now_ms) {
            return true;
        }
        if rec.state != "open" || rec.awaiting_account_since.is_none() {
            return false;
        }
        info!(
            claude_session_id,
            "session_lifecycle_store: account choice unanswered past the open-row \
             prune age — no longer held"
        );
        rec.awaiting_account_since = None;
        let changed = rec.clone();
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
        false
    }

    /// Hold, at BOOT, every restore candidate the frontend's boot restore will
    /// leave `needs-account` because its account cannot be named from evidence.
    ///
    /// Restore is lazy per page: the frontend marks a row only when ITS page
    /// restores, and the poll closes an unmatched open row `no-terminal` after
    /// ~3 minutes, so a page opened later would have found its needs-account
    /// rows already gone.
    ///
    /// The predicate is [`boot_restore_needs_account`] — the frontend's
    /// `classifyRestoreAction` gates (valid id, authoritative or observed
    /// origin, confirmed, transcript not probed absent, a full-tier Claude
    /// provider) followed by `resolveRestoreAccount`'s evidence half
    /// ([`crate::session::session_ledger::resolve_config_dir`] over `probe`'s
    /// transcript holders). A row the frontend would restore terminal-only or
    /// skip is never held. The frontend's account rule also refuses a
    /// resolvable dir that is shell-unsafe or may be an unreadable default
    /// home — this set is narrower by exactly those rows, which the frontend
    /// marks when their page opens. Returns the ids held.
    pub fn hold_unresolved_account_candidates(
        &self,
        prior_marker_at: Option<i64>,
        boot_was_clean: bool,
        probe: &dyn TranscriptProbe,
    ) -> Vec<String> {
        let now_ms = Utc::now().timestamp_millis();
        let held: Vec<String> = self
            .restorable_records(prior_marker_at, boot_was_clean)
            .into_iter()
            .filter(|r| r.state == "open" && r.task_run_id.is_none())
            .filter(|r| boot_restore_needs_account(r, probe))
            .map(|r| r.claude_session_id)
            .collect();
        // At boot no PTY of THIS process exists yet, and terminal ids are
        // per-process, so no held row's recorded terminal can be live here.
        for id in &held {
            self.mark_awaiting_account(id, now_ms, &|_| false);
        }
        held
    }

    /// Bump `last_seen_at` on a present session. No-op (no write) if absent.
    pub fn touch(&self, claude_session_id: &str) {
        let now = Utc::now().timestamp_millis();
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on touch");
                return;
            }
        };
        let (touched, start) = match m.get_mut(claude_session_id) {
            Some(rec) => {
                rec.last_seen_at = now;
                // The bound on a HELD start: the session is alive and no
                // launcher stamped it, so it goes out without facts rather
                // than staying invisible while it runs.
                let start = claim_start(rec, true);
                (rec.clone(), start)
            }
            None => return,
        };
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(touched.clone()),
            }],
        );
        if start {
            self.emit_run(&touched, RunEvent::Start);
        } else if let Some(emitter) = self.run_emitter.get() {
            // A long healthy run re-reports `last_seen_at` at a bounded
            // cadence, or coord's 6 h backstop would infer it lost.
            emitter.liveness(&touched);
        }
    }

    /// Update the persisted `title` of the OPEN record hosted by
    /// `terminal_id` (plan
    /// `2026-07-03-runner-session-tracking-drift-and-guardrails` Phase 3
    /// item 4). Title renames previously mutated only the in-memory
    /// `TerminalSession` title, so the durable registry stayed frozen at the
    /// spawn-time title and a restart restored the pane under a stale name.
    /// Its one writer is the provider-name refresh (`reconcile::refresh_titles`).
    /// The OSC 0/2 relay (`terminal_set_title`) is NOT
    /// one since plan
    /// `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`
    /// D3: that title is the CLI's current activity, and mirroring it here
    /// erased the conversation's name.
    /// Keyed by terminal id because the rename call sites hold only that —
    /// the same row [`Self::find_open_by_terminal`] resolves (the session
    /// running there). No-op (no write) if no open record references the
    /// terminal, or the title is already current.
    pub fn update_title_by_terminal(&self, terminal_id: &str, title: &str) {
        let changed = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on update_title_by_terminal");
                    return;
                }
            };
            let Some(id) = self.ranked_open_id(&m, terminal_id, |_| true) else {
                return; // no open record hosts this terminal — nothing to flush
            };
            let Some(rec) = m.get_mut(&id) else {
                return;
            };
            if rec.title.as_deref() == Some(title) {
                return; // already current — nothing to flush
            }
            rec.title = Some(title.to_string());
            let changed = rec.clone();
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(changed.clone()),
                }],
            );
            changed
        };
        self.snapshot_change(std::iter::once(changed));
    }

    /// Re-point an OPEN record at the terminal that now hosts it, without
    /// touching any liveness or provenance field.
    ///
    /// A cold restore recreates the PTY under a fresh ephemeral terminal id, so
    /// the record's `terminal_id` goes stale the moment the old process is
    /// gone. Only the VERIFIED-resume path used to re-assert it (via
    /// `record_open`), which left every `terminal-only` / `quarantine` record
    /// permanently pointing at a dead id — so the next restore pass could not
    /// recognise its own work and cold-created ANOTHER terminal for the same
    /// record, every pass, forever. (Observed 2026-07-22: 48 stale records on
    /// one page had leaked ~330 orphan PTYs across ~7 restore passes.)
    ///
    /// `record_open` is the wrong tool for that rebind: it refreshes
    /// `last_seen_at`, which is exactly what made ghost rows immortal. This
    /// updates the binding ONLY — `last_seen_at`, `state`, `origin`,
    /// `confirmed_at` and `restore_pending_at` are all left untouched, so a
    /// stale row still ages out of the restorable set on schedule.
    ///
    /// No-op (no write, no flush) when the session is absent, not `open`, or
    /// already bound to `terminal_id`.
    ///
    /// Debug-asserts that `terminal_id` is not itself a KEY of the record map —
    /// the free tell that the two id arguments were passed the wrong way round
    /// (the map is keyed by `claude_session_id`, so a swapped call puts a
    /// session id in the terminal slot and would silently rebind a record onto
    /// a "terminal" that is really another session).
    pub fn rebind_terminal(&self, claude_session_id: &str, terminal_id: &str, zone_index: i32) {
        let changed = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on rebind_terminal");
                    return;
                }
            };
            // Checked WHILE the guard is already held — taking the lock a
            // second time to answer this would deadlock on a non-reentrant
            // Mutex. `debug_assert!` compiles out of release entirely, so this
            // costs a release build nothing.
            debug_assert!(
                !m.contains_key(terminal_id),
                "rebind_terminal: terminal_id {terminal_id:?} is a claude_session_id key in the \
                 lifecycle store — the two id arguments look swapped (expected \
                 rebind_terminal(claude_session_id, terminal_id, ..), got \
                 claude_session_id={claude_session_id:?})"
            );
            let Some(rec) = m.get_mut(claude_session_id) else {
                return; // unknown session — nothing to rebind
            };
            if rec.state != "open" {
                return; // closed/exited records are not restore targets
            }
            if rec.terminal_id == terminal_id && rec.zone_index == zone_index {
                return; // already current — no write, no flush
            }
            rec.terminal_id = terminal_id.to_string();
            rec.zone_index = zone_index;
            // A record re-bound onto another terminal carries its session's
            // facts there, not that pane's: it donates nowhere it is not
            // marked for.
            if rec.pane_native_terminal.as_deref() != Some(terminal_id) {
                rec.pane_native_terminal = None;
            }
            // A row bound to a terminal is no longer held: a held row is
            // unbound by rule ([`awaiting_account_hold`]), so a bind ends the
            // hold rather than leaving a held row contesting a terminal.
            if !rec.terminal_id.trim().is_empty() {
                rec.awaiting_account_since = None;
            }
            let changed = rec.clone();
            self.note_bound(&changed.claude_session_id, &changed.terminal_id);
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(changed.clone()),
                }],
            );
            changed
        };
        self.snapshot_change(std::iter::once(changed));
    }

    /// Make an OPEN record's `zone_index` follow the grid zone its LIVE
    /// terminal is rendered in — and change nothing else.
    ///
    /// Both backend writers that record a `POST /terminals` session (the
    /// spawn-time identity seam in `terminal/session.rs` and the typed-line
    /// sniff in `terminal/typed_resume_sniff.rs`) have no view of the grid,
    /// so they write `zone_index: 0`. The frontend's zone backstop
    /// (`useRecordedZoneBackstop`) is the only party that sees where the tab
    /// actually landed, and it never wrote these records, so it must not
    /// re-assert them with `record_open` (that refreshes `last_seen_at`, which
    /// is what made ghost rows immortal). Measured 2026-11-08 on a temp runner
    /// (coord finding `898efce4`): three sessions created over
    /// `POST /terminals`, rendered in zones 0, 1 and 2, all recorded zone 0.
    ///
    /// The write happens only when ALL of these hold:
    /// - the record exists and is `open` (a closed row is not a restore
    ///   target and must not be edited back into relevance);
    /// - its `terminal_id` EQUALS `terminal_id` — the caller's observation is
    ///   of that live terminal, so a record still pointing at a dead
    ///   pre-restart terminal (an auto-resume row before its verified
    ///   re-record) is never moved by a zone it does not occupy;
    /// - the zone differs (same zone → no write, no flush).
    ///
    /// Unlike [`Self::rebind_terminal`] it NEVER re-points the terminal, and
    /// unlike that command's wrapper it never stamps a restore tier.
    /// `last_seen_at`, `confirmed_at`, `origin`, `state`,
    /// `restore_pending_at` and every other field are left untouched.
    ///
    /// Returns `updated` (a write happened) and `previous_zone`: the zone the
    /// matching open record carried at call time, or `None` when no open
    /// record on that terminal was found (absent, closed, or bound to another
    /// terminal).
    pub fn sync_zone(
        &self,
        claude_session_id: &str,
        terminal_id: &str,
        zone_index: i32,
    ) -> SyncZoneOutcome {
        const NOOP: SyncZoneOutcome = SyncZoneOutcome {
            updated: false,
            previous_zone: None,
        };
        let (changed, previous_zone) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on sync_zone");
                    return NOOP;
                }
            };
            // Same swapped-argument tell as `rebind_terminal`, checked while
            // the (non-reentrant) guard is already held.
            debug_assert!(
                !m.contains_key(terminal_id),
                "sync_zone: terminal_id {terminal_id:?} is a claude_session_id key in the \
                 lifecycle store — the two id arguments look swapped (expected \
                 sync_zone(claude_session_id, terminal_id, ..), got \
                 claude_session_id={claude_session_id:?})"
            );
            let Some(rec) = m.get_mut(claude_session_id) else {
                return NOOP; // unknown session
            };
            if rec.state != "open" || rec.terminal_id != terminal_id {
                return NOOP; // not a live record of THIS terminal
            }
            let previous_zone = rec.zone_index;
            if previous_zone == zone_index {
                return SyncZoneOutcome {
                    updated: false,
                    previous_zone: Some(previous_zone),
                }; // already current — no write, no flush
            }
            rec.zone_index = zone_index;
            let changed = rec.clone();
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(changed.clone()),
                }],
            );
            (changed, previous_zone)
        };
        self.snapshot_change(std::iter::once(changed));
        SyncZoneOutcome {
            updated: true,
            previous_zone: Some(previous_zone),
        }
    }

    /// Mirror a terminal-page move into the durable registry, resolved by
    /// `terminal_id`. The `POST /terminals/{id}/move` surface mutates the
    /// in-memory `TerminalSession.page_id`; without this flush the durable
    /// record stays frozen at the spawn-time page, so a restart would restore
    /// the pane on its original page rather than where the operator moved it.
    /// Sibling of [`Self::update_title_by_terminal`], but applied to EVERY
    /// open record on the terminal: the page is where the pane sits, not a
    /// property of whichever session runs in it, and a terminal can carry
    /// several open rows. No-op (no write) if no open record references the
    /// terminal, or every page is already current.
    pub fn update_page_by_terminal(&self, terminal_id: &str, page_id: &str) {
        let changed = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on update_page_by_terminal");
                    return;
                }
            };
            let changed: Vec<TerminalSessionRecord> = m
                .values_mut()
                .filter(|r| open_on_terminal(r, terminal_id) && r.page_id != page_id)
                .map(|rec| {
                    rec.page_id = page_id.to_string();
                    rec.clone()
                })
                .collect();
            if changed.is_empty() {
                return; // nothing hosts this terminal, or already current
            }
            let deltas: Vec<LifecycleDelta> = changed
                .iter()
                .map(|r| LifecycleDelta::Upsert {
                    rec: Box::new(r.clone()),
                })
                .collect();
            self.persist(m, &deltas);
            changed
        };
        self.snapshot_change(changed);
    }

    /// Mark a present session as restore-pending (a boot-restore is about to
    /// type / has typed `claude --resume` and the handshake is not yet
    /// verified). While the marker is set the liveness poll skips the record
    /// entirely except for a confident-alive observation — see [`classify`].
    /// No-op (no write) if the session is absent.
    ///
    /// ## Also stamps the BOOT-RESTORE marker (restore census, plan D6/P5)
    ///
    /// This is the moment the backend learns "a boot-restore is
    /// re-materializing this record", so it is where `restored_from_boot_at` is
    /// set — durable and backend-owned exactly like `restore_pending_at`, so a
    /// frontend crash mid-restore cannot lose the evidence.
    ///
    /// The tier stamped here is [`RESTORE_TIER_FAILED`], and that is the HONEST
    /// statement at this instant: a resume has been attempted for this record
    /// and has NOT landed. It is upgraded to [`RESTORE_TIER_RESUMED`] by
    /// [`Self::clear_restore_pending`] the moment the handshake verifies (or
    /// the poll observes the session confidently alive). Stamping optimistically
    /// instead would let a restore that silently died report `resumed`, which is
    /// the one direction the census must never be wrong in.
    ///
    /// ## `boot = false`: an operator-initiated resume
    ///
    /// A zone-profile resume (`resumeProfileSession`) needs the poll guard but
    /// is NOT a boot restore, so it sets `restore_pending_at` ONLY — stamping
    /// the boot markers would count it in the restore census
    /// (`restore_census::observe_restored`) and the ledger's came-back set. It
    /// also skips a non-open row: an operator resume of a closed row has
    /// nothing for the poll to guard, and a pending marker on it would never
    /// be cleared. Clearing via [`Self::clear_restore_pending`] is unchanged —
    /// it promotes the tier only on a row carrying `restored_from_boot_at`.
    pub fn mark_restore_pending(&self, claude_session_id: &str, boot: bool) {
        let now = Utc::now().timestamp_millis();
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on mark_restore_pending");
                return;
            }
        };
        let (changed, boundary) = match m.get_mut(claude_session_id) {
            Some(rec) if boot => {
                rec.restore_pending_at = Some(now);
                rec.restored_from_boot_at = Some(now);
                rec.restore_tier = Some(RESTORE_TIER_FAILED.to_string());
                // The resume half of a boot restore: the previous runner's run
                // ended. The resumed run starts only once the resume is
                // VERIFIED (its confirming hook, or `clear_restore_pending`).
                let boundary = boot_restore_boundary(rec, process_boot_ms(), &self.run_counter);
                (rec.clone(), boundary)
            }
            // An operator resume is not a boot restore: the run the row holds
            // continues, so no boundary is drawn.
            Some(rec) if rec.state == "open" => {
                rec.restore_pending_at = Some(now);
                (rec.clone(), None)
            }
            _ => return,
        };
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed.clone()),
            }],
        );
        self.queue_ends(boundary.into_iter().collect());
    }

    /// Drop a CLOSED record's gate identity (`gate_id`,
    /// `gate_consuming_device_id`, `gate_bound_boot_ms`) before an operator
    /// resume reopens it, but ONLY when the gate's outcome is already owned
    /// elsewhere.
    ///
    /// The fields are sticky in [`Self::record_open`], so a gate-less reopen
    /// would otherwise keep them. A later non-restorable close of the reopened
    /// row would then report `runner_restart` a second time for a gate that is
    /// already settled.
    ///
    /// The gate is released only in two cases:
    /// - it was bound by THIS process (`gate_bound_boot_ms >= current_boot_ms`),
    ///   because this process's exit hook or reaper owns the outcome;
    /// - [`runner_restart_unreported_report`] says `Some` for the closed row.
    ///   That means either the close observer reported it, or the earlier
    ///   process that bound it owned it. The observer's post is
    ///   fire-and-forget, so releasing also gives up the accidental retry
    ///   that a duplicate report would have been. That covers a dropped
    ///   observer POST, and an earlier process that crashed between its own
    ///   close and its exit-hook report. That trade-off is accepted.
    ///
    /// Every other gate is kept, and a missing boot stamp keeps it too. The
    /// usual case is a prior-generation `poll-dead` close, which nothing has
    /// reported yet. Keeping it lets D2 report it when the reopened row next
    /// closes non-restorably. Because only an already-owned gate is ever
    /// dropped, a spawn that fails after this call loses nothing.
    ///
    /// Returns `true` only when it removed something. An open, absent or
    /// gate-less record, or one whose gate is still unreported, is left
    /// untouched and nothing is written.
    pub fn release_gate_identity(&self, claude_session_id: &str, current_boot_ms: i64) -> bool {
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on release_gate_identity");
                return false;
            }
        };
        let changed = match m.get_mut(claude_session_id) {
            Some(rec) if rec.state == "closed" && gate_outcome_is_owned(rec, current_boot_ms) => {
                rec.gate_id = None;
                rec.gate_consuming_device_id = None;
                rec.gate_bound_boot_ms = None;
                rec.gate_dispatched_at = None;
                rec.clone()
            }
            _ => return false,
        };
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
        true
    }

    /// Mark a session FINISHED, or unmark it — the WORK axis, orthogonal to
    /// `state`.
    ///
    /// `reason` is recorded only when finishing. Passing `finished = false`
    /// clears the marker, the reason, and the sync flag together, so an unmark
    /// leaves no residue that a later reconcile could act on.
    ///
    /// This is deliberately an EXPLICIT setter rather than a field on
    /// [`SessionIdentityUpdate`]: that overlay carries what the live provider
    /// registry reports about a session, and the registry has no opinion about
    /// whether an operator considers the work done. Routing it through the
    /// sticky merge would also make the marker unclearable by construction,
    /// since `None` there means "not reported".
    ///
    /// **Metadata only — never touches the process.** A finished session keeps
    /// running until it exits on its own.
    ///
    /// For a known session it returns a [`FinishOutcome`] naming what changed
    /// — the marker, or nothing — and whether coord was told ([`FinishSync`]),
    /// so a caller can report what actually landed rather than what it asked
    /// for, and a re-run can read the current sync verdict instead of an
    /// error.
    ///
    /// **A re-finish that carries a reason RESTAMPS** (plan
    /// `2026-10-23-coord-records-a-session-finished-but-not-when-so-a-revival-cannot-be-told-from-a-re-finish`,
    /// Phase 3): `finished_at` moves to now (always a stamp DIFFERENT from the
    /// old one — see `restamp_at`), `finish_synced` is cleared and the finish
    /// is re-sent to coord carrying the new time as its write instant. So a
    /// session revived after its first finish and finished again carries the
    /// SECOND finish time locally, and coord is told it.
    ///
    /// Whether coord's own clock follows depends on the COORD build. A coord
    /// carrying that plan's Phase 2 (in flight at this writing) moves its
    /// transition clock (`state_started_at`, served as `since`) on every
    /// finish, finished → finished included. An older coord moves it only when
    /// the status actually CHANGES: a revival coord saw (the row moved off
    /// `finished`) re-dates it on either build, but a re-finish of a row coord
    /// still reads `finished` does not, so there `sessionStatusSince` can LAG
    /// this `finished_at`. The re-sent row
    /// carries the new stamp, so only coord's ACK of THAT write pairs with the
    /// new mark ([`Self::mark_finish_synced`]); a late ACK of the old row is a
    /// stale one and is ignored. Reported as [`FinishChange::Marker`], since
    /// the mark — not only its reason — was rewritten.
    ///
    /// The REASON is the discriminator because it is the one the finish
    /// protocol already draws: every declaring caller sends one
    /// (`/finish-session`'s Step 1, `/unattended`, `/rewind-session`), while the
    /// read-back after a finish is a reason-less re-POST whose whole job is to
    /// read `finishSynced`. Restamping that read-back would clear the very flag
    /// it reads, on every read, so it could never observe coord's ACK. A
    /// reason equal to the stored one still restamps: it is a new declaration
    /// that happens to give the same why.
    ///
    /// [`SetFinishedError::UnknownSession`] means the id is unknown, and
    /// nothing else; a poisoned registry lock is
    /// [`SetFinishedError::Unavailable`], so an unreadable registry can never
    /// read as "no such session".
    ///
    /// A re-finish with NO reason (or a blank one) is a no-op. On a mark coord
    /// has NOT ACKed (`finish_synced: false`) it is the retry door: nothing
    /// local is written (`changed: None`), but the owed coord write is
    /// re-offered to the finish observer and its verdict returned — so a mark
    /// that stayed local-only (no coord row yet, an outbox write failure) can
    /// be pushed again by a reason-less re-run. A duplicate enqueue is harmless
    /// (idempotent path-addressed PATCH).
    ///
    /// Each re-run while the mark stays unsynced appends one more `Finished`
    /// row, including while an earlier one is still pending: this door does
    /// not deduplicate, so the count is bounded by operator re-runs, and each
    /// row is the same idempotent PATCH. (A pending-row probe does exist —
    /// `AiCoordRegistrar::finished_row_pending`, which the boot heal sweep
    /// uses to skip a mark whose finish is still queued. It goes through the
    /// outbox's `pending()` scan, which rebuilds the drain cursor's frontier
    /// under the outbox write lock exactly as each drain tick does; this door
    /// does not call it, since a duplicate here costs only one more
    /// idempotent PATCH, and coord answering the earlier one unconfirmed is
    /// precisely when a re-offer is wanted.)
    ///
    /// Calls are serialized end to end (`finish_forward`), so the retry's
    /// snapshot cannot be overtaken by a concurrent unmark: the order coord's
    /// outbox sees is the order the marker changed in.
    pub fn set_finished(
        &self,
        claude_session_id: &str,
        finished: bool,
        reason: Option<String>,
    ) -> Result<FinishOutcome, SetFinishedError> {
        self.set_finished_inner(claude_session_id, finished, reason, false)
    }

    /// Mark `claude_session_id` finished with `reason` ONLY if it is not
    /// finished already — decided under the same locks as the write, so a
    /// session that finished itself concurrently keeps its own mark and reason
    /// (a reason-carrying [`Self::set_finished`] would restamp it). An already
    /// finished record is returned unchanged (`FinishChange::None`, nothing
    /// forwarded).
    pub fn set_finished_if_unfinished(
        &self,
        claude_session_id: &str,
        reason: String,
    ) -> Result<FinishOutcome, SetFinishedError> {
        self.set_finished_inner(claude_session_id, true, Some(reason), true)
    }

    fn set_finished_inner(
        &self,
        claude_session_id: &str,
        finished: bool,
        reason: Option<String>,
        only_if_unfinished: bool,
    ) -> Result<FinishOutcome, SetFinishedError> {
        // Held to the end of this call: see `finish_forward`. It guards no
        // data, so a poisoned guard is simply taken over.
        let _forward = self
            .finish_forward
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Utc::now().timestamp_millis();
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on set_finished");
                return Err(SetFinishedError::Unavailable);
            }
        };
        let rec = m
            .get_mut(claude_session_id)
            .ok_or(SetFinishedError::UnknownSession)?;
        if only_if_unfinished && rec.finished_at.is_some() {
            return Ok(FinishOutcome {
                record: rec.clone(),
                changed: FinishChange::None,
                coord: FinishSync::LocalOnly(LocalOnlyReason::NotRequeued),
            });
        }

        // A blank reason is no reason.
        let reason = non_empty(reason);
        // A reason-less re-finish is a READ (the finish protocol's read-back,
        // or the retry door) and must not move the timestamp: restamping it
        // would clear `finish_synced` on every read-back, so the read-back
        // could never see coord's ACK. A re-finish WITH a reason is a new
        // declaration and falls through to the restamp below. A repeated
        // unmark is a no-op whatever it carries.
        if finished == rec.finished_at.is_some() && (!finished || reason.is_none()) {
            let current = rec.clone();
            // Release the map lock BEFORE the observer runs (it may read the
            // store, and it enqueues to the outbox). `finish_forward` stays
            // held, so no concurrent unmark can change the marker between
            // this snapshot and its enqueue.
            drop(m);
            let coord = if current.finished_at.is_some() && !current.finish_synced {
                self.forward_finish_change(&current)
            } else {
                FinishSync::LocalOnly(LocalOnlyReason::NotRequeued)
            };
            return Ok(FinishOutcome {
                record: current,
                changed: FinishChange::None,
                coord,
            });
        }

        if finished {
            // The stamp a preceding unmark cleared, if any: a re-mark after an
            // unmark must differ from it just as a restamp must.
            let unmarked = self
                .unmarked_stamps
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(claude_session_id);
            rec.finished_at = Some(match (rec.finished_at, unmarked) {
                (None, None) => now,
                // A RESTAMP (a re-finish that carried a reason).
                (Some(prev), hwm) => restamp_at(hwm.map_or(prev, |h| h.max(prev)), now),
                // A re-mark after an unmark: past every stamp an unmark of
                // this session has cleared in this window.
                (None, Some(hwm)) => restamp_at(hwm, now),
            });
            // A fresh or restamped mark is unsynced by definition — the outbox
            // owes coord a write, and the boot reconcile must not revert it
            // meanwhile.
            rec.finish_synced = false;
            if let Some(r) = reason {
                rec.finish_reason = Some(r);
            }
            // A session marked finished is not coming back — nothing to wait
            // for ([`awaiting_account_hold`] also refuses a finished row).
            rec.awaiting_account_since = None;
        } else {
            self.clear_mark(rec);
        }

        let changed = rec.clone();
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed.clone()),
            }],
        );
        // Record the mark in the snapshot history too: past-sessions merges
        // that history in once the registry row ages out (~24 h), and without
        // this line a finished session would read as unfinished there.
        self.snapshot_change(std::iter::once(changed.clone()));
        // Notify AFTER the durable local write and outside the map lock (the
        // guard was consumed by `persist`). Every write that reaches here owes
        // coord a write — a fresh mark, a restamp, or an unmark (reaching here
        // means it really changed). A duplicate enqueue is harmless: both coord
        // writes are idempotent path-addressed PATCHes.
        let coord = self.forward_finish_change(&changed);
        Ok(FinishOutcome {
            record: changed,
            changed: FinishChange::Marker,
            coord,
        })
    }

    /// Clear `rec`'s finished mark with everything that belongs to it, and
    /// remember the cleared stamp. Called under the `map` lock.
    fn clear_mark(&self, rec: &mut TerminalSessionRecord) {
        if let Some(prev) = rec.finished_at {
            // Keep the HIGHEST cleared stamp, so two unmark/re-mark cycles
            // in one millisecond (t, t+1, ...) never come back to t.
            let mut stamps = self
                .unmarked_stamps
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let hwm = stamps.entry(rec.claude_session_id.clone()).or_insert(prev);
            *hwm = (*hwm).max(prev);
        }
        rec.finished_at = None;
        rec.finish_reason = None;
        rec.finish_synced = false;
        rec.finish_coord_session_id = None;
        rec.finish_coord_readdressed = false;
    }

    /// Take over a finish that coord holds and this store does not: the
    /// session reported it by a door that never reached this store. `at` is
    /// coord's time for it, `coord_session_id` the row that said so. The mark
    /// is written as SYNCED, because coord is where it comes from, and the
    /// finish observer is not called: coord is owed nothing (plan
    /// `2026-12-23-finished-sessions-close-themselves`, D1).
    ///
    /// Answers the record as written, or `None` when nothing was: the session
    /// is unknown here, or it already holds a mark that is as new.
    pub fn adopt_finish(
        &self,
        claude_session_id: &str,
        at: i64,
        coord_session_id: Option<uuid::Uuid>,
    ) -> Option<TerminalSessionRecord> {
        let _forward = self
            .finish_forward
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on adopt_finish");
                return None;
            }
        };
        let rec = m.get_mut(claude_session_id)?;
        if rec.finished_at.is_some_and(|held| held >= at) {
            return None;
        }
        // Clears the reason and the row of the mark it replaces, if any.
        self.clear_mark(rec);
        rec.finished_at = Some(at);
        rec.finish_synced = true;
        rec.finish_coord_session_id = coord_session_id;
        rec.awaiting_account_since = None;
        let changed = rec.clone();
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed.clone()),
            }],
        );
        self.snapshot_change(std::iter::once(changed.clone()));
        Some(changed)
    }

    /// Clear the finished mark of `finished_at`, then run `tell` with the
    /// record as it stands, both under `finish_forward`, so that no other
    /// finish of this session can reach the outbox between the two. The finish
    /// observer is NOT called: it reports every unmark as `working`, and here
    /// the caller decides what coord is told, if anything (plan
    /// `2026-12-23-finished-sessions-close-themselves`, D4). `None` when that
    /// mark is no longer the one held; `tell` did not run then.
    ///
    /// `tell` must not call [`Self::set_finished`] or any other
    /// `finish_forward` taker (the lock is not re-entrant).
    pub fn take_finish_back<R>(
        &self,
        claude_session_id: &str,
        finished_at: i64,
        tell: impl FnOnce(&TerminalSessionRecord) -> R,
    ) -> Option<R> {
        let _forward = self
            .finish_forward
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on take_finish_back");
                return None;
            }
        };
        let rec = m
            .get_mut(claude_session_id)
            .filter(|rec| rec.finished_at == Some(finished_at))?;
        self.clear_mark(rec);
        let changed = rec.clone();
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed.clone()),
            }],
        );
        self.snapshot_change(std::iter::once(changed.clone()));
        Some(tell(&changed))
    }

    /// Hand `rec`'s finished-marker state to the finish observer and return
    /// its verdict. MUST be called with the map lock released.
    fn forward_finish_change(&self, rec: &TerminalSessionRecord) -> FinishSync {
        match self.finish_observer.get() {
            Some(obs) => (obs.0)(rec),
            None => FinishSync::LocalOnly(LocalOnlyReason::NoForwarder),
        }
    }

    /// Record that coord has ACKed this session's finished marker.
    ///
    /// Kept separate from [`Self::set_finished`] because the two have different
    /// authorities: the local mark is authoritative for RESUME immediately,
    /// while this flag is what later permits the boot reconcile to defer to
    /// coord. Only a still-finished record is stamped — an ACK arriving after
    /// the operator unmarked the session must not resurrect the marker.
    ///
    /// `acked_finished_at` is the `finished_at` the ACKed write carried. When
    /// `Some`, only the SAME mark is stamped: after mark → unmark → re-mark, or
    /// a restamp, a late ACK for the first mark must not report the second as
    /// synced before its own write has drained. `None` stamps whatever mark is
    /// current (a row written without the field).
    pub fn mark_finish_synced(&self, claude_session_id: &str, acked_finished_at: Option<i64>) {
        self.mark_finish_synced_on(claude_session_id, acked_finished_at, None);
    }

    /// [`Self::mark_finish_synced`], also recording the coord row whose
    /// observed finish stamped the mark
    /// ([`TerminalSessionRecord::finish_coord_session_id`]). `None` leaves any
    /// stored row untouched.
    pub fn mark_finish_synced_on(
        &self,
        claude_session_id: &str,
        acked_finished_at: Option<i64>,
        coord_session_id: Option<uuid::Uuid>,
    ) {
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on mark_finish_synced");
                return;
            }
        };
        let changed = match m.get_mut(claude_session_id) {
            Some(rec)
                if rec.finished_at.is_some()
                    && !rec.finish_synced
                    && acked_finished_at.is_none_or(|at| rec.finished_at == Some(at)) =>
            {
                rec.finish_synced = true;
                if coord_session_id.is_some() {
                    if rec.finish_coord_session_id != coord_session_id {
                        // A different confirming row is not the re-addressed one.
                        rec.finish_coord_readdressed = false;
                    }
                    rec.finish_coord_session_id = coord_session_id;
                }
                rec.clone()
            }
            _ => return,
        };
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
    }

    /// Record the coord row a finish for this mark was SENT to, WITHOUT
    /// stamping `finish_synced` — the drain's unconfirmed-drop arm (coord
    /// answered the PATCH but its row never read `finished`), so the boot heal
    /// sweep can re-offer the finish to its own row after a restart (plan
    /// `2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-move-session-status`,
    /// review F3). Only a still-finished, UNSYNCED mark whose `finished_at` is
    /// `finished_at` (when `Some`) is touched: a synced mark's row is the one
    /// that CONFIRMED it, and a sent row never replaces a confirmed one. Same lock discipline as
    /// [`Self::mark_finish_synced`], the drain's other write here: the map lock
    /// only, never `finish_forward` (the drain must not wait on a finish
    /// observer), and no flag moves, so it cannot reorder against an unmark.
    pub fn note_finish_sent_row(
        &self,
        claude_session_id: &str,
        finished_at: Option<i64>,
        coord_session_id: uuid::Uuid,
    ) {
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on note_finish_sent_row");
                return;
            }
        };
        let changed = match m.get_mut(claude_session_id) {
            Some(rec)
                if rec.finished_at.is_some()
                    && !rec.finish_synced
                    && finished_at.is_none_or(|at| rec.finished_at == Some(at))
                    && rec.finish_coord_session_id != Some(coord_session_id) =>
            {
                rec.finish_coord_session_id = Some(coord_session_id);
                // A different sent row is not the re-addressed one.
                rec.finish_coord_readdressed = false;
                rec.clone()
            }
            _ => return,
        };
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
    }

    /// Record that the finish heal RE-ADDRESSED this mark to `coord_session_id`
    /// (plan
    /// `2026-11-07-a-runner-finish-is-addressed-to-a-stale-coord-row-after-a-pane-respawn`,
    /// Phase 4) — BEFORE the re-send, so no finish sent in between can go to
    /// the stale row. Touches only a still-finished mark whose `finished_at`
    /// is `finished_at`; a SYNCED one has its stamp withdrawn in the same
    /// step (the heal's [`Self::clear_finish_synced`] half, done atomically
    /// with the flag so no re-finish can see the mark unsynced but not yet
    /// re-addressed). `expect_synced` is the sync state the caller decided on:
    /// a mark whose state moved since (another heal withdrew the stamp first)
    /// is refused, so two heals over one snapshot queue one re-send.
    /// `expect_row` is the [`TerminalSessionRecord::finish_coord_session_id`]
    /// the caller read: a mark whose target moved since — another re-address,
    /// or the pane-row re-offer (`AiCoordRegistrar::reoffer_finish_to`, plan
    /// `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-a-live-pane-has-replaced`
    /// D5) queueing it to a pane row after the heal read the mark — is
    /// refused too, so the heal never overwrites a target it did not decide
    /// on and leaves a `Finished` pending to two rows. Taken under
    /// `finish_forward`. Returns whether it recorded.
    pub fn note_finish_readdressed(
        &self,
        claude_session_id: &str,
        finished_at: i64,
        coord_session_id: uuid::Uuid,
        expect_synced: bool,
        expect_row: Option<uuid::Uuid>,
    ) -> bool {
        let _forward = self
            .finish_forward
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on note_finish_readdressed");
                return false;
            }
        };
        let changed = match m.get_mut(claude_session_id) {
            Some(rec)
                if rec.finished_at == Some(finished_at)
                    && rec.finish_synced == expect_synced
                    && rec.finish_coord_session_id == expect_row =>
            {
                rec.finish_synced = false;
                rec.finish_coord_session_id = Some(coord_session_id);
                rec.finish_coord_readdressed = true;
                rec.clone()
            }
            _ => return false,
        };
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
        true
    }

    /// Withdraw a `finish_synced` stamp that coord's own row contradicts — the
    /// heal's first half (plan
    /// `2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-move-session-status`,
    /// Phase 5, `session::finish_heal`). Clears ONLY the mark whose
    /// `finished_at` is `finished_at` and which is still finished and synced;
    /// a mark unmarked or restamped since is left alone. Returns whether it
    /// cleared.
    ///
    /// Taken under `finish_forward`, so it orders against `set_finished`: an
    /// unmark either lands before (the mark is gone, nothing clears) or after
    /// (the later re-send, which re-reads under the same lock, finds no
    /// finished mark and enqueues nothing).
    pub fn clear_finish_synced(&self, claude_session_id: &str, finished_at: i64) -> bool {
        let _forward = self
            .finish_forward
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on clear_finish_synced");
                return false;
            }
        };
        let changed = match m.get_mut(claude_session_id) {
            Some(rec) if rec.finished_at == Some(finished_at) && rec.finish_synced => {
                rec.finish_synced = false;
                rec.clone()
            }
            _ => return false,
        };
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
        true
    }

    /// Point a finished mark's finish at coord row `row` — the registrar's
    /// re-offer after a move onto a pane row (plan
    /// `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-a-live-pane-has-replaced`
    /// D5) — as ONE critical section under `finish_forward`:
    ///
    /// 1. re-read the mark: it must still be finished at `finished_at`, its
    ///    [`TerminalSessionRecord::finish_coord_session_id`] must name a row
    ///    other than `row`, and the finish heal must not have re-addressed it
    ///    ([`RedirectFinish::MarkChanged`] / [`RedirectFinish::AlreadyOnRow`] /
    ///    [`RedirectFinish::HealReaddressed`] otherwise);
    /// 2. withdraw its `finish_synced` stamp, if any;
    /// 3. run `send` with the re-read record (it enqueues, or finds a pending
    ///    row) — it answers its verdict and whether a finish for the mark now
    ///    stands addressed to `row`;
    /// 4. when it does, record `row` as the row the mark was sent to.
    ///
    /// Because the read, the clear, the send and the record share one hold of
    /// `finish_forward`, an unmark either lands before (step 1 finds no mark,
    /// nothing is queued) or after (its `working` follows the `Finished`), and
    /// a second concurrent redirect to the same row finds step 1 answering
    /// `AlreadyOnRow`. `send` must not call [`Self::set_finished`] or any other
    /// `finish_forward` taker (the lock is not re-entrant).
    pub fn redirect_finish<R>(
        &self,
        claude_session_id: &str,
        finished_at: i64,
        row: uuid::Uuid,
        send: impl FnOnce(&TerminalSessionRecord) -> (R, bool),
    ) -> RedirectFinish<R> {
        let _forward = self
            .finish_forward
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on redirect_finish");
                return RedirectFinish::MarkChanged;
            }
        };
        let rec = match m.get_mut(claude_session_id) {
            Some(rec) if rec.finished_at == Some(finished_at) => rec,
            _ => return RedirectFinish::MarkChanged,
        };
        match rec.finish_coord_session_id {
            Some(r) if r == row => return RedirectFinish::AlreadyOnRow,
            Some(_) => {}
            // Its finish is in flight again (unmarked and re-marked since the
            // caller read it): the caller's decision no longer applies.
            None => return RedirectFinish::MarkChanged,
        }
        // Re-checked here, under `finish_forward`, because the heal records
        // its re-address under the same lock (`note_finish_readdressed`): a
        // heal that landed after the caller's decision wins.
        if rec.finish_coord_readdressed {
            return RedirectFinish::HealReaddressed;
        }
        let snapshot = if rec.finish_synced {
            rec.finish_synced = false;
            let changed = rec.clone();
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(changed.clone()),
                }],
            );
            changed
        } else {
            let snapshot = rec.clone();
            drop(m);
            snapshot
        };
        let (verdict, addressed) = send(&snapshot);
        if addressed {
            // Map lock only — `finish_forward` stays held, so no unmark can
            // land between the send and this record.
            self.note_finish_sent_row(claude_session_id, Some(finished_at), row);
        }
        RedirectFinish::Ran(verdict)
    }

    /// Record what an automatic close did to this session — one of the
    /// `WIND_DOWN_*` outcome words above — and which arm did it (one of the
    /// `WIND_DOWN_ARM_*` words). No-op when the record is absent.
    ///
    /// Written whether or not the record is still `open`: the `closed` outcome
    /// is recorded on a record the close itself has usually just flipped, and
    /// the two statements are orthogonal (see
    /// [`TerminalSessionRecord::wind_down_outcome`]).
    pub fn set_wind_down_outcome(
        &self,
        claude_session_id: &str,
        outcome: &str,
        arm: &str,
        at_ms: i64,
    ) {
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on set_wind_down_outcome");
                return;
            }
        };
        let changed = match m.get_mut(claude_session_id) {
            Some(rec) => {
                rec.wind_down_outcome = Some(outcome.to_string());
                rec.wind_down_at = Some(at_ms);
                rec.wind_down_arm = Some(arm.to_string());
                rec.clone()
            }
            None => return,
        };
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
    }

    /// Clear a session's restore-pending marker (resume handshake verified —
    /// the session is live again). No-op (no write) if the session is absent
    /// or the marker is already clear.
    ///
    /// ## Also UPGRADES the restore tier (restore census, plan D6/P5)
    ///
    /// Both callers mean the same thing — the verified-handshake path in
    /// `runVerifiedResume`, and the liveness poll's self-heal when it observes
    /// the session confidently alive — so this is the one place where "the
    /// resume actually landed" is known. A record that
    /// [`Self::mark_restore_pending`] stamped [`RESTORE_TIER_FAILED`] (attempt
    /// recorded, landing unproven) is therefore promoted to
    /// [`RESTORE_TIER_RESUMED`] here.
    ///
    /// Only a record already carrying `restored_from_boot_at` is touched: a
    /// session that was never boot-restored must not acquire a restore tier
    /// just because some other path cleared a marker on it.
    pub fn clear_restore_pending(&self, claude_session_id: &str) {
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on clear_restore_pending");
                return;
            }
        };
        let changed = match m.get_mut(claude_session_id) {
            Some(rec) if rec.restore_pending_at.is_some() => {
                rec.restore_pending_at = None;
                if rec.restored_from_boot_at.is_some()
                    && rec.restore_tier.as_deref() == Some(RESTORE_TIER_FAILED)
                {
                    rec.restore_tier = Some(RESTORE_TIER_RESUMED.to_string());
                }
                // Run ledger: the resume handshake is VERIFIED — the resumed
                // conversation is the record's next run (origin
                // `boot_resume`). No-op when its confirming hook already
                // started it.
                let now = Utc::now().timestamp_millis();
                if rec.run.prove(now) {
                    begin_run_if_due(rec, &self.run_counter);
                } else {
                    begin_next_interval(rec, now, process_boot_ms(), &self.run_counter);
                }
                let start = claim_start(rec, false);
                (rec.clone(), start)
            }
            _ => return, // absent or already clear — nothing to flush
        };
        let (changed, start) = changed;
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed.clone()),
            }],
        );
        if start {
            self.emit_run(&changed, RunEvent::Start);
        }
    }

    /// Flip a present session from PROVISIONAL to CONFIRMED (a provider's
    /// SessionStart hook fired for this session id — session-restore-redesign
    /// Phase 2). Stamps `confirmed_at` with now iff it is not already set
    /// (confirmation is monotonic — the first hook wins). A record confirmed
    /// before and open again is waiting for exactly this to become a run
    /// (`RunAccounting::awaiting_proof`), and one whose run a boot restore ended
    /// begins its next run. No-op (no write) if the session is absent, or
    /// confirmed with neither to do.
    ///
    /// Phase 4 reads `confirmed_at` (OR a real transcript on disk) to decide
    /// auto-resume vs treat-as-plain-shell; this method just records the signal.
    pub fn confirm_session(&self, claude_session_id: &str) {
        let now = Utc::now().timestamp_millis();
        let (confirmed, run_began) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on confirm_session");
                    return;
                }
            };
            let (confirmed, run_began) = match m.get_mut(claude_session_id) {
                Some(rec)
                    if rec.confirmed_at.is_none()
                        || rec.run.awaiting_proof
                        || (rec.state == "open" && rec.run.ended) =>
                {
                    rec.confirmed_at.get_or_insert(now);
                    // Confirmation is what makes an open record a run.
                    if rec.run.prove(now) || !rec.run.ended {
                        begin_run_if_due(rec, &self.run_counter);
                    } else {
                        begin_next_interval(rec, now, process_boot_ms(), &self.run_counter);
                    }
                    let began = claim_start(rec, false);
                    (rec.clone(), began)
                }
                _ => return, // absent or already confirmed — nothing to flush
            };
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(confirmed.clone()),
                }],
            );
            (confirmed, run_began)
        };
        if run_began {
            self.emit_run(&confirmed, RunEvent::Start);
        }
        self.snapshot_change(std::iter::once(confirmed.clone()));
        // Phase 4 cloud mirror — a confirmation flip changes the record's
        // honest restore tier (terminal_only → full for a Full-tier
        // provider), which is a material wire-field change.
        self.mirror_restore_record(&confirmed);
    }

    /// Start the NEXT run of a confirmed record open on `terminal_id` whose
    /// run already ended, or whose resume still waits for proof, because the
    /// pane's own valid provider row says the session is running there. The
    /// SessionStart hook normally starts it ([`Self::record_open_confirmed`]);
    /// that POST is best-effort, and without it a live session would have no run. A terminal-only tile is
    /// alive too, so `touch` must never do this. Returns whether a run began.
    pub fn resume_ended_run(&self, claude_session_id: &str, terminal_id: &str) -> bool {
        let now = Utc::now().timestamp_millis();
        let (changed, start) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on resume_ended_run");
                    return false;
                }
            };
            let Some(rec) = m
                .get_mut(claude_session_id)
                .filter(|r| r.confirmed_at.is_some() && r.terminal_id == terminal_id)
            else {
                return false;
            };
            // Before the test for an ended run: one that waits has none.
            let began = if rec.run.prove(now) {
                begin_run_if_due(rec, &self.run_counter)
            } else {
                begin_next_interval(rec, now, process_boot_ms(), &self.run_counter)
            };
            if !began {
                return false;
            }
            let start = claim_start(rec, false);
            let changed = rec.clone();
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(changed.clone()),
                }],
            );
            (changed, start)
        };
        if start {
            self.emit_run(&changed, RunEvent::Start);
        }
        true
    }

    /// Record that the provider ADOPTED `claude_session_id` from
    /// `predecessor` — its SessionStart hook reported the id with `source:
    /// "clear"` while `predecessor` was the session open on that terminal
    /// (see [`TerminalSessionRecord::adopted_from`]). Writes only on change;
    /// no-op when the session is absent, `predecessor` is empty, or names the
    /// session itself. Never creates a record.
    pub fn mark_adopted_from(&self, claude_session_id: &str, predecessor: &str) {
        if predecessor.trim().is_empty() || predecessor == claude_session_id {
            return;
        }
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on mark_adopted_from");
                return;
            }
        };
        let changed = match m.get_mut(claude_session_id) {
            Some(rec) if rec.adopted_from.as_deref() != Some(predecessor) => {
                rec.adopted_from = Some(predecessor.to_string());
                rec.clone()
            }
            _ => return,
        };
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
    }

    /// Persist the coord-minted stable fleet session handle (`fsh_…`) onto the
    /// record for `claude_session_id` (session-identity fabric Phase 1).
    ///
    /// SERVER WINS: coord's `coord.session_handles` registry rebinds on the
    /// durable `claude_session_id` (UNIQUE anchor), so when the local value
    /// diverges from what the server returned, the local file drifted —
    /// overwrite it and warn. Writes ONLY on change; a matching handle is a
    /// no-op, and an ABSENT record (e.g. an AI subprocess session that has no
    /// terminal-grid row) is a debug-logged no-op — this method never creates
    /// records (a handle-only row would be a phantom restore candidate).
    pub fn set_handle(&self, claude_session_id: &str, handle: &str) {
        {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on set_handle");
                    return;
                }
            };
            let Some(rec) = m.get_mut(claude_session_id) else {
                debug!(
                    claude_session_id,
                    handle,
                    "session_lifecycle_store: no record for session — handle not persisted locally (registry is server-authoritative)"
                );
                return;
            };
            match rec.handle.as_deref() {
                Some(existing) if existing == handle => return, // unchanged — no write
                Some(existing) => warn!(
                    claude_session_id,
                    local = existing,
                    server = handle,
                    "session_lifecycle_store: local session handle diverged from coord registry — server wins"
                ),
                None => info!(
                    claude_session_id,
                    handle, "session_lifecycle_store: bound fleet session handle"
                ),
            }
            rec.handle = Some(handle.to_string());
            let changed = rec.clone();
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(changed),
                }],
            );
        }
    }

    /// Persist the relaunch flags derived for `claude_session_id` from its
    /// launch argv (plan
    /// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// Phase 6). See [`TerminalSessionRecord::resume_flags`].
    ///
    /// The arms:
    /// - only onto an OPEN record bound to `terminal_id`, the terminal whose
    ///   hook reported it ([`ResumeFlagsWrite::NoOpenRecordOnTerminal`]);
    /// - FIRST WRITE WINS ([`ResumeFlagsWrite::AlreadySet`]): anything able to
    ///   POST a later report must not swap in other flags (review r1, M2);
    /// - the first report must be a `source: "startup"`: a resume, `/clear`,
    ///   compact or unknown source did not launch the process, and its argv
    ///   is not the operator's launch. Such a first report CLOSES the slot with
    ///   a refusal ([`ResumeFlagsWrite::ClosedNotStartup`]), so a later
    ///   spoofed `startup` gets `AlreadySet` (review r2, N4);
    /// - NEVER creates a record (a flags-only row would be a phantom restore
    ///   candidate).
    pub fn set_resume_flags(
        &self,
        claude_session_id: &str,
        terminal_id: &str,
        source: Option<&str>,
        flags: crate::session::resume_argv::ResumeFlags,
    ) -> ResumeFlagsWrite {
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on set_resume_flags");
                return ResumeFlagsWrite::NoOpenRecordOnTerminal;
            }
        };
        let Some(rec) = m
            .get_mut(claude_session_id)
            .filter(|r| r.state == "open" && r.terminal_id == terminal_id)
        else {
            return ResumeFlagsWrite::NoOpenRecordOnTerminal;
        };
        if rec.resume_flags.is_some() {
            return ResumeFlagsWrite::AlreadySet;
        }
        let outcome = if source == Some("startup") {
            rec.resume_flags = Some(flags);
            ResumeFlagsWrite::Written
        } else {
            rec.resume_flags = Some(crate::session::resume_argv::ResumeFlags::Refused {
                reason: CLOSED_NOT_STARTUP.to_string(),
            });
            ResumeFlagsWrite::ClosedNotStartup
        };
        let changed = rec.clone();
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
        outcome
    }

    /// Close `claude_session_id`'s relaunch-flag slot if it is still empty
    /// and this report is not a `startup` — the first report was not the
    /// launch (review r2, N4). Same arms as [`Self::set_resume_flags`].
    pub fn close_resume_flags(
        &self,
        claude_session_id: &str,
        terminal_id: &str,
        source: Option<&str>,
    ) -> ResumeFlagsWrite {
        if source == Some("startup") {
            // A startup with no argv (the identity shim's own early POST, or a
            // launch with no shim): the hook's POST that follows carries it.
            return ResumeFlagsWrite::NoOpenRecordOnTerminal;
        }
        self.set_resume_flags(
            claude_session_id,
            terminal_id,
            source,
            crate::session::resume_argv::ResumeFlags::Replay { flags: vec![] },
        )
    }

    /// Merge a best-effort identity overlay onto an existing record — the D1
    /// refresh path used by the liveness poll, the `POST /control/session-open`
    /// confirmation and the spawn writers.
    ///
    /// STICKY, and that is the point: every `None` in `update` means "this
    /// source reported nothing", never "clear it". A live-registry read that
    /// misses the session (Claude Code had not written its per-process file
    /// yet, or the process already exited) therefore leaves the stored account
    /// and name intact instead of blanking the only durable copy. Blank strings
    /// are normalized to `None` first, so "reported empty" degrades to
    /// "reported nothing" rather than to a destructive write.
    ///
    /// Writes ONLY on a real change (an unchanged overlay is the common case on
    /// a 45s poll tick and must not cost a WAL append), and NEVER creates a
    /// record — an identity-only row would be a phantom restore candidate.
    /// Returns true iff the record was found and changed.
    pub fn update_identity(&self, claude_session_id: &str, update: &SessionIdentityUpdate) -> bool {
        let update = update.clone().normalized();
        if update.is_empty() {
            return false;
        }
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on update_identity");
                return false;
            }
        };
        let Some(rec) = m.get_mut(claude_session_id) else {
            debug!(
                claude_session_id,
                "session_lifecycle_store: no record for session — identity overlay dropped"
            );
            return false;
        };
        if !update.apply(rec) {
            return false; // nothing new — no durable write
        }
        let changed = rec.clone();
        debug!(
            claude_session_id,
            account = changed.account_label.as_deref().unwrap_or("?"),
            name = changed.session_name.as_deref().unwrap_or("?"),
            "session_lifecycle_store: session identity refreshed"
        );
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
        true
    }

    /// [`Self::update_identity`] addressed by TERMINAL id instead of session
    /// id, for the writers that only ever hold a terminal (the bypass-
    /// permissions emit sites, the spawn-time tenant stamp). Resolves through
    /// the same open-record lookup the reconnect path uses; a terminal with no
    /// open record is a debug-logged no-op.
    pub fn update_identity_by_terminal(
        &self,
        terminal_id: &str,
        update: &SessionIdentityUpdate,
    ) -> bool {
        let Some(rec) = self.find_open_by_terminal(terminal_id) else {
            debug!(
                terminal_id,
                "session_lifecycle_store: no open record for terminal — identity overlay dropped"
            );
            return false;
        };
        self.update_identity(&rec.claude_session_id, update)
    }

    /// Record the device default tenant a session was SPAWNED under (W-B of plan
    /// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`) on
    /// the open record for `terminal_id` — but only when that record was CREATED
    /// by this spawn (`opened_at >= spawned_since_ms`) and carries none yet.
    ///
    /// A record that pre-dates the spawn is a resume or boot restore of an older
    /// session: the default read now is the RESTORE-time default, which is
    /// exactly the value W-B exists not to report as the spawn's. Such a record
    /// keeps whatever it had, and one that predates the field stays unrecorded
    /// (UNKNOWN). Returns whether anything was written.
    pub fn record_spawn_device_default(
        &self,
        terminal_id: &str,
        spawn_default: SpawnDeviceDefault,
        spawned_since_ms: i64,
    ) -> bool {
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on record_spawn_device_default");
                return false;
            }
        };
        // The open record ranked as the session running on the terminal. A
        // terminal can carry several open rows (`record_open` supersedes only
        // unconfirmed siblings), so this is the ranked pick, not a first match;
        // the `opened_at` gate below still refuses a row older than the spawn.
        let rec = self
            .ranked_open_id(&m, terminal_id, |_| true)
            .and_then(|id| m.get_mut(&id));
        let Some(rec) = rec else {
            debug!(
                terminal_id,
                "session_lifecycle_store: no open record for terminal — spawn default dropped"
            );
            return false;
        };
        if rec.spawn_device_default.is_some() || rec.opened_at < spawned_since_ms {
            return false;
        }
        rec.spawn_device_default = Some(SpawnDeviceDefault {
            tenant_id: non_empty(spawn_default.tenant_id),
            unresolvable: spawn_default.unresolvable,
        });
        let changed = rec.clone();
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed),
            }],
        );
        true
    }

    /// Stamp the launcher's [`SpawnFacts`] on the open record a spawn just
    /// created on `terminal_id` (run ledger, plan
    /// `2026-10-23-session-duration-by-work-type-and-per-device-session-load`
    /// Phase 4). Called by every launch site right after its terminal exists —
    /// the `runner_spawn_sites` guard checks that each declared site does.
    ///
    /// Written only onto a record whose CURRENT open interval began at or after
    /// `spawned_since_ms` (taken by the caller before the spawn): a record that
    /// merely moved onto this terminal (an account migration of a live session)
    /// keeps the facts of the launch that started it. Of several, the most
    /// recently opened takes them. When the run is already counted the change is
    /// mirrored as a `merge`.
    ///
    /// A record there whose run has ended, and whose next one has not begun,
    /// keeps the facts for that run: a typed resume moves its session's record
    /// onto this terminal before its hook arrives. Returns whether a record took
    /// or kept the facts.
    pub fn record_spawn_facts(
        &self,
        terminal_id: &str,
        facts: SpawnFacts,
        spawned_since_ms: i64,
    ) -> bool {
        if terminal_id.trim().is_empty() {
            return false;
        }
        let changed = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on record_spawn_facts");
                    return false;
                }
            };
            let pending = PendingSpawn {
                terminal_id: terminal_id.to_string(),
                facts,
            };
            let mut deltas = Vec::new();
            let mut kept = false;
            for rec in m
                .values_mut()
                .filter(|r| open_on_terminal(r, terminal_id) && r.run.ended)
            {
                kept = true;
                if rec.run.pending_spawn.as_ref() != Some(&pending) {
                    rec.run.pending_spawn = Some(pending.clone());
                    deltas.push(LifecycleDelta::Upsert {
                        rec: Box::new(rec.clone()),
                    });
                }
            }
            let opened = |r: &TerminalSessionRecord| r.run.opened_at.unwrap_or(r.opened_at);
            let taker = m
                .values_mut()
                .filter(|r| {
                    open_on_terminal(r, terminal_id)
                        && !r.run.ended
                        && opened(r) >= spawned_since_ms
                })
                .max_by(|a, b| {
                    (opened(a), &a.claude_session_id).cmp(&(opened(b), &b.claude_session_id))
                });
            if taker.is_none() && !kept {
                debug!(
                    terminal_id,
                    "session_lifecycle_store: no record this spawn opened on the terminal — spawn facts dropped"
                );
                return false;
            }
            let taken = taker
                .filter(|rec| rec.spawn.as_ref() != Some(&pending.facts))
                .map(|rec| {
                    let had_start = rec.run.start_emitted;
                    rec.spawn = Some(pending.facts);
                    // A start HELD for these facts goes out now, carrying them;
                    // an already-emitted start gets them as a merge.
                    let event = if claim_start(rec, false) {
                        Some(RunEvent::Start)
                    } else if had_start && rec.run.started {
                        Some(RunEvent::Merge)
                    } else {
                        None
                    };
                    deltas.push(LifecycleDelta::Upsert {
                        rec: Box::new(rec.clone()),
                    });
                    (rec.clone(), event)
                });
            if !deltas.is_empty() {
                self.persist(m, &deltas);
            }
            taken
        };
        if let Some((changed, Some(event))) = changed {
            self.emit_run(&changed, event);
        }
        true
    }

    /// Record the session's FIRST slash command, read from its transcript's
    /// first operator `user` record (plan D3). `raw` is validated with
    /// [`valid_first_command`]; an invalid name is dropped, never truncated.
    /// Set once — a session keeps its first type. Mirrored as a `merge` when
    /// the run is already counted; otherwise the run's `start` carries it.
    /// Returns whether it was recorded.
    pub fn note_first_command(&self, claude_session_id: &str, raw: &str) -> bool {
        let Some(name) = valid_first_command(raw) else {
            return false;
        };
        let changed = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on note_first_command");
                    return false;
                }
            };
            let Some(rec) = m.get_mut(claude_session_id) else {
                return false;
            };
            if rec.run.first_command.is_some() {
                return false;
            }
            rec.run.first_command = Some(name);
            let changed = rec.clone();
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(changed.clone()),
                }],
            );
            changed
        };
        // A held start will carry it; only an emitted one needs the merge.
        if changed.run.start_emitted && !changed.run.ended {
            self.emit_run(&changed, RunEvent::Merge);
        }
        true
    }

    /// Stamp the boot-restore markers on a present record: `restored_from_boot_at`
    /// = now and `restore_tier` = `tier` (one of [`RESTORE_TIER_RESUMED`],
    /// [`RESTORE_TIER_TERMINAL_ONLY`], [`RESTORE_TIER_FAILED`]).
    ///
    /// Backend-owned and durable, exactly like `restore_pending_at`, so a
    /// frontend crash mid-restore cannot lose the evidence that this record was
    /// re-materialized rather than freshly created — the restore census has no
    /// other source for that claim.
    ///
    /// NOT monotonic-once: a restore that starts `terminal-only` and then lands
    /// its resume must be able to say so, and a retry re-stamps its own attempt
    /// time. Absent record → debug-logged no-op (never creates a row).
    ///
    /// ALWAYS re-stamps `restored_from_boot_at`, even when the tier is
    /// unchanged. The timestamp is the restore census's only way to tell a
    /// restore that happened THIS boot from a sticky stamp left by a previous
    /// one (`restored_from_boot_at` survives restarts by design), so skipping
    /// the write on a repeat tier would make a genuinely-restored session read
    /// as `missing` on every boot after its first. The cost is one WAL append
    /// per restore pass per record, which is bounded and rare.
    pub fn mark_restored_from_boot(&self, claude_session_id: &str, tier: &str) {
        let now = Utc::now().timestamp_millis();
        let changed = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on mark_restored_from_boot");
                    return;
                }
            };
            let Some(rec) = m.get_mut(claude_session_id) else {
                debug!(
                    claude_session_id,
                    tier, "session_lifecycle_store: no record for session — restore marker dropped"
                );
                return;
            };
            rec.restored_from_boot_at = Some(now);
            rec.restore_tier = Some(tier.to_string());
            // The previous runner's run ended when it stopped. A RESUMED tier
            // was already split by `mark_restore_pending` (idempotent here); a
            // terminal-only or failed restore runs no conversation, so it only
            // ends the old run.
            let boundary = boot_restore_boundary(rec, process_boot_ms(), &self.run_counter);
            let changed = rec.clone();
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(changed.clone()),
                }],
            );
            (changed, boundary)
        };
        let (changed, boundary) = changed;
        self.queue_ends(boundary.into_iter().collect());
        info!(
            claude_session_id,
            tier, "session-restore: record marked as restored from boot"
        );
        self.snapshot_change(std::iter::once(changed));
    }

    /// Adopt a gate continuation resumed by THIS process generation's boot
    /// restore (plan `2026-10-03-…` D3): when the OPEN record for
    /// `claude_session_id` carries a gate identity bound by a PRIOR generation
    /// (`gate_bound_boot_ms < current_boot_ms`, or no stamp at all) AND this
    /// boot's restore pass marked it, re-stamp
    /// `gate_bound_boot_ms = current_boot_ms` and return
    /// `(terminal_id, gate_id, consuming_device_id)` so the caller can
    /// re-register the terminal as a live continuation.
    ///
    /// **The restore marker is required.** Reopening is not restoring: an
    /// operator resuming a long-settled continuation by hand days later
    /// (Past Sessions, shell integration) re-records it through the same doors,
    /// and adopting that would re-register a continuation for a gate that was
    /// resolved long ago and hold a cap slot for it. The boot-restore drain
    /// stamps `restored_from_boot_at` via
    /// [`Self::mark_restore_pending`] BEFORE it types the resume, i.e. before
    /// either re-record door can fire, and the stamp is sticky — unlike
    /// `restore_pending_at`, which the verified branch clears in a race with
    /// the re-assert. So the predicate is `restored_from_boot_at >=
    /// current_boot_ms`.
    ///
    /// `None` — and no write — for a record that is closed, absent, carries no
    /// gate, was not restored by this boot, was restored `terminal-only` (no
    /// agent is running in the pane), or is already bound to this
    /// generation. That last arm makes the call idempotent.
    pub fn adopt_restored_gate(
        &self,
        claude_session_id: &str,
        current_boot_ms: i64,
    ) -> Option<(String, uuid::Uuid, Option<uuid::Uuid>)> {
        let (changed, adopted) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on adopt_restored_gate");
                    return None;
                }
            };
            let rec = m.get_mut(claude_session_id)?;
            if rec.state != "open" || rec.terminal_id.trim().is_empty() {
                return None;
            }
            if rec
                .restored_from_boot_at
                .is_none_or(|t| t < current_boot_ms)
            {
                return None;
            }
            // A terminal-only restore brought back no conversation and types
            // no resume: adopting its bare shell would hold a cap slot for
            // nothing and re-stamp the generation, so its eventual
            // `terminal-only-idle` close (D2) could not report.
            //
            // `failed` is deliberately NOT refused: `mark_restore_pending`
            // stamps it BEFORE the resume is typed and only a verified
            // handshake promotes it to `resumed`, so it is the tier every
            // adoption door sees for a resume that is in fact running.
            if rec.restore_tier.as_deref() == Some(RESTORE_TIER_TERMINAL_ONLY) {
                return None;
            }
            let gate_id = uuid::Uuid::parse_str(rec.gate_id.as_deref()?.trim()).ok()?;
            if rec.gate_bound_boot_ms.is_some_and(|b| b >= current_boot_ms) {
                return None;
            }
            let consuming_device_id = rec
                .gate_consuming_device_id
                .as_deref()
                .and_then(|d| uuid::Uuid::parse_str(d.trim()).ok());
            rec.gate_bound_boot_ms = Some(current_boot_ms);
            let changed = rec.clone();
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(changed.clone()),
                }],
            );
            let adopted = (changed.terminal_id.clone(), gate_id, consuming_device_id);
            (changed, adopted)
        };
        info!(
            claude_session_id,
            terminal_id = %adopted.0,
            gate_id = %adopted.1,
            "session-restore: gate continuation re-bound to this process generation"
        );
        self.snapshot_change(std::iter::once(changed));
        Some(adopted)
    }

    /// Re-key a record from `old_id` to `new_id`: remove the entry stored under
    /// `old_id` and re-insert it under `new_id`, updating the record's own
    /// `claude_session_id` to match. Atomic under the same lock + persisted via
    /// the existing temp-file write.
    ///
    /// ## Why a re-key, not a field edit
    ///
    /// `claude_session_id` is the MAP KEY ([`record_open`] does
    /// `m.entry(rec.claude_session_id.clone())`, and the in-place refresh block
    /// only touches non-key fields). An adapter that reports a CORRECTED id can
    /// therefore not change the key by re-recording — it must re-key.
    ///
    /// No-op (no write) when: `old_id == new_id`; `old_id` is absent; or `new_id`
    /// is ALREADY present (re-keying onto a live row would clobber it — refuse
    /// rather than lose data). The production caller is the reconcile's
    /// identity repair, through [`Self::rekey_identity_if_unchanged`], which
    /// re-keys a pane whose claude runs another id than its spawn pin (an
    /// account shortcut typed into the pane). Launch-failure liveness is NOT
    /// carried: it lives in `terminal::launch_failure::registry()`, keyed by
    /// the old id — a caller carries it with `registry().carry_alive`.
    pub fn rekey_session(&self, old_id: &str, new_id: &str) -> RekeyOutcome {
        self.rekey_where(old_id, new_id, |_| true, |_| false, |_| {})
    }

    /// The one re-key primitive: under the store's lock, re-key `old_id` to
    /// `new_id` only when `admit` accepts the record as it stands, applying
    /// `mutate` to it in the same persisted write (one `Remove` + one `Upsert`
    /// delta, so a reader never sees the id change without the rest).
    ///
    /// A record already keyed by `new_id` refuses the re-key
    /// ([`RekeyOutcome::Occupied`]) unless `evict_occupant` accepts it. An
    /// evicted occupant is replaced by the re-keyed record in the same write,
    /// which takes the occupant's SESSION-scoped fields exactly — tenant,
    /// spawn-time default, handle, gate binding, name and adoption provenance,
    /// None included, over the re-keyed pin's — then the rest of the one
    /// eviction carry ([`inherit_session_fields`]), and is no pane's donor
    /// (`pane_native_terminal` cleared). A non-evicting re-key keeps the
    /// record's donor mark: it is the pane's pin renamed.
    pub(crate) fn rekey_where(
        &self,
        old_id: &str,
        new_id: &str,
        admit: impl FnOnce(&TerminalSessionRecord) -> bool,
        evict_occupant: impl FnOnce(&TerminalSessionRecord) -> bool,
        mutate: impl FnOnce(&mut TerminalSessionRecord),
    ) -> RekeyOutcome {
        if old_id == new_id {
            return RekeyOutcome::Missing;
        }
        let (rekeyed, runs) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on rekey_session");
                    return RekeyOutcome::Unavailable;
                }
            };
            let Some(current) = m.get(old_id) else {
                return RekeyOutcome::Missing; // old id absent — nothing to re-key
            };
            if !admit(current) {
                return RekeyOutcome::Stale;
            }
            let evicting = match m.get(new_id) {
                None => false,
                Some(occupant) if evict_occupant(occupant) => true,
                Some(_) => return RekeyOutcome::Occupied,
            };
            let Some(mut rec) = m.remove(old_id) else {
                return RekeyOutcome::Missing;
            };
            let mut evicted = if evicting { m.remove(new_id) } else { None };
            let evicted_run = evicted
                .as_mut()
                .and_then(|o| end_evicted_run(o, process_boot_ms(), &self.run_counter));
            rec.claude_session_id = new_id.to_string();
            if let Some(occupant) = &evicted {
                // The SESSION's own fields, exactly as its earlier record held
                // them — None included — never the re-keyed pin's, which are
                // the pane's (review r10 A3, r11 A7): the same result the
                // successor eviction gives, whose successor carries none of
                // the pane's. `inherit_session_fields` then applies the rest
                // of the one eviction carry.
                rec.tenant_id = occupant.tenant_id.clone();
                rec.spawn_device_default = occupant.spawn_device_default.clone();
                rec.handle = occupant.handle.clone();
                rec.gate_id = occupant.gate_id.clone();
                rec.gate_dispatched_at = occupant.gate_dispatched_at.clone();
                rec.gate_consuming_device_id = occupant.gate_consuming_device_id.clone();
                rec.gate_bound_boot_ms = occupant.gate_bound_boot_ms;
                rec.session_name = occupant.session_name.clone();
                rec.name_source = occupant.name_source.clone();
                rec.adopted_from = occupant.adopted_from.clone();
                inherit_session_fields(&mut rec, occupant, self.boot_ms.load(Ordering::Relaxed));
                // Its facts are the session's, not this pane's: no donor.
                rec.pane_native_terminal = None;
            }
            mutate(&mut rec);
            // Run ledger: a re-key that CONFIRMS the record makes it a run, as
            // `confirm_session` does.
            begin_run_if_due(&mut rec, &self.run_counter);
            let runs = OpenRuns {
                began: claim_start(&mut rec, false),
                ends: evicted_run.into_iter().collect(),
            };
            // A non-evicting re-key keeps the pin's mark (the pin renamed:
            // still this pane's facts) only while the record stays on the
            // terminal the mark names.
            if rec.pane_native_terminal.as_deref() != Some(rec.terminal_id.as_str()) {
                rec.pane_native_terminal = None;
            }
            m.insert(new_id.to_string(), rec.clone());
            self.note_bound(&rec.claude_session_id, &rec.terminal_id);
            self.persist(
                m,
                &[
                    LifecycleDelta::Remove {
                        id: old_id.to_string(),
                    },
                    LifecycleDelta::Upsert {
                        rec: Box::new(rec.clone()),
                    },
                ],
            );
            (rec, runs)
        };
        self.queue_ends(runs.ends);
        if runs.began {
            self.emit_run(&rekeyed, RunEvent::Start);
        }
        self.snapshot_change(std::iter::once(rekeyed.clone()));
        RekeyOutcome::Rekeyed(Box::new(rekeyed))
    }

    /// Remove a record outright (session-restore-redesign Phase 4 reconcile
    /// phantom-prune). Unlike [`record_close`], which leaves a `closed` row that
    /// the restore-grace logic might still resurrect, this DELETES the entry so a
    /// phantom provisional record (authoritative-but-unconfirmed, no live process
    /// and no transcript) can never auto-resume on any future boot. No-op (no
    /// write) if the id is absent.
    /// A removal appends only a `Remove` delta and NO snapshot-history entry: a
    /// `SnapshotSession` can only express a record that exists, and the history
    /// reader ([`crate::session::snapshot_history::read_all_snapshot_sessions`])
    /// merges the newest line per id — so even under the old full-registry
    /// append, a removed id kept showing up from the older lines that still
    /// carried it. Omitting the entry is therefore behavior-preserving.
    pub fn remove_session(&self, claude_session_id: &str) {
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on remove_session");
                return;
            }
        };
        let Some(removed) = m.remove(claude_session_id) else {
            return; // absent — nothing to flush
        };
        self.persist(
            m,
            &[LifecycleDelta::Remove {
                id: claude_session_id.to_string(),
            }],
        );
        // The row that owed them is gone, so this is their only attempt.
        self.queue_ends_now(removed.run.owed_ends);
    }

    /// Clone of the open record whose session is RUNNING on `terminal_id`, if
    /// any. A blank id resolves to nothing — it is how an unbound row (a held
    /// one included) is represented.
    ///
    /// A terminal can carry several open rows at once — a pane whose operator
    /// ran `/resume` (or typed `claude --resume X`) keeps the pane's original
    /// confirmed row open beside the resumed one, because the hook bind evicts
    /// only UNCONFIRMED siblings. So this is NOT a first match over the
    /// `HashMap`: it picks the same row [`Self::latest_open_on_terminal`]
    /// ranks highest. A first match once made the token-exhaustion migration
    /// resume a 7-day-stale pane session and close the pane running the real
    /// one (2026-10-29, terminal `5b27af82`).
    pub fn find_open_by_terminal(&self, terminal_id: &str) -> Option<TerminalSessionRecord> {
        self.ranked_open_on_terminal(terminal_id, |_| true)
    }

    /// Like [`Self::find_open_by_terminal`], but only returns a CONFIRMED
    /// record — one whose `confirmed_at` is set (a provider SessionStart hook
    /// fired, or a start-anchored `observed`/`reconciled` bind proved a real
    /// session exists here).
    ///
    /// This is what `terminal_list`'s `sessionIdsByTerminal` map uses to
    /// re-attach `claudeSessionId` to reconnected/other tabs. The confirmed
    /// gate is load-bearing: the spawn-time identity seam (`apply_identity_seam`)
    /// mints a fresh session id and records an AUTHORITATIVE-but-PROVISIONAL
    /// `open` row for EVERY terminal — including a plain interactive shell that
    /// never runs a provider (a phantom), and a non-pinned launch whose minted
    /// uuid is NOT the id the process actually runs under. Surfacing an
    /// unconfirmed id would bind a phantom / foreign / never-used id onto the
    /// tab: the per-session PR dropdown would poll coord for a non-existent
    /// session every minute, session-scoped UI-bridge selectors would key off a
    /// dead id, and — because the transcript-poll capture stops as soon as a tab
    /// carries ANY id (`useTabSessionIdCapture`) — the tab could be PERMANENTLY
    /// mis-bound to the seam's uuid instead of the real run id. Gating on
    /// `confirmed_at` mirrors the reconcile phantom gate
    /// ([`crate::session::reconcile::is_phantom_record`]) and the restore
    /// classifier, so only a real, correctly-identified session lights up
    /// session-scoped UI.
    pub fn find_confirmed_open_by_terminal(
        &self,
        terminal_id: &str,
    ) -> Option<TerminalSessionRecord> {
        self.ranked_open_on_terminal(terminal_id, is_confirmed)
    }

    /// [`Self::find_confirmed_open_by_terminal`] for many terminals at once:
    /// `terminal id -> the row that lookup returns`, with a terminal that has
    /// no confirmed open row absent from the map. Same admission (confirmed
    /// only) and the same ranking ([`Self::latest_open_on_terminal`]'s
    /// order), so a terminal carrying several open rows maps to the ranked
    /// one, never to whichever the `HashMap` yields last — and a plain
    /// shell's provisional seam row maps to nothing.
    ///
    /// Takes the `map` lock ONCE for the whole batch rather than once per
    /// terminal, so a page-wide read (`GET /terminal-pages`) does not queue
    /// behind every lifecycle write once per pane.
    pub fn confirmed_open_by_terminals<'a>(
        &self,
        terminal_ids: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, TerminalSessionRecord> {
        let m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on confirmed_open_by_terminals");
                return HashMap::new();
            }
        };
        terminal_ids
            .into_iter()
            .filter_map(|terminal_id| {
                let id = self.ranked_open_id(&m, terminal_id, is_confirmed)?;
                m.get(&id)
                    .cloned()
                    .map(|rec| (terminal_id.to_string(), rec))
            })
            .collect()
    }

    /// Record that a provider's SessionStart hook just reported
    /// `claude_session_id` — the process that hook came from is now the one
    /// running in its terminal. Feeds [`Self::latest_open_on_terminal`]: the
    /// process-local order, and the durable
    /// [`TerminalSessionRecord::last_session_start_at`] stamp that carries the
    /// answer across a restart. Never creates a record.
    pub fn note_session_start_hook(&self, claude_session_id: &str) {
        let now = Utc::now().timestamp_millis();
        match self.map.lock() {
            Ok(mut m) => {
                if let Some(rec) = m.get_mut(claude_session_id) {
                    rec.last_session_start_at = Some(now);
                    let changed = rec.clone();
                    // Not snapshotted or mirrored: the stamp is a ranking
                    // input for terminal lookups, not layout or wire state.
                    self.persist(
                        m,
                        &[LifecycleDelta::Upsert {
                            rec: Box::new(changed),
                        }],
                    );
                }
            }
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on note_session_start_hook");
            }
        }
        let mut g = self.hook_order();
        g.0 += 1;
        let seq = g.0;
        g.1.insert(claude_session_id.to_string(), seq);
    }

    /// The process-local hook order. A poisoned lock is recovered rather than
    /// refused: the guarded data is a counter and a map with no invariant a
    /// panic can break, and refusing would blank every terminal lookup.
    fn hook_order(&self) -> std::sync::MutexGuard<'_, (u64, HashMap<String, u64>)> {
        self.session_start_hooks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// The MOST RECENT open session on `terminal_id`, other than `exclude` —
    /// the session a `/clear` hook on that terminal continued.
    ///
    /// A terminal routinely carries several open, confirmed rows (a pane
    /// pinned to P whose operator then typed `claude --resume X`: the hook
    /// bind evicts only UNCONFIRMED siblings, confirming runs no supersede
    /// scan, and liveness keeps both alive while any provider runs in the
    /// subtree), so a first match over the `HashMap` would pick one by
    /// iteration order. This ranks instead, greatest wins:
    ///
    /// 1. the latest SessionStart hook seen for the id in this process
    ///    ([`Self::note_session_start_hook`]) — a row with one outranks a row
    ///    without;
    /// 2. then the durable [`TerminalSessionRecord::last_session_start_at`] —
    ///    the same fact, surviving a restart or a holder handoff, whose adopted
    ///    panes fire no new hook;
    /// 3. then `confirmed_at` (a confirmed row outranks an unconfirmed one);
    /// 4. then `last_seen_at`, then `opened_at`;
    /// 5. then `claude_session_id`, so the choice is deterministic even on a
    ///    full tie.
    ///
    /// Hook order comes before `confirmed_at` because `confirmed_at` is
    /// monotonic: a typed resume of a session confirmed BEFORE the pane's own
    /// session keeps the older stamp and would lose to the pane on
    /// `confirmed_at` alone. The process-local order leads the durable stamp
    /// because it cannot be misordered by a wall-clock step.
    pub fn latest_open_on_terminal(
        &self,
        terminal_id: &str,
        exclude: &str,
    ) -> Option<TerminalSessionRecord> {
        self.ranked_open_on_terminal(terminal_id, |r| r.claude_session_id != exclude)
    }

    /// The open row on `terminal_id` that `admit` accepts and that ranks
    /// highest by [`Self::latest_open_on_terminal`]'s order — the selector
    /// behind the "which session is running on this terminal" reads and the
    /// terminal-keyed writes. (Closing by terminal ranks differently, by
    /// [`open_authority_key`]: it settles which row a dead PTY's exit closes.)
    fn ranked_open_on_terminal(
        &self,
        terminal_id: &str,
        admit: impl Fn(&TerminalSessionRecord) -> bool,
    ) -> Option<TerminalSessionRecord> {
        let m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on ranked_open_on_terminal");
                return None;
            }
        };
        let id = self.ranked_open_id(&m, terminal_id, admit)?;
        m.get(&id).cloned()
    }

    /// Id of the row [`Self::ranked_open_on_terminal`] picks, for a caller
    /// already holding `map`. Takes the hook-order lock, so it keeps the
    /// store's LOCK ORDER — `map` then hooks.
    fn ranked_open_id(
        &self,
        m: &HashMap<String, TerminalSessionRecord>,
        terminal_id: &str,
        admit: impl Fn(&TerminalSessionRecord) -> bool,
    ) -> Option<String> {
        if terminal_id.trim().is_empty() {
            return None;
        }
        let hooks = self.hook_order();
        m.values()
            .filter(|r| open_on_terminal(r, terminal_id) && admit(r))
            .max_by(|a, b| {
                let key = |r: &TerminalSessionRecord| {
                    (
                        hooks.1.get(&r.claude_session_id).copied(),
                        r.last_session_start_at,
                        r.confirmed_at,
                        r.last_seen_at,
                        r.opened_at,
                    )
                };
                key(a)
                    .cmp(&key(b))
                    .then_with(|| a.claude_session_id.cmp(&b.claude_session_id))
            })
            .map(|r| r.claude_session_id.clone())
    }

    /// Clone of the record for `claude_session_id`, open or closed.
    pub fn get(&self, claude_session_id: &str) -> Option<TerminalSessionRecord> {
        match self.map.lock() {
            Ok(m) => m.get(claude_session_id).cloned(),
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on get");
                None
            }
        }
    }

    /// [`Self::get`] for a caller that must tell "no record" from "the store
    /// could not be read": `Err(`[`RecordUnknown`]`)` where `get` answers
    /// `None` without knowing the record is absent. An authorization decision
    /// reads this one (`POST /sessions/transcript-bind`'s hosting check), so an
    /// unreadable store refuses instead of reading as "no terminal hosts this
    /// session". Two shapes are unreadable:
    ///
    /// - the lock is poisoned — every id is `Err`, as in
    ///   [`Self::all_records_checked`];
    /// - the snapshot is DEGRADED ([`load_map`]: a read error, a file that is
    ///   not a JSON object, or a dropped malformed row, in this load or in an
    ///   earlier one whose marker is still on disk) — an id the map does not
    ///   hold is `Err`, because the record may be one a load lost, while an
    ///   id it does hold is still `Ok(Some)`.
    ///
    /// The `Err` names which ([`RecordUnknown`]), and for a degraded snapshot
    /// whether its original was preserved, read under the same lock as the
    /// map — so a caller describing the files to an operator describes the
    /// state that actually held.
    ///
    /// Only this reader distinguishes a degraded load; every other reader
    /// answers from the map as it stands.
    pub fn get_checked(
        &self,
        claude_session_id: &str,
    ) -> Result<Option<TerminalSessionRecord>, RecordUnknown> {
        match self.map.lock() {
            Ok(m) => match m.get(claude_session_id) {
                Some(rec) => Ok(Some(rec.clone())),
                None => match DegradedLoad::decode(self.load_degraded.load(Ordering::Acquire)) {
                    Some(how) => Err(RecordUnknown::Degraded(how)),
                    None => Ok(None),
                },
            },
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on get_checked");
                Err(RecordUnknown::Poisoned)
            }
        }
    }

    /// Clone of every record whose `state == "open"`.
    pub fn open_records(&self) -> Vec<TerminalSessionRecord> {
        self.cloned_where("open_records", |r| r.state == "open")
    }

    /// Clone of every record, open and closed, taken under the store lock
    /// with no admission filter. A closed row is kept for at least
    /// [`CLOSED_RETENTION_MS`] (24 h): the prune also keeps a live terminal's
    /// newest closed row, and a closed row with no `closed_at`. The restore
    /// set is
    /// [`restorable_records`](Self::restorable_records). A per-request path
    /// that needs only some records uses
    /// [`records_where_checked`](Self::records_where_checked), which clones
    /// only the records its predicate accepts.
    pub fn all_records(&self) -> Vec<TerminalSessionRecord> {
        match self.map.lock() {
            Ok(m) => m.values().cloned().collect(),
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on all_records");
                Vec::new()
            }
        }
    }

    /// Clone of every record `keep` accepts, OPEN or CLOSED. The predicate
    /// runs under the store lock and only accepted records are cloned, so a
    /// caller that reads a small subset pays for that subset, not for every
    /// closed row the 24 h retention holds ([`all_records`](Self::all_records)).
    /// `keep` must be cheap and must not call back into this store, because
    /// the lock is not re-entrant.
    ///
    /// CHECKED, like [`all_records_checked`](Self::all_records_checked): a
    /// poisoned lock is `Err(RegistryUnavailable)`, never an empty `Vec`. Its
    /// reader (the coord-mcp caller-session resolver) treats "no record
    /// contradicts the client's asserted id" as licence to forward that id,
    /// and an unreadable registry cannot support that answer. The unchecked
    /// `records_where` this replaced answered empty and so forwarded the
    /// assertion unchecked (plan
    /// `2026-12-13-a-poisoned-session-store-lock-lets-the-caller-session-resolver-forward-an-unchecked-assertion`).
    pub fn records_where_checked(
        &self,
        keep: impl Fn(&TerminalSessionRecord) -> bool,
    ) -> Result<Vec<TerminalSessionRecord>, RegistryUnavailable> {
        match self.map.lock() {
            Ok(m) => Ok(m.values().filter(|r| keep(r)).cloned().collect()),
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on records_where_checked");
                Err(RegistryUnavailable)
            }
        }
    }

    /// Clone of every record `keep` accepts, naming `reader` in the
    /// poisoned-lock warning so the log says which reader met it. A poisoned
    /// lock yields an empty `Vec`; a reader that must tell "unreadable" from
    /// "no record" uses [`records_where_checked`](Self::records_where_checked).
    fn cloned_where(
        &self,
        reader: &'static str,
        keep: impl Fn(&TerminalSessionRecord) -> bool,
    ) -> Vec<TerminalSessionRecord> {
        match self.map.lock() {
            Ok(m) => m.values().filter(|r| keep(r)).cloned().collect(),
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on {}", reader);
                Vec::new()
            }
        }
    }

    /// [`Self::all_records`] for a reader that must not answer "not found"
    /// from an unreadable registry: a poisoned lock is
    /// `Err(RegistryUnavailable)`, never an empty `Vec`. `GET
    /// /sessions/{id}/stop-reason` reads through this so a poisoned lock is a
    /// 503, not a 404 for a session that may well exist.
    pub fn all_records_checked(&self) -> Result<Vec<TerminalSessionRecord>, RegistryUnavailable> {
        match self.map.lock() {
            Ok(m) => Ok(m.values().cloned().collect()),
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on all_records_checked");
                Err(RegistryUnavailable)
            }
        }
    }

    /// Poison the registry lock, for tests of a reader's unreadable-registry
    /// arm.
    #[cfg(test)]
    pub(crate) fn poison_for_test(&self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = self.map.lock();
            panic!("poisoning the session lifecycle registry for a test");
        }));
        assert!(self.map.is_poisoned());
    }

    /// Run `f` over [`Self::unsynced_finished_records`] with `finish_forward`
    /// held for the read AND whatever `f` enqueues — the serialized door for
    /// the registrar's late-delivery paths. Without it a delivery could read a
    /// still-finished record, lose the race to an unmark, and enqueue its
    /// `Finished` after the unmark's `working`, leaving coord `finished` for a
    /// session the operator unmarked, with nothing left to retry. `f` must not
    /// call [`Self::set_finished`] (the lock is not re-entrant).
    pub fn with_unsynced_finished_records<R>(
        &self,
        f: impl FnOnce(Vec<TerminalSessionRecord>) -> R,
    ) -> R {
        let _forward = self
            .finish_forward
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(self.unsynced_finished_records())
    }

    /// Test seam: whether `finish_forward` is held right now (by anyone).
    #[cfg(test)]
    pub(crate) fn finish_forward_held(&self) -> bool {
        self.finish_forward.try_lock().is_err()
    }

    /// Clone of every record carrying a finished marker coord has not ACKed
    /// (`finished_at` set, `finish_synced` false) — the marks whose coord
    /// write is still owed. Filtered under the lock so a late-delivery pass
    /// clones only those, not the whole registry.
    pub fn unsynced_finished_records(&self) -> Vec<TerminalSessionRecord> {
        self.cloned_where("unsynced_finished_records", |r| {
            r.finished_at.is_some() && !r.finish_synced
        })
    }

    /// Clone of every record that should be RESTORED on boot. This is the
    /// subset of records the restore path resurrects:
    ///
    /// - every `state == "open"` record that is RECENT relative to the
    ///   registry's anchor (see below) — a hard crash AND a clean shutdown
    ///   whose `pty-exit` close never flushed both leave fresh open rows,
    ///   while a stale ghost row (terminal long gone) carries an old
    ///   `last_seen_at` and is excluded on every boot kind, PLUS
    /// - every `state == "closed"` record whose `close_reason == "pty-exit"`
    ///   (its PTY died — the case a GRACEFUL restart produces by firing
    ///   `handleExit` on every live PTY) that closed within the
    ///   [`RESTORABLE_PTY_EXIT_MS`] grace window OF THE ANCHOR, PLUS
    /// - every `state == "closed"` record whose `close_reason == "poll-dead"`
    ///   (the liveness poll closed an idle-but-live shell) that closed within
    ///   the [`RESTORABLE_POLL_DEAD_MS`] grace window of the anchor — a poll-dead close is
    ///   uncertain (the shell pty was still alive), so an immediate restart
    ///   should bring the session back rather than silently drop it, PLUS
    /// - every `state == "closed"` record whose `close_reason == "launch-failed"`
    ///   (its pane's Claude CLI never launched) that closed within the
    ///   [`RESTORABLE_LAUNCH_FAILED_MS`] grace window of the anchor — nothing
    ///   ran, so it restores exactly like a `poll-dead` close.
    ///
    /// Records closed for any other reason (explicit user close, the poll's
    /// `"no-terminal"` orphan close), or `pty-exit` / `poll-dead` /
    /// `launch-failed` closes older than their grace windows, are excluded — a
    /// user who closes a tab does not want it resurrected, and a long-dead close
    /// is stale.
    ///
    /// The liveness arms live in [`restore_admissible`] (shared with the
    /// ledger roster, [`Self::roster_records`]); this method adds only the
    /// finished filter and the terminal dedupe.
    ///
    /// ## Anchored recency (open AND closed rows)
    ///
    /// An open row is admitted iff
    /// `anchor - last_seen_at <= RESTORABLE_OPEN_ANCHOR_GRACE_MS`, and a
    /// `pty-exit` / `poll-dead` closed row iff `anchor - closed_at <= grace` —
    /// the closed arms were wall-clock (`now - closed_at`) until plan
    /// `2026-10-04-runner-session-roster-restore-picker` Phase 1, so a graceful
    /// rebuild taking longer than 10 minutes restored nothing. The
    /// anchor is the registry's LAST moment of genuine session life, NOT
    /// wall-clock now — and a row from the PRIOR process (stamped before this
    /// process booted) is measured against the prior process's last moment
    /// only, never against this process's own restores and touches (see
    /// [`RestoreAnchors`], which also covers the shutdown marker and the crash
    /// boot's heartbeat).
    ///
    /// A wall-clock rule (`now - last_seen <= grace`) would restore NOTHING
    /// after any downtime longer than the grace (a crash, an hours-later boot);
    /// the row-relative anchor is downtime-proof — when the whole registry dies
    /// together the anchor equals the crash instant, so `anchor - last_seen ≈ 0`
    /// and the cohort survives regardless of how long the runner was down. A
    /// genuinely-newer prior row (one that really was alive later) legitimately
    /// advances the anchor; a crash cohort more than `grace` older than that is
    /// stale and excluded from boot restore. Nothing else re-offers it on
    /// restore: `terminal_session_list_open` returns this set and nothing more.
    /// Its row stays in the registry, so it remains resumable by hand from the
    /// Past Sessions surface (`session::past_sessions`).
    ///
    /// ## A late restore admits the same cohort (drain-deferred boot)
    ///
    /// The boot partition above is also what keeps a WITHHELD restore honest:
    /// when a coord device drain defers `BootResume` for hours, every session
    /// this process hosts is touched each poll tick, and a single anchor over
    /// every row would walk forward to "now" and strand the prior boot's crash
    /// cohort (plan `2026-10-01-drain-deferred-restore-is-swept-as-orphans`).
    /// Because a row stamped before the boot is judged against the PRIOR anchor
    /// only, a restore run hours late admits exactly the cohort a restore at
    /// boot would have admitted. The boot line is the store's own (`boot_ms`,
    /// the process-boot latch), so the restore set, the roster and the restore
    /// census can never disagree about which side of it a row is on.
    ///
    /// ## One-live-session-per-terminal (open rows)
    ///
    /// A PTY hosts at most ONE live provider session, but the durable registry
    /// can hold several `open` rows on one `terminal_id` (P4: a reused terminal
    /// whose prior runs' exit-closes never fired — see
    /// [`Self::repair_terminal_id_collisions`]). Restore maps a terminal to a
    /// single session, so returning N open rows on one terminal collapses them.
    /// The persistent boot repair fixes the durable store, but it must not RACE
    /// the frontend's on-mount restore read, so the read is deduped here too:
    /// among admitted `open` rows sharing a non-empty `terminal_id` we keep the
    /// single most-authoritative one ([`open_authority_key`]) and drop the rest
    /// — a row held for an account choice has no terminal, so it is kept but
    /// never contests one (see [`dedupe_open_by_terminal`]). This is
    /// idempotent with the boot repair and immunizes the read regardless of when
    /// the repair persists.
    pub fn restorable_records(
        &self,
        prior_marker_at: Option<i64>,
        boot_was_clean: bool,
    ) -> Vec<TerminalSessionRecord> {
        self.admitted_records(prior_marker_at, boot_was_clean).0
    }

    /// The session ROSTER the rebuild-safe ledger captures
    /// ([`crate::session::session_ledger::capture`]): EXACTLY the set
    /// [`Self::restorable_records`] returns — the same [`restore_admissible`]
    /// admission against the same anchors, and the same one-row-per-terminal
    /// dedupe — followed by the admitted FINISHED rows (the ledger tags them),
    /// so a mistaken Finish stays undoable from the roster.
    ///
    /// Why not [`Self::open_records`]: a graceful stop closes every PTY
    /// `pty-exit`, so a poll tick between those exits and process exit would
    /// otherwise write a shrunken (or empty) ledger while the next boot still
    /// restores the closed rows. And why not `open ∪ admissible`: a stale
    /// `open` ghost (or a second `open` row on one terminal) is in no restore
    /// set, so listing it made the "will come back" preview overcount the next
    /// boot's restore census. With this set the ledger's UNFINISHED entries ARE
    /// the restore set (plan `2026-10-04-runner-session-roster-restore-picker`,
    /// Phases 2 and 5).
    pub fn roster_records(
        &self,
        prior_marker_at: Option<i64>,
        boot_was_clean: bool,
    ) -> Vec<TerminalSessionRecord> {
        let (mut roster, finished) = self.admitted_records(prior_marker_at, boot_was_clean);
        roster.extend(finished);
        roster
    }

    /// Every row [`restore_admissible`] admits, split on the WORK axis:
    /// `(unfinished — deduped to one open row per terminal, finished)`.
    ///
    /// FINISHED is terminal for restore and outranks every liveness arm: a
    /// finished session is not restorable no matter how recently it was alive,
    /// how it closed, or whether it is still `open`. That is the line that
    /// makes "rebuild the runner, get only the UNFINISHED sessions back" true
    /// (plan `2026-09-01-session-finished-marker-and-unfinished-resume`), and it
    /// keeps a finished session out of the restore census's expected set, so it
    /// is never counted as a strand. It is applied BEFORE the terminal dedupe,
    /// so a finished row can never win a terminal from an unfinished one.
    fn admitted_records(
        &self,
        prior_marker_at: Option<i64>,
        boot_was_clean: bool,
    ) -> (Vec<TerminalSessionRecord>, Vec<TerminalSessionRecord>) {
        // Read before the map lock: the heartbeat is the history's own latch.
        let prior_heartbeat_ms = self
            .snapshot_history
            .get()
            .and_then(|h| h.prior_last_append_ms());
        let observed = self
            .observation_epoch
            .get()
            .map(|e| e.observed())
            .unwrap_or_default();
        let prior_held: HashSet<&str> = self
            .observation_epoch
            .get()
            .map(|e| e.prior_held_unjudged().iter().map(String::as_str).collect())
            .unwrap_or_default();
        let marker_teardown_complete = self.prior_teardown_complete.get().copied();
        let boot_ms = self.boot_ms.load(Ordering::Relaxed);
        // Snapshot under the lock, probe and dedupe AFTER it is released: the
        // transcript probe is filesystem I/O and must not run while `map` is
        // held. Hosted here (not in `restore_candidates`) so every consumer of
        // the one-row-per-terminal set (the restore read, the roster and the
        // ledger) ranks by the same transcript evidence.
        let admitted = match self.map.lock() {
            Ok(m) => {
                let now_ms = Utc::now().timestamp_millis();
                let held = |r: &TerminalSessionRecord| {
                    awaiting_prior_boot_restore(r, &prior_held, boot_ms, now_ms)
                };
                let anchors = restore_anchors(
                    m.values().filter(|r| !held(r)),
                    prior_marker_at,
                    boot_was_clean,
                    marker_teardown_complete,
                    prior_heartbeat_ms,
                    observed,
                    boot_ms,
                    now_ms,
                );
                let (finished, unfinished): (Vec<_>, Vec<_>) = m
                    .values()
                    .filter(|r| held(r) || restore_admissible(r, &anchors, now_ms))
                    .cloned()
                    .partition(|r| r.finished_at.is_some());
                (unfinished, finished)
            }
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on admitted_records");
                (Vec::new(), Vec::new())
            }
        };
        let (unfinished, finished) = admitted;
        let transcripts = self.probe_contested_rows(&unfinished);
        (dedupe_open_by_terminal(unfinished, &transcripts), finished)
    }

    /// Transcript probe answers (session id -> [`Self::probe_transcript_exists`])
    /// for the rows that CONTEST a terminal: `open` rows sharing a non-empty
    /// `terminal_id` with at least one other `open` row. A row alone on its
    /// terminal has nothing to be ranked against and is not probed, so the
    /// common case (no collision) costs no filesystem read at all.
    ///
    /// Takes cloned rows and never touches `map`: the caller snapshots under
    /// the lock and calls this after releasing it. The result feeds
    /// [`open_authority_key`] / [`dedupe_open_by_terminal`], which stay pure.
    fn probe_contested_rows(
        &self,
        rows: &[TerminalSessionRecord],
    ) -> HashMap<String, Option<bool>> {
        let mut per_terminal: HashMap<&str, Vec<&TerminalSessionRecord>> = HashMap::new();
        for r in rows {
            if r.state == "open" && !r.terminal_id.trim().is_empty() {
                per_terminal
                    .entry(r.terminal_id.as_str())
                    .or_default()
                    .push(r);
            }
        }
        per_terminal
            .into_values()
            .filter(|group| group.len() > 1)
            .flatten()
            .map(|r| {
                (
                    r.claude_session_id.clone(),
                    self.probe_transcript_exists(&r.claude_session_id, r.working_dir.as_deref()),
                )
            })
            .collect()
    }

    /// Record that THIS process bound `claude_session_id` to `bound_terminal`
    /// — the terminal the WRITE named, not the one the record ends up on. Call
    /// with the map lock held (lock order: map, then the set). A blank
    /// terminal (a row held for an account choice, or a re-record that reports
    /// none) is not a bind.
    fn note_bound(&self, claude_session_id: &str, bound_terminal: &str) {
        if bound_terminal.trim().is_empty() {
            return;
        }
        self.bound_this_process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(claude_session_id.to_string());
    }

    /// The liveness poll found `claude_session_id` alive on its OWN terminal
    /// id ([`PollTerminalMatch::Direct`]): this process has now seen the
    /// record bound, so it is never evicted as a prior-boot leftover
    /// ([`evictable_dead_occupant`]). The poll's `(page_id, title,
    /// working_dir)` fallback match must NOT call this — that match is some
    /// tab sharing the record's triple, not the record's terminal.
    pub fn note_matched_by_id(&self, claude_session_id: &str) {
        let _map = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on note_matched_by_id");
                return;
            }
        };
        self.bound_this_process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(claude_session_id.to_string());
    }

    /// The liveness poll's KeepAlive for one record: bump `last_seen_at`
    /// ([`Self::touch`]) and, ONLY when the record matched on its own terminal
    /// id ([`PollTerminalMatch::Direct`]), [`Self::note_matched_by_id`]. A
    /// `Fallback` match keeps the touch it always had and marks nothing, so a
    /// restored tab sharing the record's `(page_id, title, working_dir)` does
    /// not shield the record's dead pane from the eviction that converges it.
    pub fn note_poll_keep_alive(&self, claude_session_id: &str, matched: PollTerminalMatch) {
        self.touch(claude_session_id);
        if matched == PollTerminalMatch::Direct {
            self.note_matched_by_id(claude_session_id);
        }
    }

    /// Whether THIS process bound `claude_session_id` to a terminal or matched
    /// it by id — set by `record_open` and the successor open when the WRITE
    /// names a non-blank terminal, a re-key (the new id), `rebind_terminal`,
    /// and [`Self::note_matched_by_id`]. NOT by `touch` (the poll's triple
    /// fallback also touches), `mark_restore_pending`, an identity overlay or
    /// `restore_record_exact` (a rollback restores a record exactly as it
    /// was, prior-boot leftover or not). Read it with the map lock held when
    /// the answer gates a write.
    pub(crate) fn bound_by_this_process(&self, claude_session_id: &str) -> bool {
        self.bound_this_process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(claude_session_id)
    }

    /// Note that the frontend created `terminal_id` to run
    /// `claude_session_id` (the boot restore's or Resume-in-new-tab's new
    /// tab), before it types the resume. A later note for the same session
    /// replaces the earlier one. Blank ids are ignored.
    pub fn note_pane_created_for(&self, claude_session_id: &str, terminal_id: &str) {
        if claude_session_id.trim().is_empty() || terminal_id.trim().is_empty() {
            return;
        }
        self.created_panes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(claude_session_id.to_string(), terminal_id.to_string());
    }

    /// Whether `terminal_id` is the pane the frontend noted it created to run
    /// `claude_session_id` ([`Self::note_pane_created_for`]).
    pub fn pane_created_for(&self, claude_session_id: &str, terminal_id: &str) -> bool {
        self.created_panes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(claude_session_id)
            .is_some_and(|t| t == terminal_id)
    }

    /// Drop `claude_session_id`'s created-pane note — it is consumed by the
    /// first mark it vouched for — but only while it still names
    /// `terminal_id`, the tab that mark was on: a newer note for another tab,
    /// taken between the check and the mark, survives (review r15 A3). Checked
    /// and removed under one lock.
    pub fn forget_pane_created_for(&self, claude_session_id: &str, terminal_id: &str) {
        let mut m = self.created_panes.lock().unwrap_or_else(|p| p.into_inner());
        if m.get(claude_session_id).is_some_and(|t| t == terminal_id) {
            m.remove(claude_session_id);
        }
    }

    /// Keep only the created-pane notes whose tab `is_live` still answers
    /// for: the note of a tab that closed before its session's open landed is
    /// dropped by the next note. Returns how many were dropped.
    pub fn retain_created_panes(&self, is_live: impl Fn(&str) -> bool) -> usize {
        let mut m = self.created_panes.lock().unwrap_or_else(|p| p.into_inner());
        let before = m.len();
        m.retain(|_, terminal| is_live(terminal));
        before - m.len()
    }

    /// Mark `claude_session_id`'s OPEN record on `terminal_id` as that pane's
    /// donor (`pane_native_terminal`): the pane was spawned for this session,
    /// so the session's own spawn facts stand as the pane's. For a spawn that
    /// re-opens an EXISTING record on a pane it creates, which the ordinary
    /// open leaves unmarked; the callers go through
    /// `commands::terminal::mark_spawned_pane_native`, which logs a refusal.
    /// No-op (no write) unless the record is open on exactly that terminal;
    /// returns whether it is marked.
    pub fn mark_pane_native(&self, claude_session_id: &str, terminal_id: &str) -> bool {
        if terminal_id.trim().is_empty() {
            return false;
        }
        let marked = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on mark_pane_native");
                    return false;
                }
            };
            let Some(rec) = m.get_mut(claude_session_id) else {
                return false;
            };
            if rec.state != "open" || rec.terminal_id != terminal_id {
                return false;
            }
            if rec.pane_native_terminal.as_deref() == Some(terminal_id) {
                return true;
            }
            rec.pane_native_terminal = Some(terminal_id.to_string());
            let marked = rec.clone();
            self.persist(
                m,
                &[LifecycleDelta::Upsert {
                    rec: Box::new(marked.clone()),
                }],
            );
            marked
        };
        self.snapshot_change(std::iter::once(marked));
        true
    }

    /// Model "this record is a prior-boot leftover": tests open fixtures
    /// through `record_open`, which marks them bound by this process.
    #[cfg(test)]
    pub(crate) fn forget_bound_for_test(&self, claude_session_id: &str) {
        self.bound_this_process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(claude_session_id);
    }

    /// Move this store's boot line (see the `boot_ms` field) — tests model "a
    /// row this process wrote after it booted" with it.
    #[cfg(test)]
    pub(crate) fn set_boot_ms_for_test(&self, boot_ms: i64) {
        self.boot_ms.store(boot_ms, Ordering::Relaxed);
    }

    /// End `claude_session_id`'s run while its record stays open, as a boot
    /// restore's boundary leaves it.
    #[cfg(test)]
    pub(crate) fn end_run_for_test(&self, claude_session_id: &str) {
        let mut m = self.map.lock().unwrap();
        assert!(end_run_if_due(m.get_mut(claude_session_id).unwrap()));
    }

    /// Drop `closed` records closed > 24h ago and `open` records not seen
    /// for > 7d — EXCEPT any record whose terminal is still live.
    ///
    /// `live_terminal_ids` is the caller's current live-terminal view (the
    /// liveness poll's own `TerminalManager::list()` for this tick — the same
    /// source `classify` runs against, so prune and close-detection can never
    /// disagree about what "live" means). A closed row whose terminal still
    /// lives is the registry's only proof that terminal was ever recorded:
    /// deleting it on wall-clock retention while the terminal survives
    /// converts a "recorded then closed" terminal into an apparent "never
    /// recorded" one (measured live 2026-07: 234 of 255 live terminals looked
    /// never-recorded because their closed rows had been retention-pruned).
    /// The same gate covers the open-stale path: a not-seen-in-7d row whose
    /// terminal is still alive is a liveness-tracking gap to surface, not
    /// garbage to silently delete. Retention clocks start mattering only once
    /// the terminal itself is gone.
    ///
    /// The "recorded then closed" proof needs only the NEWEST closed row per
    /// live terminal, so only that row is exempt from retention; older closed
    /// rows under the same live terminal age out normally. Without this bound
    /// a long-lived terminal hosting many sequential claude runs would retain
    /// (and rewrite) every closed row for the primary's whole uptime.
    /// Atomic-writes only if something changed.
    pub fn prune(&self, now: i64, live_terminal_ids: &HashSet<String>) {
        // Run ledger: a stale OPEN record pruned here was never observed to
        // close. Its run ended at its last sighting, so the row is written as
        // closed then, owing that end, and is dropped below once the end is
        // queued.
        let mut ends: Vec<OwedEnd> = Vec::new();
        let mut ended_here: HashSet<String> = HashSet::new();
        {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on prune");
                    return;
                }
            };
            let mut deltas = Vec::new();
            for rec in m.values_mut() {
                let stale_open = rec.state != "closed"
                    && !live_terminal_ids.contains(&rec.terminal_id)
                    && now - rec.last_seen_at > OPEN_STALE_MS;
                if !stale_open {
                    continue;
                }
                begin_run_if_due(rec, &self.run_counter);
                if !end_run_if_due(rec) {
                    continue;
                }
                rec.state = "closed".to_string();
                rec.closed_at = Some(rec.last_seen_at);
                rec.close_reason = Some(PRUNED_STALE_OPEN_CLOSE_REASON.to_string());
                reap_restore_marker_on_close(rec);
                ends.extend(owe_end_of_closed(rec));
                ended_here.insert(rec.claude_session_id.clone());
                deltas.push(LifecycleDelta::Upsert {
                    rec: Box::new(rec.clone()),
                });
            }
            if !deltas.is_empty() {
                self.persist(m, &deltas);
            }
        }
        self.queue_ends(ends);
        {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on prune");
                    return;
                }
            };
            // Newest closed_at per live terminal — the one closed row per
            // terminal the liveness gate keeps unconditionally.
            let mut newest_closed: HashMap<&str, i64> = HashMap::new();
            for rec in m.values() {
                if rec.state == "closed" && live_terminal_ids.contains(&rec.terminal_id) {
                    if let Some(closed_at) = rec.closed_at {
                        let e = newest_closed
                            .entry(rec.terminal_id.as_str())
                            .or_insert(closed_at);
                        *e = (*e).max(closed_at);
                    }
                }
            }
            let newest_closed: HashMap<String, i64> = newest_closed
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
            let before = m.len();
            m.retain(|_, rec| {
                let terminal_live = live_terminal_ids.contains(&rec.terminal_id);
                // A non-closed record whose terminal is STILL LIVE is never
                // pruned — it must outlive its terminal, whatever its age.
                if terminal_live && rec.state != "closed" {
                    return true;
                }
                // Live terminal: its newest closed row is the recorded-then-closed
                // proof — exempt from retention. Older siblings age out normally.
                if terminal_live
                    && rec.closed_at.is_some()
                    && newest_closed.get(&rec.terminal_id) == rec.closed_at.as_ref()
                {
                    return true;
                }
                // It still owes an end: kept until that is queued, or until the
                // outbox has refused it for a month. An open row can, too, when
                // its run ended with an earlier runner.
                if !rec.run.owed_ends.is_empty() {
                    let since = rec.closed_at.unwrap_or(rec.last_seen_at);
                    let keep = now - since <= OWED_END_RETENTION_MS;
                    if !keep {
                        warn!(
                            claude_session_id = %rec.claude_session_id,
                            owed = rec.run.owed_ends.len(),
                            "session_lifecycle_store: row dropped with a run end that could never be queued"
                        );
                    }
                    return keep;
                }
                if rec.state == "closed" {
                    match rec.closed_at {
                        Some(closed_at) => {
                            !ended_here.contains(&rec.claude_session_id)
                                && now - closed_at <= CLOSED_RETENTION_MS
                        }
                        // Closed without a timestamp — keep (shouldn't happen).
                        None => true,
                    }
                } else {
                    now - rec.last_seen_at <= OPEN_STALE_MS
                }
            });
            // The bound-by-this-process marks follow the records: an id with
            // no record left (pruned here, or removed earlier) has nothing to
            // protect, and the set must not grow for the process's life.
            self.bound_this_process
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|id| m.contains_key(id));
            if m.len() == before {
                return; // nothing pruned — skip the write
            }
        }
        // A prune drops an unbounded number of rows and already scanned the
        // whole map, so it is O(N) by construction — fold straight into a fresh
        // snapshot rather than appending N `Remove` deltas. Runs on the slow
        // liveness poll, never on the spawn path.
        self.compact();
    }

    /// One-time boot repair for the P4 registry corruption (plan
    /// `2026-07-19-runner-session-restore-mass-strand-and-git-popup`, Phase 3):
    /// many CONFIRMED `open` rows accumulated onto a SINGLE reused `terminal_id`
    /// (a long-lived PTY hosting sequential `claude` runs, each prior run's
    /// exit-close never firing), so restore mapped N rows onto one terminal and
    /// they collapsed.
    ///
    /// For each group of `open` rows sharing a non-empty `terminal_id`, KEEP the
    /// newest live tenant — max `last_seen_at`, tie-broken by `opened_at` — and
    /// CLOSE the older ones with `close_reason = "superseded-terminal-reuse"`
    /// (the same reason `record_open`'s confirmed-reuse eviction stamps, so the
    /// boot repair and the ongoing invariant are indistinguishable in the
    /// registry). A terminal hosts ONE live session, so this collapses to the
    /// live tenant rather than fanning out synthetic ids — 53 of the 54 observed
    /// rows are DEAD prior runs and preserving them as distinct restorable rows
    /// would resurrect 53 phantoms.
    ///
    /// Idempotent: a healthy registry (≤1 open row per terminal) closes nothing.
    /// Returns the number of rows closed (INFO-logged by the boot caller — no
    /// silent cap).
    ///
    /// ## Why this stays BOOT-ONLY (resolved decision, session-identity
    /// disambiguation R1)
    ///
    /// It is called from [`crate::session::reconcile::run_at_boot`] and nowhere
    /// else, and a runtime/periodic second repair was considered and REJECTED.
    /// Two facts close it:
    ///
    ///  1. A post-boot collision is already OBSERVABLE without mutating
    ///     anything — the restore-health read path reports
    ///     `terminalIdsWithMultipleOpenRows`
    ///     (`install_effects_producer::RestoreHealthResponse`), which names
    ///     every terminal carrying more than one `open` row at the moment of
    ///     the probe.
    ///  2. The restore READ is already collision-immune: the
    ///     one-live-session-per-terminal dedupe inside
    ///     [`Self::restorable_records`] keeps the single most-authoritative open
    ///     row per `terminal_id` and drops the rest, using the same ranking key
    ///     this repair uses. So a collision that survives boot changes what
    ///     restore does: nothing.
    ///
    /// A runtime repair would therefore write to durable state — closing rows,
    /// reaping restore markers, appending WAL deltas, firing close observers —
    /// to fix something no reader reads wrong. That is strictly more failure
    /// modes (a race with `record_open`'s deliberate
    /// `(new_is_authoritative || new_is_confirmed)` supersede gate, which
    /// legitimately leaves an observed-unconfirmed row coexisting with the row
    /// it did not earn the right to evict) for zero capability gained. Observe
    /// it on the read path; repair it once, at boot, where the P4 corruption
    /// actually accumulates.
    pub fn repair_terminal_id_collisions(&self) -> usize {
        let now = Utc::now().timestamp_millis();
        // Pass 1, under the lock: snapshot the open rows that could collide.
        // The transcript probe (filesystem I/O) runs after the lock is released.
        let open_rows: Vec<TerminalSessionRecord> = match self.map.lock() {
            Ok(m) => m
                .values()
                .filter(|r| r.state == "open" && !r.terminal_id.trim().is_empty())
                .cloned()
                .collect(),
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on repair_terminal_id_collisions");
                return 0;
            }
        };
        let transcripts = self.probe_contested_rows(&open_rows);
        drop(open_rows);
        let (closed_recs, closed, run_ends) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on repair_terminal_id_collisions");
                    return 0;
                }
            };
            // Group the OPEN, UNFINISHED rows by their (non-empty) terminal_id:
            // the same contenders the restore read dedupes, which partitions
            // finished rows out first. A finished row must not close an
            // unfinished sibling the read may already be restoring.
            let mut by_terminal: HashMap<String, Vec<String>> = HashMap::new();
            for rec in m.values() {
                if rec.state == "open"
                    && rec.finished_at.is_none()
                    && !rec.terminal_id.trim().is_empty()
                {
                    by_terminal
                        .entry(rec.terminal_id.clone())
                        .or_default()
                        .push(rec.claude_session_id.clone());
                }
            }
            let mut closed = 0usize;
            let mut closed_recs: Vec<TerminalSessionRecord> = Vec::new();
            let mut run_ends: Vec<OwedEnd> = Vec::new();
            for (_terminal, ids) in by_terminal {
                if ids.len() < 2 {
                    continue; // no collision on this terminal
                }
                // Rank the colliding rows by restore authority: keep [0]
                // (the row most likely to BE the live session), close the rest.
                // A CONFIRMED row must always outrank an unconfirmed one: the
                // record_open invariant is that an unconfirmed row never evicts
                // a confirmed one, and a naive newest-`last_seen` sort would
                // violate it (a later zone-move / boot re-assert can give an
                // unconfirmed phantom a marginally newer `last_seen_at` than the
                // real confirmed session, so we'd keep the phantom and close
                // the real one). Same key, over the same contenders (unfinished
                // open rows bound to a terminal), as the read-time dedupe in
                // `restorable_records`, so the row kept here is the row the
                // read restores. A row held for an account choice is in
                // neither: the hold detached its terminal, so it never joins a
                // group here and is never closed as a reuse loser.
                //
                // The transcript term picks the winner but never closes a row
                // on its own: `probe_transcript_exists` has known false
                // negatives (a provider launched after a `cd`, a config dir the
                // index did not read), and this repair is destructive. So a
                // row is closed only when it ALSO loses to the winner on the
                // key without the term; a row only the probe ranks lower stays
                // open, and the read-time dedupe still restores the winner.
                let mut ranked = ids;
                let key_of = |id: &String, transcript: Option<bool>| {
                    m.get(id.as_str())
                        .map(|r| open_authority_key(r, transcript))
                        .unwrap_or((false, None, false, i64::MIN, i64::MIN))
                };
                let full_key =
                    |id: &String| key_of(id, transcripts.get(id.as_str()).copied().flatten());
                // The id breaks a full tie the way the read-time dedupe
                // does; `ids` came out of a `HashMap`, so its order must
                // never decide which live session is closed.
                ranked.sort_by(|a, b| full_key(b).cmp(&full_key(a)).then_with(|| b.cmp(a)));
                let winner_base = ranked.first().map(|w| (key_of(w, None), w.clone()));
                let ranked: Vec<String> = ranked
                    .into_iter()
                    .filter(|id| {
                        winner_base
                            .as_ref()
                            .is_some_and(|wb| (key_of(id, None), id.clone()) < *wb)
                    })
                    .collect();
                for id in ranked {
                    if let Some(rec) = m.get_mut(id.as_str()) {
                        // Boot repair is a close path too: count an uncounted
                        // confirmed run so its end reaches the run ledger.
                        begin_run_if_due(rec, &self.run_counter);
                        let end_due = end_run_if_due(rec);
                        rec.state = "closed".to_string();
                        rec.closed_at = Some(now);
                        rec.close_reason = Some(CLOSE_REASON_SUPERSEDED_TERMINAL_REUSE.to_string());
                        // A closed record's restore can never be retried — see
                        // `reap_restore_marker_on_close`.
                        reap_restore_marker_on_close(rec);
                        if end_due {
                            run_ends.extend(owe_end_of_closed(rec));
                        }
                        closed_recs.push(rec.clone());
                        closed += 1;
                    }
                }
            }
            if closed == 0 {
                return 0; // nothing collapsed — skip the write
            }
            (closed_recs, closed, run_ends)
        };
        // Boot-time bulk repair — one compaction rather than N deltas.
        self.compact();
        self.queue_ends(run_ends);
        self.snapshot_change(closed_recs);
        closed
    }

    /// Durably record one mutation as O(1) appended WAL lines.
    ///
    /// MUST be called while the caller still holds the `map` lock (the guard is
    /// taken by reference purely to make that a compile-time requirement) — see
    /// the `wal` field doc for why the ordering matters. Returns whether the WAL
    /// has grown past [`WAL_COMPACT_APPENDS`], which the caller folds into the
    /// snapshot AFTER releasing the map lock (see [`Self::persist`]).
    ///
    /// Best-effort exactly like the whole-map rewrite it replaces: a write
    /// failure is logged, not propagated — the in-memory map still reflects the
    /// mutation for this process. EVERY such failure sets
    /// [`WalWriter::dirty`], so the idle compaction still folds the map to disk
    /// rather than leaving the mutation dirty-but-uncounted.
    #[must_use = "a full WAL must be compacted once the map lock is released"]
    fn wal_append(
        &self,
        _guard: &std::sync::MutexGuard<'_, HashMap<String, TerminalSessionRecord>>,
        deltas: &[LifecycleDelta],
    ) -> bool {
        if deltas.is_empty() {
            return false;
        }
        let mut w = match self.wal.lock() {
            Ok(w) => w,
            Err(e) => {
                // A poisoned WAL lock is unrecoverable for BOTH the append and
                // the compaction that would rescue it, so there is no dirty flag
                // to usefully set here — the map stays authoritative in memory.
                warn!(error = %e, "session_lifecycle_store: WAL lock poisoned — mutation kept in memory only");
                return false;
            }
        };
        // One buffer, one `write_all`: a delta line must reach the file whole or
        // not at all as far as the OS is concerned, so a crash can only ever
        // truncate the tail (which `replay_wal` drops).
        let mut buf = Vec::with_capacity(deltas.len() * 512);
        for d in deltas {
            match serde_json::to_writer(&mut buf, d) {
                Ok(()) => buf.push(b'\n'),
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: WAL serialize failed — delta dropped");
                    w.dirty = true;
                    return false;
                }
            }
        }
        if w.file.is_none() {
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.wal_path)
            {
                Ok(f) => w.file = Some(f),
                Err(e) => {
                    warn!(
                        error = %e,
                        path = %self.wal_path.display(),
                        "session_lifecycle_store: WAL open failed — mutation kept in memory only"
                    );
                    w.dirty = true;
                    return false;
                }
            }
        }
        if w.file.is_none() {
            // Unreachable in practice (the block above either opened the file or
            // returned), but the dirty flag makes the impossible case honest
            // rather than silently uncounted.
            w.dirty = true;
            return false;
        }
        let file = w.file.as_mut().expect("WAL handle present (checked above)");
        if let Err(e) = file.write_all(&buf) {
            warn!(
                error = %e,
                path = %self.wal_path.display(),
                "session_lifecycle_store: WAL append failed — mutation kept in memory only"
            );
            // Drop the handle so the next append re-opens rather than keeping
            // writing through a broken descriptor.
            w.file = None;
            w.dirty = true;
            return false;
        }
        w.appends += deltas.len();
        w.appends >= WAL_COMPACT_APPENDS
    }

    /// Re-read this store's on-disk snapshot (+ WAL replay) and REPLACE the
    /// in-memory map with it. Returns the record count now held.
    ///
    /// THE DEFECT this exists for: the `seed-lifecycle-store` test seam writes
    /// the snapshot file directly, but a RUNNING runner holds the authoritative
    /// copy in memory and rewrites the whole file on its next persist. Any
    /// lifecycle write after the seed — a poll tick's `touch`, a close, a
    /// compaction — therefore silently overwrote the seeded rows with the
    /// pre-seed in-memory state, and the seam reported `success: true` while
    /// the seed had already been lost. Reloading closes the window: the running
    /// store adopts the seeded file as its own state, so the next persist
    /// writes the SEED back rather than clobbering it.
    ///
    /// Deliberately whole-map REPLACE, not merge: the seam's contract is
    /// clear-then-seed (the file it wrote is the complete intended store), and
    /// a merge would resurrect exactly the pre-seed rows the caller cleared.
    ///
    /// Takes `map` then `wal` (the store-wide lock order) so no append can
    /// straddle the swap, and truncates the WAL — its deltas describe the state
    /// that was just discarded, and replaying them over the reload would undo
    /// it on the next `open()`.
    pub fn reload_from_disk(&self) -> std::io::Result<usize> {
        let mut m = self
            .map
            .lock()
            .map_err(|_| std::io::Error::other("session lifecycle map lock poisoned"))?;
        let mut w = self
            .wal
            .lock()
            .map_err(|_| std::io::Error::other("session lifecycle WAL lock poisoned"))?;
        let (mut fresh, degraded, writable) = load_map(&self.path);
        self.load_degraded
            .store(DegradedLoad::encode(degraded), Ordering::Release);
        self.snapshot_writable.store(writable, Ordering::Release);
        let replay = replay_wal(&self.wal_path, &mut fresh);
        // Same rule as `open`: a held row is unbound. The rewrite below
        // persists it.
        detach_held_rows(&mut fresh, Utc::now().timestamp_millis());
        if replay.applied > 0 || replay.damaged {
            // The WAL on disk belongs to the state we are replacing. Fold what
            // it had into the reload (so a concurrent append is not lost) and
            // then rewrite both files from the reloaded map below.
            debug!(
                applied = replay.applied,
                damaged = replay.damaged,
                "session_lifecycle_store: reload folded a non-empty WAL"
            );
        }
        *m = fresh;
        // The process-scoped bound marks describe the map being replaced; the
        // reloaded records start unmarked (the donor mark lives on each
        // record and reloads with it).
        self.bound_this_process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        let count = m.len();
        if !writable {
            // The snapshot's read failed and could not be preserved: never
            // write over it, and keep the WAL — it is the only durable record
            // of the reloaded state.
            warn!(
                path = %self.path.display(),
                "session_lifecycle_store: reload skipped the snapshot rewrite — an unreadable snapshot could not be preserved"
            );
            return Ok(count);
        }
        if let Err(e) = write_map(&self.path, &m) {
            warn!(error = %e, "session_lifecycle_store: reload snapshot rewrite failed");
        }
        // Same ending as [`Self::compact`], and for the same reason: the WAL
        // handle is kept OPEN across appends, so truncating the file without
        // dropping it would leave the next append writing at the old offset —
        // NUL-padding the log into a torn line.
        w.file = None;
        w.dirty = false;
        match std::fs::File::create(&self.wal_path) {
            Ok(_) => w.appends = 0,
            Err(e) => warn!(
                error = %e,
                path = %self.wal_path.display(),
                "session_lifecycle_store: reload WAL truncate failed — replay may re-apply discarded deltas"
            ),
        }
        Ok(count)
    }

    /// Whether this store's snapshot is DEGRADED (see the `load_degraded`
    /// field): a load could not read it in full, now or in an earlier process
    /// whose marker is still on disk. While `true`, [`Self::get_checked`]
    /// answers an id the map does not hold UNKNOWN.
    pub fn is_load_degraded(&self) -> bool {
        self.degraded_load().is_some()
    }

    /// How this store's snapshot is DEGRADED, or `None` when it is not. A
    /// diagnostic read; [`Self::get_checked`] decides its answer under the
    /// map lock instead.
    pub fn degraded_load(&self) -> Option<DegradedLoad> {
        DegradedLoad::decode(self.load_degraded.load(Ordering::Acquire))
    }

    /// The MAINTENANCE action that ends a degraded state in a running store:
    /// remove the marker file ([`degraded_marker_path`]) and stop answering
    /// unheld ids UNKNOWN. Call it only once the preserved original
    /// (`<snapshot>.quarantine-<ms>`, beside the snapshot) has been inspected
    /// and whatever it held that matters has been restored or given up. A
    /// compaction or a restart never clears the state: either would launder a
    /// lost record into "unhosted". The only other ways the marker goes are by
    /// hand — deleting the file, which takes effect on the next open or
    /// [`Self::reload_from_disk`] — and the test-fixture clear seam
    /// (`clear_lifecycle_store_at` in `mcp/test_fixtures.rs`), which removes it
    /// with the snapshot and the WAL. No production route calls this yet.
    ///
    /// It does NOT re-enable snapshot writes that a failed preservation
    /// disabled; a reopen or [`Self::reload_from_disk`] re-decides that.
    pub fn clear_degraded_marker(&self) -> std::io::Result<()> {
        // Under the map lock, so a concurrent `reload_from_disk` (which
        // re-decides the state under the same lock) cannot interleave.
        let _map = self
            .map
            .lock()
            .map_err(|_| std::io::Error::other("session lifecycle map lock poisoned"))?;
        match std::fs::remove_file(degraded_marker_path(&self.path)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.load_degraded
            .store(DegradedLoad::encode(None), Ordering::Release);
        info!(
            path = %self.path.display(),
            "session_lifecycle_store: degraded marker cleared by maintenance"
        );
        Ok(())
    }

    /// Fold the WAL into the JSON snapshot and truncate it.
    ///
    /// Ordering is what makes this crash-safe: the snapshot is written and
    /// renamed into place FIRST, and only then is the WAL truncated. A crash in
    /// between replays deltas the snapshot already contains — idempotent — while
    /// the reverse order would lose them outright.
    ///
    /// Takes `map` then `wal` (the store-wide lock order), so no append can
    /// straddle the truncation.
    pub fn compact(&self) {
        let m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on compact");
                return;
            }
        };
        let mut w = match self.wal.lock() {
            Ok(w) => w,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: WAL lock poisoned on compact");
                return;
            }
        };
        if !self.snapshot_writable.load(Ordering::Acquire) {
            // A degraded load could not preserve the snapshot it failed to
            // read; rewriting it from the partial map would destroy what it
            // still holds. The WAL stays the durable record.
            debug!(
                path = %self.path.display(),
                "session_lifecycle_store: compaction skipped — the unreadable snapshot is unpreserved"
            );
            return;
        }
        if let Err(e) = write_map(&self.path, &m) {
            warn!(
                error = %e,
                path = %self.path.display(),
                "session_lifecycle_store: snapshot rewrite failed — WAL kept, nothing lost"
            );
            return; // keep the WAL: it is still the durable record
        }
        // Snapshot is on disk and renamed into place — the WAL is now redundant.
        // The rewrite serialized the WHOLE map, so it also captured any mutation
        // that failed to reach the WAL (see [`WalWriter::dirty`]).
        w.file = None;
        w.dirty = false;
        match std::fs::File::create(&self.wal_path) {
            Ok(_) => w.appends = 0,
            Err(e) => warn!(
                error = %e,
                path = %self.wal_path.display(),
                "session_lifecycle_store: WAL truncate failed — replay will re-apply committed deltas (idempotent)"
            ),
        }
    }

    /// Fold the WAL into the snapshot when there is anything to fold. Called
    /// from the liveness poll's heartbeat so an idle runner converges on a
    /// compact snapshot without any mutation ever paying an O(N) rewrite.
    ///
    /// "Anything to fold" is appended deltas OR a mutation that never reached
    /// the WAL at all ([`WalWriter::dirty`]) — gating on `appends` alone would
    /// silently drop the latter.
    fn compact_if_dirty(&self) {
        let dirty = matches!(self.wal.lock(), Ok(w) if w.appends > 0 || w.dirty);
        if dirty {
            self.compact();
        }
    }

    /// Durably record one mutation, compacting when the WAL has grown past its
    /// bound. Call with the map guard still held; it is consumed so the
    /// compaction (which re-takes the map lock) can only run after release.
    fn persist(
        &self,
        guard: std::sync::MutexGuard<'_, HashMap<String, TerminalSessionRecord>>,
        deltas: &[LifecycleDelta],
    ) {
        let full = self.wal_append(&guard, deltas);
        drop(guard);
        if full {
            self.compact();
        }
    }
}

/// A close that arrived while its session was held
/// ([`SessionLifecycleStore::hold_session_closes`]) — enough to replay it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldClose {
    pub claude_session_id: String,
    /// The terminal it named (or, for a terminal-less close, the one the row
    /// was bound to). Empty when neither was known.
    pub terminal_id: String,
    pub reason: String,
}

/// The close reason the frontend sends when the USER closes a tab
/// (`FrontendSessionCloseReason` in `sessionRecordArgs.ts`).
/// The same string as [`CLOSE_REASON_EXPLICIT`], by construction.
pub const USER_CLOSE_REASON: &str = CLOSE_REASON_EXPLICIT;

impl HeldClose {
    /// The user closed the pane — not a child exit, not a poll.
    pub fn is_user_close(&self) -> bool {
        self.reason == USER_CLOSE_REASON
    }
}

#[cfg(test)]
struct ReleaseHook(Box<dyn FnOnce(&SessionLifecycleStore) + Send>);

#[cfg(test)]
impl std::fmt::Debug for ReleaseHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReleaseHook")
    }
}

/// One [`SessionLifecycleStore::hold_session_closes`] entry.
#[derive(Debug, Clone)]
struct SessionHold {
    /// Per terminal, the close that arrived (an explicit close wins over any
    /// other reason).
    arrivals: HashMap<String, HeldClose>,
}

/// Typed outcome of [`SessionLifecycleStore::sync_zone`], serialized into
/// `CommandResponse.data` as `{updated, previousZone}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncZoneOutcome {
    /// A write happened: the record's `zone_index` moved.
    pub updated: bool,
    /// The zone the matching OPEN record carried at call time; `None` when no
    /// open record bound to the given terminal was found.
    pub previous_zone: Option<i32>,
}

/// Typed outcome of [`SessionLifecycleStore::record_close_checked`].
///
/// Serialized into `CommandResponse.data` (never into `message`): the outcome
/// is a fact a caller acts on, not prose a human reads, and an unresolvable
/// close must not be reported as a success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum CloseOutcome {
    /// The record named by the caller owned the caller's terminal (or the
    /// caller named no terminal) and was closed. The healthy path.
    #[serde(rename_all = "camelCase")]
    Closed { claude_session_id: String },
    /// The named record belongs to a DIFFERENT terminal. It was left open and
    /// the single open record owning the caller's terminal was closed instead.
    /// A `Redirected` in normal operation is itself a bug report.
    #[serde(rename_all = "camelCase")]
    Redirected {
        requested: String,
        closed: String,
        terminal_id: String,
    },
    /// As [`CloseOutcome::Redirected`], but the caller's terminal carried more
    /// than one open row. The winner is `open_authority_key`-ranked with a
    /// `claude_session_id` tiebreak so the choice is deterministic; every
    /// candidate is named so the invariant violation is observable.
    #[serde(rename_all = "camelCase")]
    RedirectedAmbiguous {
        requested: String,
        closed: String,
        terminal_id: String,
        candidates: Vec<String>,
    },
    /// The record for this very terminal is already `closed` — a benign repeat
    /// (explicit close then pty-exit close) or a `never-started` retirement of a
    /// provider-less shell. Nothing mutated; not a failure.
    #[serde(rename_all = "camelCase")]
    AlreadyClosed { claude_session_id: String },
    /// The named terminal's session had already MOVED to another PTY (an
    /// account-migration respawn) before this close arrived; the old pane is
    /// leaving, the session is not. Benign no-op — nothing mutated, no
    /// observer, the workdir nonce kept. See
    /// [`SessionLifecycleStore::mark_terminal_superseded`].
    ///
    /// Distinct from the `close_reason: "superseded"` that [`SessionLifecycleStore::record_open`]
    /// writes when another session binds a ROW's terminal — that closes a row;
    /// this retires a terminal and closes nothing.
    #[serde(rename_all = "camelCase")]
    TerminalSuperseded {
        requested: String,
        terminal_id: String,
    },
    /// The runner is shutting down and the close was a `pty-exit`: refused
    /// BEFORE the store was consulted, so no row was looked up — whatever state
    /// the named row had (normally `open`; possibly absent or already closed)
    /// is untouched. The PTY died because the runner is killing it, not
    /// because the session ended, and a row's state after a shutdown must not
    /// depend on whether the webview could still deliver this call. Nothing
    /// mutated, no observer fired; not a failure (`success: true` here means
    /// "not a failure", not "resolved to a record").
    #[serde(rename_all = "camelCase")]
    IgnoredDuringShutdown { claude_session_id: String },
    /// The named terminal is a respawned pane still being PROVEN alive
    /// ([`SessionLifecycleStore::hold_session_closes`]). Nothing mutated, no
    /// observer, the workdir nonce kept; the close is remembered and replayed
    /// by the respawn once it has decided who owns the row.
    #[serde(rename_all = "camelCase")]
    HeldInFlight {
        requested: String,
        terminal_id: String,
    },
    /// The named terminal was HANDED OFF — detached from its PTY holder by a
    /// handoff restart, its process still running for the next runner to
    /// adopt. Benign no-op: nothing mutated, no observer, the workdir nonce
    /// kept. See [`SessionLifecycleStore::mark_terminal_handed_off`].
    #[serde(rename_all = "camelCase")]
    TerminalHandedOff {
        requested: String,
        terminal_id: String,
    },
    /// Neither the requested `claude_session_id` nor the caller's terminal
    /// resolves to an open record. Nothing mutated, no observer fired.
    #[serde(rename_all = "camelCase")]
    NotFound {
        requested: String,
        terminal_id: Option<String>,
    },
}

/// Resolve WHICH record a close is actually about, under the map lock.
///
/// Returns `(target claude_session_id to close, typed outcome)`. A `None`
/// target means nothing is mutated. Pure over the map — every mutation, log and
/// side effect belongs to the caller.
fn resolve_close_target(
    m: &HashMap<String, TerminalSessionRecord>,
    claude_session_id: &str,
    expect_terminal_id: Option<&str>,
) -> (Option<String>, CloseOutcome) {
    let existing = m.get(claude_session_id);
    match (expect_terminal_id, existing) {
        // No terminal named — the pre-existing csid-only contract, unchanged.
        (None, Some(rec)) if rec.state == "open" => (
            Some(claude_session_id.to_string()),
            CloseOutcome::Closed {
                claude_session_id: claude_session_id.to_string(),
            },
        ),
        (None, Some(_)) => (
            None,
            CloseOutcome::AlreadyClosed {
                claude_session_id: claude_session_id.to_string(),
            },
        ),
        (None, None) => (
            None,
            CloseOutcome::NotFound {
                requested: claude_session_id.to_string(),
                terminal_id: None,
            },
        ),
        // The named record owns the caller's terminal — pair intact.
        (Some(t), Some(rec)) if rec.terminal_id == t && rec.state == "open" => (
            Some(claude_session_id.to_string()),
            CloseOutcome::Closed {
                claude_session_id: claude_session_id.to_string(),
            },
        ),
        (Some(t), Some(rec)) if rec.terminal_id == t => (
            None,
            CloseOutcome::AlreadyClosed {
                claude_session_id: claude_session_id.to_string(),
            },
        ),
        // Mismatch, or the requested id is unknown: the caller's TERMINAL is
        // the half of the key that is trustworthy here, so resolve from it.
        (Some(t), _) => {
            let mut candidates: Vec<&TerminalSessionRecord> = m
                .values()
                .filter(|r| r.state == "open" && r.terminal_id == t)
                .collect();
            // Deterministic order even when `open_authority_key` ties: the
            // HashMap's own iteration order must never decide which live
            // session dies.
            candidates.sort_by(|a, b| {
                open_authority_key(a, None)
                    .cmp(&open_authority_key(b, None))
                    .then_with(|| a.claude_session_id.cmp(&b.claude_session_id))
            });
            match candidates.len() {
                0 => (
                    None,
                    CloseOutcome::NotFound {
                        requested: claude_session_id.to_string(),
                        terminal_id: Some(t.to_string()),
                    },
                ),
                1 => {
                    let closed = candidates[0].claude_session_id.clone();
                    (
                        Some(closed.clone()),
                        CloseOutcome::Redirected {
                            requested: claude_session_id.to_string(),
                            closed,
                            terminal_id: t.to_string(),
                        },
                    )
                }
                _ => {
                    // Greatest authority key wins — the boot repair's
                    // comparator with no transcript probe (`None` ties), so
                    // the two agree whenever the SessionStart stamp or the
                    // older terms separate the rows; on a stamp tie only the
                    // repair and the restore read consult the probe.
                    let closed = candidates
                        .last()
                        .expect("len > 1")
                        .claude_session_id
                        .clone();
                    let names: Vec<String> = candidates
                        .iter()
                        .map(|r| r.claude_session_id.clone())
                        .collect();
                    (
                        Some(closed.clone()),
                        CloseOutcome::RedirectedAmbiguous {
                            requested: claude_session_id.to_string(),
                            closed,
                            terminal_id: t.to_string(),
                            candidates: names,
                        },
                    )
                }
            }
        }
    }
}

/// Restore-authority key for an `open` row on a contested terminal, greatest =
/// most likely to be the LIVE session. A CONFIRMED row (a provider hook proved
/// a real session ran) outranks any unconfirmed one regardless of timestamps;
/// among equal confirmation, the latest
/// [`TerminalSessionRecord::last_session_start_at`] wins (a row with one
/// outranks a row without); among equal stamps, a row whose transcript is NOT
/// known-absent outranks one whose probe answered `Some(false)`; then the
/// newest `last_seen_at`, then `opened_at`. Shared by the read-time dedupe
/// ([`dedupe_open_by_terminal`]) and the boot repair
/// ([`SessionLifecycleStore::repair_terminal_id_collisions`]) so both agree on
/// which colliding row to keep.
///
/// The hook stamp leads `last_seen_at` because the liveness poll touches every
/// open row on a pane whose provider is alive, so `last_seen_at` cannot tell
/// the session running there from the row it replaced, and `opened_at` is kept
/// across a re-open, so a resumed session can carry the OLDER one. Ranked on
/// those alone, a restart could close the session a pane was running and
/// restore the stale row beside it.
///
/// The transcript term ranks BELOW the stamp. It exists for an in-tab
/// `/resume` whose stamps do not separate the pane's startup row P (no
/// conversation) from the resumed row X (the conversation) - a lost hook, or
/// rows written before the stamp existed - where `last_seen_at` is whichever
/// row the liveness poll touched last, which let P win the restore and open a
/// blank tab (plan
/// `2026-11-27-in-tab-resume-leaves-the-tab-record-on-its-startup-id`,
/// Phase 2). It must not lead the stamp: a freshly started session may have
/// no transcript on disk yet, and the probe has known false negatives, so a
/// row probing `Some(false)` can be the live one; leading the stamp would let
/// it lose to a stale prior run on its own pane. Even below the stamp the term
/// only picks the winner: the boot repair never closes a row the term alone
/// ranks lower.
///
/// `transcript` is the row's PRECOMPUTED probe answer
/// ([`SessionLifecycleStore::probe_contested_rows`]); this function is pure and
/// never touches the filesystem, so it is safe inside a comparator and under the
/// `map` lock. The term is `!= Some(false)`, not `== Some(true)`: UNKNOWN
/// (`None` - no probe attached, no usable working dir) never demotes a row, so
/// it ties with a present transcript and the existing order decides. Pass
/// `None` where no probe has run (the close-redirect resolver): the term then
/// ties and the key is the stamp order.
///
/// Two limits of the stamp, both accepted. It is only as good as the hook: a
/// resume whose hook POST was lost keeps its older stamp and ranks below the
/// row it replaced until its next hook. And this is a pure function of the row,
/// so unlike [`SessionLifecycleStore::latest_open_on_terminal`] it has no
/// process-local order to survive a wall-clock step between two starts.
fn open_authority_key(
    rec: &TerminalSessionRecord,
    transcript: Option<bool>,
) -> (bool, Option<i64>, bool, i64, i64) {
    (
        rec.confirmed_at.is_some(),
        rec.last_session_start_at,
        transcript != Some(false),
        rec.last_seen_at,
        rec.opened_at,
    )
}

/// This process's boot instant for a freshly opened store: the shared
/// process-boot latch in production; `i64::MAX` under `cfg(test)`, so every
/// fixture row reads as the PRIOR life (the boot those fixtures model) unless a
/// test moves the line with [`SessionLifecycleStore::set_boot_ms_for_test`].
fn default_boot_ms() -> i64 {
    if cfg!(test) {
        i64::MAX
    } else {
        crate::session::session_ledger::process_boot_ms()
    }
}

/// The instants every restore-admission window is measured from (see
/// [`SessionLifecycleStore::restorable_records`]).
///
/// ## Why two
///
/// `prior` is the PRIOR process's LAST MOMENT OF LIFE: the max over every row
/// stamp (`last_seen_at`, `closed_at`) strictly EARLIER than this process's
/// boot, plus the prior shutdown marker on a clean boot. A row whose own stamp
/// predates the boot is judged against it — an `open` row against `prior`
/// exactly, a closed row against `prior_closed`, which on a crash boot also
/// takes the snapshot history's last heartbeat (see below).
///
/// The boot line is a WALL-CLOCK comparison: no monotonic stamp survives a
/// process restart, so rows carry `Utc::now()` millis. A wall-clock step
/// BACKWARDS inside this process (an NTP correction, a manual clock change)
/// stamps this process's own re-asserts BEFORE `boot_ms`, where they read as
/// prior-process rows and re-feed `prior` — the window a restore's own
/// activity is supposed to be unable to move. Nothing here detects it; the
/// exposure is one skew-sized window for the rest of the process's life.
///
/// It must exclude this process's own activity. A restore re-asserts the rows
/// it brings back (`record_open` stamps `last_seen_at = now`), so an anchor over
/// EVERY row moved with the restore itself: a second page restored 30 minutes
/// into a rebuild measured its own `pty-exit` cohort (stamped at shutdown)
/// against a re-assert 30 minutes later, restored nothing, and the ledger poll
/// dropped that cohort from the roster.
///
/// `live` is the anchor over every row, this process's included — the old
/// single anchor. A row stamped during THIS process's life is judged against
/// it, so a tab closed `pty-exit` an hour ago while the runner kept running is
/// stale, not restorable forever.
///
/// ## The marker and the heartbeat
///
/// `prior_marker_at` is the shutdown instant on a clean exit, but the crashed
/// process's OWN boot instant on a crash (see
/// [`crate::session::shutdown_marker`]), and an INTERMEDIATE boot during the
/// downtime rewrites it to its own later boot time — the 2026-07-19 anchor that
/// stranded 81 sessions. So it counts only on a CLEAN boot.
///
/// On a crash boot the rows alone can under-state the last moment of life: a
/// SPARSE registry whose newest row is a session the operator exited hours
/// before the crash would anchor at that exit and resurrect it. The snapshot
/// history's heartbeat ([`SnapshotHistory::prior_last_append_ms`], appended at
/// most ~5 minutes apart by the liveness poll, even for an empty registry)
/// bounds the anchor from below on a crash boot — for the CLOSED arms
/// (`pty-exit` / `poll-dead`) ONLY (`prior_closed`). It is a timestamp, never
/// session content — the history is still not read as a restore source.
///
/// It must not bound the `open` arm. The heartbeat is the history file's last
/// append by ANY process, so an intermediate short-lived boot during the
/// downtime (one that crashed or was killed before restoring anything) stamps
/// it with ITS liveness, not the cohort's: an open cohort last seen at T, an
/// intermediate boot heartbeating at T+1h46m, then a crash boot would measure
/// every open row against T+1h46m and strand the whole cohort — the shape of
/// the 2026-07-19 81-session stranding. Open rows are therefore anchored by
/// the prior process's row stamps (plus the clean-boot marker) alone
/// (`prior`): a whole cohort dying together self-anchors at its own instant.
/// The closed arms keep the heartbeat because an exit is a deliberate,
/// already-observed end — resurrecting a long-exited session is the worse
/// error there, and an intermediate boot can only make that arm stricter.
///
/// ## The observation epoch (open rows only)
///
/// An open row's `last_seen_at` advances only when a poll tick whose process
/// snapshot SUCCEEDED touches it — nothing else refreshes a live session. So
/// "stale relative to the anchor" is evidence of death only for the stretch
/// the poll could actually see. When snapshots fail, every stamp freezes
/// while later stamps (a spawn, the clean marker written before teardown)
/// still move `prior` — the 2026-10-27 force-exit stranded 64 of 65 open
/// sessions that way. The open arm is therefore bounded by the observation
/// epoch ([`crate::session::observation_epoch`]):
///
/// - a PRIOR-process row is measured against `min(prior, prior_observed)`
///   when the prior process left an epoch, else `prior` (the first boot after
///   the upgrade — logged once at boot). The epoch was latched before this
///   process wrote one, so nothing this process does moves it. A ghost stays
///   excluded: successful ticks ran after it went stale, so the epoch is past
///   it.
/// - a row written by THIS process is measured against
///   `min(live, current_observed)`, or `min(live, boot_ms)` when this process
///   has never observed successfully — if it never looked, nothing it wrote
///   is stale. This is what keeps the ledger roster (captured every poll tick)
///   from shedding a starved cohort while the process is still running.
///
/// `min` only ever moves the open anchor EARLIER, so the epoch can admit more
/// rows than `prior` alone, never fewer. The 2026-07-19 intermediate-boot
/// strand is untouched: a short-lived intermediate boot that never observed
/// writes no epoch, and one that did can only lower the bound.
///
/// ## The marker and the teardown (open rows only)
///
/// Both clean writers stamp the marker BEFORE the terminal teardown, so a
/// clean marker says a shutdown STARTED, not that it finished. An interrupted
/// teardown is the shape of the 2026-10-27 strand: a runner too loaded to
/// finish closing its terminals had also stopped touching its rows, and its
/// marker sat 38 minutes past every one of them. So the marker joins the open
/// anchor `prior` only when the store's attached
/// [`crate::session::shutdown_marker::BootClassification::teardown_complete`]
/// says the teardown finished, or when the prior process left an observation
/// epoch. With an epoch the open anchor is capped at it, so the marker can
/// lift the anchor no further than the last successful observation, and an
/// interrupted teardown does not weaken that evidence. Keeping the marker
/// there is also what keeps out a lone ghost that the poll observed dead.
/// With neither, an interrupted teardown's open rows are judged by their own
/// stamps alone. A lone ghost then self-anchors and restores, accepted
/// deliberately: a ghost pane can be closed, a dropped session cannot be
/// rebuilt. Teardown evidence that was never attached keeps the marker.
///
/// The closed arms (`prior_closed`) keep the clean marker whatever its
/// teardown bit. A close stamp is an observed end, not a poll touch, and the
/// marker instant is still a moment the prior process was alive.
///
/// ## Held rows
///
/// A row held for an account choice ([`awaiting_account_hold`] at the same
/// `now_ms` admission uses) feeds NO anchor: it is admitted by its hold, not by
/// recency, so nothing a hold does to the row can move the window its un-held
/// cohort is measured against. Only a LIVE hold is exempt: once the stamp has
/// expired the row is an ordinary open row again — it is judged by recency, so
/// its stamps feed the anchor like every other row's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RestoreAnchors {
    boot_ms: i64,
    /// Prior-process row stamps, plus the shutdown marker on a clean boot
    /// when the marker may anchor open rows (see "The marker and the
    /// teardown").
    prior: Option<i64>,
    /// Prior-process row stamps plus the clean-boot marker whatever its
    /// teardown bit, plus the snapshot-history heartbeat on a crash boot.
    prior_closed: Option<i64>,
    live: Option<i64>,
    /// The PRIOR process's observation epoch (before `boot_ms`), if it left one.
    prior_observed: Option<i64>,
    /// THIS process's last successful observation, if any.
    current_observed: Option<i64>,
}

impl RestoreAnchors {
    /// The anchor an `open` row last seen at `stamp` is measured against —
    /// bounded by the observation epoch (see "The observation epoch" above).
    fn for_open(&self, stamp: i64) -> Option<i64> {
        if stamp < self.boot_ms {
            self.prior
                .map(|p| self.prior_observed.map_or(p, |o| p.min(o)))
        } else {
            self.live
                .map(|l| l.min(self.current_observed.unwrap_or(self.boot_ms)))
        }
    }

    /// The anchor a `pty-exit` / `poll-dead` row closed at `stamp` is
    /// measured against.
    fn for_closed(&self, stamp: i64) -> Option<i64> {
        if stamp < self.boot_ms {
            self.prior_closed
        } else {
            self.live
        }
    }
}

fn restore_anchors<'a>(
    records: impl Iterator<Item = &'a TerminalSessionRecord> + Clone,
    prior_marker_at: Option<i64>,
    boot_was_clean: bool,
    marker_teardown_complete: Option<bool>,
    prior_heartbeat_ms: Option<i64>,
    observed: Observed,
    boot_ms: i64,
    now_ms: i64,
) -> RestoreAnchors {
    let stamps = records
        .filter(move |r| !awaiting_account_hold(r, now_ms))
        .flat_map(|r| [Some(r.last_seen_at), r.closed_at])
        .flatten();
    let clean_marker = prior_marker_at
        .filter(|_| boot_was_clean)
        .filter(|at| *at < boot_ms);
    // Like the marker, an epoch counts only when it predates this boot.
    let prior_observed = observed.prior.filter(|at| *at < boot_ms);
    // See "The marker and the teardown": the open anchor takes the marker
    // only when the teardown finished, or an epoch caps the anchor anyway.
    let open_marker = clean_marker
        .filter(|_| marker_teardown_complete.unwrap_or(true) || prior_observed.is_some());
    let crash_heartbeat = prior_heartbeat_ms
        .filter(|_| !boot_was_clean)
        .filter(|at| *at < boot_ms);
    let prior_rows = stamps.clone().filter(|at| *at < boot_ms).max();
    let prior = prior_rows.into_iter().chain(open_marker).max();
    let prior_closed = prior_rows
        .into_iter()
        .chain(clean_marker)
        .chain(crash_heartbeat)
        .max();
    let live = stamps.chain(prior_closed).max();
    RestoreAnchors {
        boot_ms,
        prior,
        prior_closed,
        live,
        prior_observed,
        current_observed: observed.current,
    }
}

/// Detach the terminal of every row [`awaiting_account_hold`] holds at
/// `now_ms`, so a store opened from disk keeps the rule that a held row is
/// unbound (see [`awaiting_account_hold`]). Returns how many rows changed.
fn detach_held_rows(map: &mut HashMap<String, TerminalSessionRecord>, now_ms: i64) -> usize {
    let mut detached = 0;
    for rec in map.values_mut() {
        if awaiting_account_hold(rec, now_ms) && !rec.terminal_id.is_empty() {
            rec.terminal_id.clear();
            detached += 1;
        }
    }
    detached
}

/// Is `r` an open row bound to `terminal_id`? A blank id names no terminal, so
/// it never resolves to an unbound row (a held one, or any uncorrelated row).
fn open_on_terminal(r: &TerminalSessionRecord, terminal_id: &str) -> bool {
    r.state == "open" && !terminal_id.trim().is_empty() && r.terminal_id == terminal_id
}

/// The confirmed gate of the terminal lookups that light up session-scoped
/// UI ([`SessionLifecycleStore::find_confirmed_open_by_terminal`] and
/// [`SessionLifecycleStore::confirmed_open_by_terminals`]): a provider hook or
/// a start-anchored bind proved a real session here.
fn is_confirmed(r: &TerminalSessionRecord) -> bool {
    r.confirmed_at.is_some()
}

/// Is `r` held open for an account choice at `now_ms`? An `open`, unfinished
/// row whose [`TerminalSessionRecord::awaiting_account_since`] is no more than
/// the open-row prune age ([`OPEN_STALE_MS`]) old. The ONE predicate behind the
/// poll's hold ([`SessionLifecycleStore::poll_hold_awaiting_account`]), the
/// re-mark rule and the terminal detach
/// ([`SessionLifecycleStore::mark_awaiting_account`], [`detach_held_rows`]),
/// restore/roster admission ([`restore_admissible`]) and the anchor exclusion
/// ([`restore_anchors`]).
///
/// A held row has no pane by design, so it holds no terminal: the hold
/// detaches `terminal_id` (blank = unbound, as for any uncorrelated row) and
/// only a bind ends it ([`SessionLifecycleStore::record_open`],
/// [`SessionLifecycleStore::rebind_terminal`]). That one rule keeps it out of
/// every terminal contest — the restore dedupe, the boot collision repair,
/// `record_open`'s supersede arms, the poll's direct match and the frontend's
/// reconnect — without an exemption in any of them.
fn awaiting_account_hold(r: &TerminalSessionRecord, now_ms: i64) -> bool {
    r.state == "open"
        && r.finished_at.is_none()
        && r.awaiting_account_since
            .is_some_and(|since| now_ms - since <= OPEN_STALE_MS)
}

/// Was `r` held UNJUDGED by the prior process's liveness poll — a row of that
/// process's boot-latched restorable set still waiting for its page's restore
/// on the poll's last successful tick
/// ([`crate::session::observation_epoch::ObservationEpoch::prior_held_unjudged`])?
/// Such a row is admitted by that hold, like [`awaiting_account_hold`]: the
/// prior process admitted it at its boot and never looked at it again, so its
/// observation epoch is no evidence against it (plan
/// `2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-restore-set`,
/// Phase 4). It feeds no anchor, and the hold lasts while the row stays open,
/// unfinished and untouched since before this boot, up to the open-row prune
/// age ([`OPEN_STALE_MS`]) after its own stamp.
fn awaiting_prior_boot_restore(
    r: &TerminalSessionRecord,
    prior_held: &HashSet<&str>,
    boot_ms: i64,
    now_ms: i64,
) -> bool {
    r.state == "open"
        && r.finished_at.is_none()
        && r.last_seen_at < boot_ms
        && now_ms - r.last_seen_at <= OPEN_STALE_MS
        && prior_held.contains(r.claude_session_id.as_str())
}

/// Will the frontend's boot restore leave `r` `needs-account` because no
/// account can be named from evidence? Mirrors `classifyRestoreAction`'s gates
/// (`useTerminalInitialization.ts`) and the evidence half of
/// `resolveRestoreAccount` — NOT the whole frontend decision: the frontend
/// also refuses a resolvable dir that is shell-unsafe or may be an unreadable
/// default home, so this predicate is NARROWER by exactly those rows (the
/// frontend marks them itself when their page opens). The mirrored gates:
///
/// 1. the id is a valid session id (else `skip-invalid`);
/// 2. origin `authoritative` or `observed` (else `terminal-only`);
/// 3. confirmed (else `terminal-only` — a phantom shell);
/// 4. the transcript is not probed ABSENT — a missing/blank `working_dir` is
///    unprobed, which never downgrades (`transcriptExists !== false`);
/// 5. the provider resolves to the Claude adapter with a `full` restore tier
///    ([`adapter_for`], the twin of `providerDescriptorFor`, which falls back
///    to Claude for an unknown provider exactly as this does);
/// 6. the account cannot be named from evidence: `resolveRestoreAccount`'s
///    recorded-dir-then-unique-holder order
///    ([`crate::session::session_ledger::resolve_config_dir`]), where an
///    unprobed holder set is unknown.
fn boot_restore_needs_account(r: &TerminalSessionRecord, probe: &dyn TranscriptProbe) -> bool {
    use crate::session::provider_adapter::RestoreTier;
    if !crate::session::session_id::is_valid_session_id(&r.claude_session_id) {
        return false;
    }
    if !matches!(r.origin.as_deref(), Some("authoritative" | "observed")) {
        return false;
    }
    if r.confirmed_at.is_none() {
        return false;
    }
    let working_dir = r.working_dir.as_deref().filter(|d| !d.trim().is_empty());
    if working_dir.is_some_and(|wd| !probe.transcript_exists(&r.claude_session_id, Some(wd))) {
        return false;
    }
    // A provider with no profile is never full (plan
    // 2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy).
    let Some(profile) = qontinui_runner_lib::cli_profile::profile_for(&r.provider) else {
        return false;
    };
    if profile.id != DEFAULT_PROVIDER
        || RestoreTier::from(profile.restore_tier) != RestoreTier::Full
    {
        return false;
    }
    let has_recorded = r
        .config_dir
        .as_deref()
        .is_some_and(|d| !d.trim().is_empty());
    let holders = if has_recorded {
        None
    } else {
        working_dir.and_then(|wd| probe.transcript_config_dirs(&r.claude_session_id, Some(wd)))
    };
    crate::session::session_ledger::resolve_config_dir(r.config_dir.as_deref(), holders.as_deref())
        .is_none()
}

/// The LIVENESS half of restore admission — *was this session alive at the
/// last moment of life?* — with the finished (work-axis) filter deliberately
/// NOT applied, so the ledger roster and the restore set share one predicate.
///
/// Every arm is measured against the anchor for the row's own stamp
/// ([`RestoreAnchors`]), never wall-clock now, so the length of the downtime
/// never matters:
///
/// - `open`: `anchor - last_seen_at <= RESTORABLE_OPEN_ANCHOR_GRACE_MS`, the
///   anchor bounded by the observation epoch ([`RestoreAnchors::for_open`]);
/// - closed `pty-exit`: `anchor - closed_at <= RESTORABLE_PTY_EXIT_MS` — a
///   graceful stop stamps every PTY at the shutdown instant, which on a clean
///   boot IS the prior anchor, so a rebuild of any length restores them while a
///   close long before shutdown stays excluded;
/// - closed `poll-dead`: `anchor - closed_at <= RESTORABLE_POLL_DEAD_MS`;
/// - closed `launch-failed`: `anchor - closed_at <= RESTORABLE_LAUNCH_FAILED_MS`;
/// - every other close reason (explicit user close, the poll's `no-terminal`
///   orphan close): never.
///
/// A row held for an account choice ([`awaiting_account_hold`] at `now_ms`)
/// is admitted by its hold rather than its recency: it was a restore
/// candidate when it was held, and it stays one until the operator answers or
/// the hold expires — at most the open-row prune age ([`OPEN_STALE_MS`]) after
/// its stamp. The exemption from the recency arms lasts only that long: an
/// expired stamp falls through to the recency arm like any other open row.
/// The prior poll's unjudged holds ([`awaiting_prior_boot_restore`]) are
/// admitted the same way, by the caller, before this predicate runs.
fn restore_admissible(r: &TerminalSessionRecord, anchors: &RestoreAnchors, now_ms: i64) -> bool {
    if awaiting_account_hold(r, now_ms) {
        return true;
    }
    if r.state == "open" {
        return match anchors.for_open(r.last_seen_at) {
            Some(anchor) => anchor - r.last_seen_at <= RESTORABLE_OPEN_ANCHOR_GRACE_MS,
            // Unreachable: every open row not held at `now_ms` feeds its own
            // last_seen_at into this anchor (`restore_anchors` excludes
            // exactly the rows `awaiting_account_hold` holds at the same
            // `now_ms`, and those returned above). An expired stamp is not a
            // hold, so it no longer reaches here. Admit defensively.
            None => true,
        };
    }
    if r.state == "closed" {
        let grace = match r.close_reason.as_deref() {
            Some("pty-exit") => RESTORABLE_PTY_EXIT_MS,
            Some("poll-dead") => RESTORABLE_POLL_DEAD_MS,
            Some(crate::terminal::launch_failure::LAUNCH_FAILED) => RESTORABLE_LAUNCH_FAILED_MS,
            _ => return false,
        };
        return match r.closed_at {
            Some(closed_at) => anchors
                .for_closed(closed_at)
                .is_some_and(|anchor| anchor - closed_at <= grace),
            None => false,
        };
    }
    false
}

/// Collapse admitted `open` rows that share a non-empty `terminal_id` down to
/// the single most-authoritative one (see [`open_authority_key`]). A PTY hosts
/// at most one live session, so the restore read must never return N open rows
/// for one terminal (P4 collision) — that would collapse them onto one terminal
/// at restore. This is the read-side guard that makes the restore immune to a
/// registry collision REGARDLESS of whether the persistent boot repair has run
/// yet (it is spawn-delayed and can race the frontend's on-mount read). Closed
/// rows and open rows with an empty `terminal_id` pass through untouched and
/// never win a terminal; input order is otherwise preserved. A row held for an
/// account choice is one of the latter: holding it detaches its terminal
/// ([`SessionLifecycleStore::mark_awaiting_account`]), so it is kept in the set
/// without contesting one.
///
/// `transcripts` maps session id -> the row's precomputed transcript probe
/// ([`SessionLifecycleStore::probe_contested_rows`]); a row absent from it reads
/// UNKNOWN. This function stays pure: the probe is filesystem I/O and must run
/// outside any lock, never in here.
fn dedupe_open_by_terminal(
    records: Vec<TerminalSessionRecord>,
    transcripts: &HashMap<String, Option<bool>>,
) -> Vec<TerminalSessionRecord> {
    let key = |r: &TerminalSessionRecord| {
        open_authority_key(
            r,
            transcripts
                .get(r.claude_session_id.as_str())
                .copied()
                .flatten(),
        )
    };
    let contests =
        |r: &TerminalSessionRecord| r.state == "open" && !r.terminal_id.trim().is_empty();
    // Winner id per contested terminal_id.
    let mut winner: HashMap<&str, &TerminalSessionRecord> = HashMap::new();
    for r in &records {
        if !contests(r) {
            continue;
        }
        winner
            .entry(r.terminal_id.as_str())
            .and_modify(|best| {
                // The id breaks a full tie the way the boot repair does, so
                // over the same contenders the two keep the same row.
                if (key(r), &r.claude_session_id) > (key(best), &best.claude_session_id) {
                    *best = r;
                }
            })
            .or_insert(r);
    }
    records
        .iter()
        .filter(|r| {
            if !contests(r) {
                return true; // closed / unbound rows always pass
            }
            // Keep only the winning open row for this terminal.
            winner
                .get(r.terminal_id.as_str())
                .is_some_and(|best| best.claude_session_id == r.claude_session_id)
        })
        .cloned()
        .collect()
}

/// Load the JSON snapshot at `path`, and say whether the load was DEGRADED:
/// `true` when the file exists but could not be read in full — the read
/// failed, the file is not a JSON object, or at least one malformed row was
/// dropped — and also whenever an earlier degraded load's MARKER is still on
/// disk ([`degraded_marker_path`]), since the snapshot may since have been
/// rewritten from that load's partial map. An absent file with no marker is a
/// fresh install, not a degraded load.
///
/// Every degraded load PRESERVES the original before anything can overwrite
/// it ([`quarantine_degraded_snapshot`]). The third value says whether the
/// snapshot may be written: `false` only when that preservation failed.
fn load_map(
    path: &Path,
) -> (
    HashMap<String, TerminalSessionRecord>,
    Option<DegradedLoad>,
    bool,
) {
    let marked = degraded_marker_path(path).exists();
    let earlier = marked.then_some(DegradedLoad::FromEarlierLoad);
    if !path.exists() {
        if marked {
            report_still_degraded(path);
        }
        return (HashMap::new(), earlier, true);
    }
    let read = std::fs::read(path);
    #[cfg(test)]
    let read = match FORCE_READ_ERROR_FOR_TEST.with(|f| f.get()) {
        Some(kind) => Err(std::io::Error::new(kind, "test seam: forced read error")),
        None => read,
    };
    let bytes = match read {
        Ok(b) => b,
        Err(e) => {
            warn!(error = %e, "session_lifecycle_store: read failed — starting empty");
            let writable =
                quarantine_degraded_snapshot(path, Original::Unreadable(e.kind()), "read failed");
            return (HashMap::new(), Some(preservation(writable)), writable);
        }
    };
    // Two-stage parse so ONE malformed record can't discard the whole store.
    // A real boot loads a registry that may hold a row written by an older /
    // newer schema or a partially-corrupted entry; the original
    // `from_slice::<HashMap<_, Record>>` failed the entire deserialize on the
    // first bad value, silently wiping every restorable on-screen session.
    // Instead: parse to a generic `HashMap<String, Value>` (only the top-level
    // object shape must be intact), then `from_value` each entry individually,
    // KEEPING the good rows and warn+dropping the bad ones.
    let raw: HashMap<String, serde_json::Value> = match serde_json::from_slice(&bytes) {
        Ok(raw) => raw,
        Err(e) => {
            // The file isn't even a JSON object map — unrecoverable; start empty.
            warn!(
                error = %e,
                path = %path.display(),
                "session_lifecycle_store: corrupt map file (not a JSON object) — starting empty"
            );
            let writable =
                quarantine_degraded_snapshot(path, Original::Read(&bytes), "not a JSON object");
            return (HashMap::new(), Some(preservation(writable)), writable);
        }
    };

    let mut map = HashMap::with_capacity(raw.len());
    let mut dropped: Vec<(String, serde_json::Value)> = Vec::new();
    for (key, value) in raw {
        match serde_json::from_value::<TerminalSessionRecord>(value.clone()) {
            Ok(mut rec) => {
                // Migrate legacy `bind_origin` values to the current vocabulary
                // at load (`pinned`→`authoritative`, `guessed`→`reconciled`).
                // The field-name read is handled by `alias = "bindOrigin"`; this
                // maps the VALUES, which also changed.
                rec.origin = normalize_origin(rec.origin);
                map.insert(key, rec);
            }
            Err(e) => {
                warn!(
                    error = %e,
                    key = %key,
                    path = %path.display(),
                    "session_lifecycle_store: malformed record — dropped, keeping the rest"
                );
                dropped.push((key, value));
            }
        }
    }

    let dropped_any = !dropped.is_empty();
    let mut writable = true;
    if dropped_any {
        writable = quarantine_degraded_snapshot(
            path,
            Original::Read(&bytes),
            "malformed record(s) dropped",
        );
        warn!(
            dropped = dropped.len(),
            kept = map.len(),
            path = %path.display(),
            "session_lifecycle_store: dropped malformed record(s); preserved the valid rows"
        );
        // Best-effort `.corrupt` side-car with the raw dropped entries so the
        // dropped data is inspectable after the fact. Never fails the load.
        let sidecar: HashMap<String, serde_json::Value> = dropped.into_iter().collect();
        let sidecar_path = path.with_extension("json.corrupt");
        match serde_json::to_vec_pretty(&sidecar) {
            Ok(side_bytes) => {
                if let Err(e) = std::fs::write(&sidecar_path, &side_bytes) {
                    warn!(
                        error = %e,
                        path = %sidecar_path.display(),
                        "session_lifecycle_store: failed to write .corrupt side-car for dropped records"
                    );
                }
            }
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: failed to serialize dropped records side-car");
            }
        }
    }

    if marked && !dropped_any {
        report_still_degraded(path);
    }
    let state = if dropped_any {
        Some(preservation(writable))
    } else {
        earlier
    };
    (map, state, writable)
}

/// The degraded state a load that could not read the snapshot in full is in,
/// from whether [`quarantine_degraded_snapshot`] preserved the original.
fn preservation(preserved: bool) -> DegradedLoad {
    if preserved {
        DegradedLoad::Quarantined
    } else {
        DegradedLoad::OnlyCopy
    }
}

/// The once-per-load ERROR for a snapshot that reads cleanly now but whose
/// marker an earlier degraded load left: the state persists until
/// maintenance clears it, and the operator needs the paths to do so.
fn report_still_degraded(path: &Path) {
    error!(
        marker = %degraded_marker_path(path).display(),
        snapshot = %path.display(),
        "session_lifecycle_store: snapshot is still DEGRADED from an earlier load — sessions it does not hold read UNKNOWN. A `.quarantine-<ms>` sibling of the snapshot holds what that load preserved, if anything; that load's log line says which. To end the state by hand: delete the marker; it takes effect on the next open or reload"
    );
}

/// The marker file that keeps a degraded snapshot degraded across a
/// compaction and a restart: `<snapshot>` with the extension `json.degraded`.
/// Removed by [`SessionLifecycleStore::clear_degraded_marker`], by the
/// test-fixture clear seam (`clear_lifecycle_store_at` in
/// `mcp/test_fixtures.rs`), or by hand — nothing else.
pub(crate) fn degraded_marker_path(path: &Path) -> PathBuf {
    path.with_extension("json.degraded")
}

/// What a degraded load had of the original snapshot.
enum Original<'a> {
    /// The bytes it read (a file that is not a JSON object, or one with a
    /// malformed row).
    Read(&'a [u8]),
    /// Nothing: the read failed with this kind.
    Unreadable(std::io::ErrorKind),
}

#[cfg(test)]
thread_local! {
    /// Test seam: make the quarantine step fail AFTER the marker is written,
    /// on this thread only.
    pub(crate) static FAIL_QUARANTINE_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test seam: make the snapshot read fail with this kind, on this thread
    /// only.
    static FORCE_READ_ERROR_FOR_TEST: std::cell::Cell<Option<std::io::ErrorKind>> =
        const { std::cell::Cell::new(None) };
    /// Test seam: make [`copy_synced`] fail AFTER it created the destination
    /// (and wrote part of it), on this thread only.
    static FAIL_COPY_AFTER_CREATE_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Write `bytes` to `path` and fsync the file. `create_new` refuses an
/// existing file (`AlreadyExists`) instead of replacing it.
fn write_synced(path: &Path, bytes: &[u8], create_new: bool) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    if create_new {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(true);
    }
    let mut f = opts.open(path)?;
    let written = f.write_all(bytes).and_then(|()| f.sync_all());
    if let Err(e) = written {
        if create_new {
            // This call created the file: a half-written one must not be
            // left behind under its name.
            drop(f);
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(rm) if rm.kind() == std::io::ErrorKind::NotFound => {}
                Err(rm) => warn!(
                    error = %rm,
                    path = %path.display(),
                    "session_lifecycle_store: failed to remove a partially written file"
                ),
            }
        }
        return Err(e);
    }
    Ok(())
}

/// fsync an EXISTING file. A write handle first: on Windows `sync_all` is
/// `FlushFileBuffers`, which requires write access, so a read-only handle
/// always fails there. Only on Unix, where `fsync` works on a read-only
/// descriptor, does a `PermissionDenied` open fall back to one, so a
/// read-only file (mode 0444, another owner) can still be made durable. On
/// Windows any failure is an `Err`.
fn fsync_existing(p: &Path) -> std::io::Result<()> {
    match std::fs::OpenOptions::new().write(true).open(p) {
        Ok(f) => f.sync_all(),
        #[cfg(unix)]
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            std::fs::File::open(p)?.sync_all()
        }
        Err(e) => Err(e),
    }
}

/// fsync the directory holding `path`, so the names created in it (the marker,
/// the quarantine copy) are durable before anything is published after them.
/// Not done off Unix.
fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        std::fs::File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Why [`copy_synced`] did not preserve the file.
enum CopyFailure {
    /// The destination already existed (`create_new`): nothing was written
    /// and nothing is removed.
    Collision(std::io::Error),
    /// The copy itself failed; any partial file THIS call created is gone.
    Copy(std::io::Error),
}

/// Copy `src` to a NEW file `dst` and fsync it. The destination is created
/// with `create_new`, so an existing file is never touched; a copy that fails
/// after creating it removes the partial file it created (a partial
/// "preserved original" is worse than none), and only that one.
fn copy_synced(src: &Path, dst: &Path) -> Result<(), CopyFailure> {
    let mut from = std::fs::File::open(src).map_err(CopyFailure::Copy)?;
    let mut to = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(CopyFailure::Collision(e))
        }
        Err(e) => return Err(CopyFailure::Copy(e)),
    };
    let copied = (|| -> std::io::Result<()> {
        #[cfg(test)]
        if FAIL_COPY_AFTER_CREATE_FOR_TEST.with(|f| f.get()) {
            to.write_all(b"partial")?;
            return Err(std::io::Error::other("test seam: copy failed after create"));
        }
        std::io::copy(&mut from, &mut to)?;
        to.sync_all()
    })();
    if let Err(e) = copied {
        drop(to);
        match std::fs::remove_file(dst) {
            Ok(()) => {}
            Err(rm) if rm.kind() == std::io::ErrorKind::NotFound => {}
            Err(rm) => warn!(
                error = %rm,
                path = %dst.display(),
                "session_lifecycle_store: failed to remove a partial quarantine copy"
            ),
        }
        return Err(CopyFailure::Copy(e));
    }
    Ok(())
}

/// An earlier quarantine copy of `path` holding exactly `bytes`, if any — a
/// repeat of the same degraded load preserves nothing new.
fn existing_quarantine_with(path: &Path, bytes: &[u8]) -> Option<PathBuf> {
    let prefix = format!("{}.quarantine-", path.file_name()?.to_string_lossy());
    let parent = path.parent()?;
    std::fs::read_dir(parent)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
        })
        .find(|p| std::fs::read(p).is_ok_and(|b| b == bytes))
}

/// Make a degraded load durable, and preserve the snapshot it could not read
/// in full, BEFORE any compaction can rewrite it from the partial map
/// (`write_map`'s fsynced rename is what would publish that partial map):
///
/// 1. write the marker ([`degraded_marker_path`]) with `create_new` and fsync
///    it — first, so a crash after the original is moved aside still reopens
///    degraded. An existing marker is KEPT, so the first degradation's reason
///    and time survive a repeat;
/// 2. preserve the original as `<snapshot>.quarantine-<ms>`, fsynced: the
///    bytes this load read (skipped when an earlier quarantine already holds
///    exactly those bytes and can be fsynced), else a copy ([`copy_synced`]),
///    else — only for a file this process
///    may not read (`PermissionDenied`) or a directory (`IsADirectory`) — a
///    rename, which needs no read. Any other read error leaves the file where
///    it is, unpreserved;
/// 3. on Unix, fsync the directory, so both NAMES are durable.
///
/// Returns whether the snapshot may now be written. `false` when any step,
/// any fsync included, failed: then the original is the only copy of what the
/// load lost, and the store must not write over it
/// ([`SessionLifecycleStore::compact`]).
fn quarantine_degraded_snapshot(path: &Path, original: Original<'_>, reason: &str) -> bool {
    let now = Utc::now().timestamp_millis();
    let marker = degraded_marker_path(path);
    let marker_body = format!("{{\"reason\":{reason:?},\"degraded_at_ms\":{now}}}\n");
    match write_synced(&marker, marker_body.as_bytes(), true) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && marker.is_file() => {}
        Err(e) => {
            error!(
                error = %e,
                reason,
                marker = %marker.display(),
                snapshot = %path.display(),
                "session_lifecycle_store: snapshot DEGRADED and UNPRESERVED (the marker could not be written) — the snapshot is the ONLY copy of the lost rows: do not modify or delete it; the store will not rewrite it"
            );
            return false;
        }
    }
    let quarantine = path.with_extension(format!("json.quarantine-{now}"));
    let preserved = (|| -> std::io::Result<PathBuf> {
        #[cfg(test)]
        if FAIL_QUARANTINE_FOR_TEST.with(|f| f.get()) {
            return Err(std::io::Error::other(
                "test seam: quarantine forced to fail",
            ));
        }
        match original {
            Original::Read(b) => {
                // An earlier copy holding exactly these bytes is relied on only
                // once IT is durable ([`fsync_existing`]). On Unix a read-only
                // quarantine (mode 0444, another owner) is fsynced through a
                // read-only handle and still counts. Wherever the fsync fails,
                // a fresh copy is written instead of giving up.
                let durable_same =
                    existing_quarantine_with(path, b).filter(|same| fsync_existing(same).is_ok());
                if let Some(same) = durable_same {
                    sync_parent_dir(path)?;
                    return Ok(same);
                }
                write_synced(&quarantine, b, true)?;
            }
            Original::Unreadable(kind) => match copy_synced(path, &quarantine) {
                Ok(()) => {}
                // The quarantine name was already taken: nothing of ours is
                // there, and preservation failed — as on the write path.
                Err(CopyFailure::Collision(e)) => return Err(e),
                Err(CopyFailure::Copy(copy_err)) => {
                    if matches!(
                        kind,
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::IsADirectory
                    ) {
                        std::fs::rename(path, &quarantine)?;
                        // The rename moved the original: nothing is left at
                        // `path`, so an `Err` here would tell the operator the
                        // snapshot "is the only copy" at a path that no longer
                        // exists. The rows sit under one of the two names
                        // whatever a crash does to the un-fsynced rename, so it
                        // is preserved; say the directory fsync failed instead.
                        if let Err(e) = sync_parent_dir(path) {
                            warn!(
                                error = %e,
                                quarantine = %quarantine.display(),
                                "session_lifecycle_store: quarantine renamed into place but its directory fsync failed; the original's bytes are under the quarantine name (or, after a crash, still under the snapshot name)"
                            );
                        }
                        return Ok(quarantine.clone());
                    } else {
                        return Err(copy_err);
                    }
                }
            },
        }
        sync_parent_dir(path)?;
        Ok(quarantine.clone())
    })();
    match preserved {
        Ok(kept) => {
            error!(
                reason,
                marker = %marker.display(),
                quarantine = %kept.display(),
                snapshot = %path.display(),
                "session_lifecycle_store: snapshot DEGRADED — original preserved; sessions it does not hold read UNKNOWN. To end the state by hand once the quarantine is dealt with: delete the marker; it takes effect on the next open or reload"
            );
            true
        }
        Err(e) => {
            error!(
                error = %e,
                reason,
                marker = %marker.display(),
                snapshot = %path.display(),
                "session_lifecycle_store: snapshot DEGRADED and UNPRESERVED — the snapshot is the ONLY copy of the lost rows: do not modify or delete it; the store will not rewrite it"
            );
            false
        }
    }
}

fn write_map(path: &Path, map: &HashMap<String, TerminalSessionRecord>) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(map).map_err(std::io::Error::other)?;
    // fsync the temp file BEFORE the rename: the rename is what publishes the
    // snapshot, and publishing a name that points at unflushed bytes is exactly
    // how a compaction can lose the deltas it is about to truncate.
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Write-ahead-log path for a snapshot path: `terminal-sessions.json` →
/// `terminal-sessions.wal.jsonl`, always a sibling so both live under the same
/// instance-scoped directory.
pub(crate) fn wal_path_for(path: &Path) -> PathBuf {
    path.with_extension("wal.jsonl")
}

/// Outcome of a WAL replay — enough to decide whether the log needs folding
/// into the snapshot before the next append.
#[derive(Debug, Default, Clone, Copy)]
struct WalReplay {
    /// Deltas successfully applied to the map.
    applied: usize,
    /// The log ended mid-line (a crash during an append) or held a line that
    /// could not be parsed. Either way the file must be rewritten before any
    /// further append, or the next line would be concatenated onto the partial
    /// one and corrupt an otherwise-good record.
    damaged: bool,
}

/// Replay `wal_path` over `map`, in file order, last-writer-wins per key.
///
/// CRASH SAFETY. Appends are whole-line `write_all`s, so the only damage a
/// crash can do is truncate the final line. A trailing segment with no `\n`
/// terminator is therefore treated as NEVER COMMITTED and dropped — it is the
/// mutation that was in flight when the process died, which the old whole-map
/// rewrite would equally have lost (its `.json.tmp` would simply not have been
/// renamed). Every complete line before it is committed and is applied.
///
/// A complete-but-unparsable line (schema drift, media corruption) is skipped
/// with a warning rather than aborting the replay: one bad delta must not cost
/// the operator every restorable session, the same fail-soft rule
/// [`load_map`] applies to the snapshot.
fn replay_wal(wal_path: &Path, map: &mut HashMap<String, TerminalSessionRecord>) -> WalReplay {
    let bytes = match std::fs::read(wal_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return WalReplay::default(),
        Err(e) => {
            warn!(
                error = %e,
                path = %wal_path.display(),
                "session_lifecycle_store: WAL read failed — snapshot used as-is"
            );
            return WalReplay::default();
        }
    };
    if bytes.is_empty() {
        return WalReplay::default();
    }
    let mut out = WalReplay::default();
    let mut malformed = 0usize;
    // Only `\n`-terminated segments are committed; `split` yields a trailing
    // empty slice for a well-terminated file and the torn partial otherwise.
    let mut segments: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    match segments.pop() {
        Some(tail) if !tail.is_empty() => {
            out.damaged = true;
            warn!(
                bytes = tail.len(),
                path = %wal_path.display(),
                "session_lifecycle_store: torn WAL tail (crash mid-append) — dropping the uncommitted line"
            );
        }
        _ => {}
    }
    for seg in segments {
        if seg.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        match serde_json::from_slice::<LifecycleDelta>(seg) {
            Ok(LifecycleDelta::Upsert { rec }) => {
                let mut rec = *rec;
                rec.origin = normalize_origin(rec.origin);
                map.insert(rec.claude_session_id.clone(), rec);
                out.applied += 1;
            }
            Ok(LifecycleDelta::Remove { id }) => {
                map.remove(&id);
                out.applied += 1;
            }
            Err(e) => {
                malformed += 1;
                out.damaged = true;
                warn!(
                    error = %e,
                    path = %wal_path.display(),
                    "session_lifecycle_store: malformed WAL delta — skipped, keeping the rest"
                );
            }
        }
    }
    if malformed > 0 {
        warn!(
            malformed,
            applied = out.applied,
            path = %wal_path.display(),
            "session_lifecycle_store: WAL replay dropped malformed delta(s)"
        );
    }
    out
}

// ---------------------------------------------------------------------------
// Boot-restore phase latch (plan 2026-10-01-drain-deferred-restore-is-swept-as-orphans)
// ---------------------------------------------------------------------------

/// Where THIS process's boot restore stands, as recorded by the restore path
/// itself (`commands::terminal::terminal_session_list_open`).
///
/// The lifecycle poll reads it so it cannot sweep, as `no-terminal` orphans,
/// the very records a drain-deferred restore promised to bring back. On
/// 2026-10-01 a crash-restarted primary under a coord drain had all 44 of its
/// crash victims closed `no-terminal` ~3½ minutes after boot while
/// `terminal_session_list_open` was still answering "restore deferred" — so
/// when the drain lifted the restore set was empty.
///
/// Monotonic: `NotYetRun → Withheld → Ran`, or `NotYetRun → Ran`. Once the
/// restore has run, normal orphan handling resumes for good; a later drain does
/// not re-arm the hold. The restore runs per PAGE (the active one first), so
/// this latch alone cannot keep the rows of a page not yet opened. The
/// boot-census arm of [`withheld_boot_restore_candidate`] closes that gap (the
/// plan's recorded follow-up "Non-active pages at an UNDRAINED boot") for the
/// life of THIS process: a row in the boot-latched restorable set is held in
/// every phase (plan
/// `2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-restore-set`,
/// Phase 4). A held row is never touched, so across a further restart it is
/// carried by the observation epoch instead: each successful tick records the
/// ids it held unjudged, and the next boot admits those rows by that hold
/// ([`awaiting_prior_boot_restore`]) rather than measuring them against an
/// epoch that never looked at them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootRestorePhase {
    /// The restore path has not been asked yet (the frontend has not mounted)
    /// — or this process has no restore consumer at all.
    NotYetRun,
    /// The restore path was asked and WITHHELD the restore set (the coord drain
    /// gate deferred `BootResume`, drained or state unknown). Nothing has been
    /// restored, and the withheld records must stay restorable.
    Withheld,
    /// The restore path returned a restore set. The boot restore has run.
    Ran,
}

const BOOT_RESTORE_NOT_YET_RUN: u8 = 0;
const BOOT_RESTORE_WITHHELD: u8 = 1;
const BOOT_RESTORE_RAN: u8 = 2;

static BOOT_RESTORE_PHASE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(BOOT_RESTORE_NOT_YET_RUN);

/// This process's [`BootRestorePhase`].
pub fn boot_restore_phase() -> BootRestorePhase {
    match BOOT_RESTORE_PHASE.load(std::sync::atomic::Ordering::Acquire) {
        BOOT_RESTORE_WITHHELD => BootRestorePhase::Withheld,
        BOOT_RESTORE_RAN => BootRestorePhase::Ran,
        _ => BootRestorePhase::NotYetRun,
    }
}

/// Record that the boot restore was WITHHELD (drain-deferred). Only moves
/// `NotYetRun → Withheld`: idempotent under the frontend's repeated asks, and
/// a no-op once the restore has run.
pub fn note_boot_restore_withheld() {
    let moved = BOOT_RESTORE_PHASE
        .compare_exchange(
            BOOT_RESTORE_NOT_YET_RUN,
            BOOT_RESTORE_WITHHELD,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_ok();
    if moved {
        info!(
            "session_lifecycle_store: boot restore WITHHELD by the coord drain — the lifecycle poll will hold prior-boot records open until it runs"
        );
    }
}

/// Record that the boot restore has RUN (a restore set was returned).
/// Terminal.
pub fn note_boot_restore_ran() {
    let prior = BOOT_RESTORE_PHASE.swap(BOOT_RESTORE_RAN, std::sync::atomic::Ordering::AcqRel);
    if prior == BOOT_RESTORE_WITHHELD {
        info!(
            "session_lifecycle_store: withheld boot restore has now run — normal orphan handling resumes"
        );
    }
}

/// What one `terminal_session_list_open` call may do to [`BootRestorePhase`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootRestoreLatchEvent {
    /// Not the boot restore's own read — the latch is left alone.
    Untouched,
    /// The boot restore asked and the drain gate withheld its set.
    Withheld,
    /// The boot restore asked and was handed its set.
    Ran,
}

/// Which latch event a `terminal_session_list_open` call produces. Pure, so the
/// rule is unit-testable without a Tauri `State`.
///
/// Only the boot restore's own read (`purpose: "restore"`) may move the latch,
/// in EITHER direction (plan `2026-10-01-drain-deferred-restore-is-swept-as-orphans`,
/// vet correction 1). The tree-reset report, the worker-adoption probe and the
/// page reconcile read the same set; if their first non-deferred call after a
/// drain lifted counted as `Ran`, the poll's hold would be released before
/// anything had been restored.
pub fn boot_restore_latch_event(is_boot_restore: bool, deferred: bool) -> BootRestoreLatchEvent {
    match (is_boot_restore, deferred) {
        (false, _) => BootRestoreLatchEvent::Untouched,
        (true, true) => BootRestoreLatchEvent::Withheld,
        (true, false) => BootRestoreLatchEvent::Ran,
    }
}

/// Apply a [`BootRestoreLatchEvent`] to the process-global latch.
pub fn apply_boot_restore_latch_event(event: BootRestoreLatchEvent) {
    match event {
        BootRestoreLatchEvent::Untouched => {}
        BootRestoreLatchEvent::Withheld => note_boot_restore_withheld(),
        BootRestoreLatchEvent::Ran => note_boot_restore_ran(),
    }
}

/// Test-only reset of the process-global latch.
#[cfg(test)]
pub(crate) fn reset_boot_restore_phase_for_test() {
    BOOT_RESTORE_PHASE.store(
        BOOT_RESTORE_NOT_YET_RUN,
        std::sync::atomic::Ordering::Release,
    );
}

/// Is this open record a boot-restore candidate whose restore is being
/// WITHHELD — i.e. must the lifecycle poll leave it alone this tick?
///
/// - Only PRIOR-BOOT records qualify: `last_seen_at < boot_at_ms`. A record
///   this process has touched carries this-boot evidence and is judged
///   normally. With no boot instant (unclassified — tests only) nothing
///   qualifies, which is the pre-fix behaviour.
/// - `Ran` ⇒ never: the restore has run, so a prior-boot record matching no
///   terminal now is a genuine orphan (or is `restore_pending`, already exempt).
/// - `Withheld` ⇒ hold, even after the drain lifts, until the restore actually
///   runs. If the frontend's re-run never comes the records simply stay `open`
///   — the never-close-on-uncertainty direction; the 7-day open-stale prune
///   still bounds them.
/// - `NotYetRun` ⇒ hold iff the drain gate for `BootResume` defers right now
///   (drained, or drain state unknown). This covers a poll tick that lands
///   before the frontend's first ask; when the gate allows, today's handling
///   applies (the restore is about to run, or there is no consumer for it).
/// - `awaiting_boot_restore` ⇒ hold in EVERY phase, `Ran` included (plan
///   `2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-restore-set`,
///   Phase 4). The caller passes
///   [`crate::session::restore_census::BootCensus::awaits_restore`]: the row is
///   in the boot-latched restorable set and is not finished. Restore is lazy
///   per PAGE, so after `Ran` a row on a page not opened yet still matches no
///   terminal by design, and closing it `no-terminal` after
///   `NO_TERMINAL_ORPHAN_TICKS` strands it for good. Its own restore makes the
///   hold moot: the restore re-asserts the row (`record_open`) or re-points its
///   terminal (a rebind), so the poll matches it to that live terminal — by
///   id, or by the `(page_id, title, working_dir)` fallback, which this arm
///   never disables ([`boot_restore_hold`]) — and judges it there, which the
///   hold never overrides; its first touch moves it past the boot line. A
///   close or a finish by the operator ends the hold, and so does the
///   `OPEN_STALE_MS` prune. A row outside the latched set is a genuine orphan
///   and closes as before. The poll records the rows this arm held so the
///   hold survives a further restart (see [`BootRestorePhase`]).
pub fn withheld_boot_restore_candidate(
    last_seen_at: i64,
    boot_at_ms: Option<i64>,
    phase: BootRestorePhase,
    drain_defers_boot_resume: bool,
    awaiting_boot_restore: bool,
) -> bool {
    let Some(boot_at) = boot_at_ms else {
        return false;
    };
    if last_seen_at >= boot_at {
        return false;
    }
    if awaiting_boot_restore {
        return true;
    }
    match phase {
        BootRestorePhase::Ran => false,
        BootRestorePhase::Withheld => true,
        BootRestorePhase::NotYetRun => drain_defers_boot_resume,
    }
}

/// The two flags the liveness poll derives per row from
/// [`withheld_boot_restore_candidate`]. They differ in one input, and on
/// purpose:
///
/// - `id_match_only` — the drain/phase hold alone (no boot-census arm). It is
///   what [`match_live_terminal`] takes: while the boot restore is withheld, a
///   prior-boot row may match only its OWN terminal id, never another tab
///   through the `(page_id, title, working_dir)` fallback.
/// - `hold` — that hold OR the boot-census arm. It is what
///   [`hold_for_withheld_boot_restore`] takes: a row it covers is never closed
///   `no-terminal` this tick.
///
/// The census arm widens only `hold`. Before it existed, the `Ran` phase kept
/// the triple fallback, and that is how an auto-resume row whose re-assert
/// was lost still finds its live tab and is touched; narrowing the match for
/// every latched row would leave such a row untouched until the next boot
/// dropped it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootRestoreHold {
    pub id_match_only: bool,
    pub hold: bool,
}

/// Should the poll carry `rec`, which it holds this tick, into the observation
/// epoch's `held_unjudged` set, so that the next boot admits it by that hold
/// ([`awaiting_prior_boot_restore`])? Only a boot-census row
/// (`awaiting_boot_restore`) whose restore this process has not attempted, or
/// attempted at most [`RESTORE_PENDING_TTL_MS`] before `now_ms`. A
/// `restore_pending_at` at or after this boot means the restore ran here:
/// while it is inside the TTL the resume may still be verifying on a loaded
/// box, so it is still carried; past the TTL it is a resume that did not
/// verify, and carrying it would re-offer that failed resume on every
/// restart (for example, after the operator closed the failed tab). Left
/// uncarried, the next boot judges it by the epoch and does not re-offer it,
/// which is what it did before the hold existed.
pub fn carries_boot_restore_hold(
    rec: &TerminalSessionRecord,
    boot_at_ms: Option<i64>,
    awaiting_boot_restore: bool,
    now_ms: i64,
) -> bool {
    awaiting_boot_restore
        && !rec
            .restore_pending_at
            .zip(boot_at_ms)
            .is_some_and(|(pending_at, boot_at)| {
                pending_at >= boot_at && now_ms - pending_at > RESTORE_PENDING_TTL_MS
            })
}

/// See [`BootRestoreHold`].
pub fn boot_restore_hold(
    last_seen_at: i64,
    boot_at_ms: Option<i64>,
    phase: BootRestorePhase,
    drain_defers_boot_resume: bool,
    awaiting_boot_restore: bool,
) -> BootRestoreHold {
    BootRestoreHold {
        id_match_only: withheld_boot_restore_candidate(
            last_seen_at,
            boot_at_ms,
            phase,
            drain_defers_boot_resume,
            false,
        ),
        hold: withheld_boot_restore_candidate(
            last_seen_at,
            boot_at_ms,
            phase,
            drain_defers_boot_resume,
            awaiting_boot_restore,
        ),
    }
}

/// Match an open record to a live terminal the way the lifecycle poll does: by
/// `terminal_id` first, then by the `(page_id, title, working_dir)` triple —
/// EXCEPT for a record whose boot restore is withheld (`held`), which gets the
/// id match only.
///
/// A held record is from the PRIOR process, whose terminals all died with it,
/// and terminal ids are fresh UUIDs per spawn, so nothing live can carry its
/// id. A triple match is therefore necessarily a DIFFERENT, this-boot terminal
/// that happens to share a page, a default title ("Claude 1") and a working
/// directory — and accepting it would either close the record (`poll-dead`,
/// whose grace has long expired after an hours-long drain, or
/// `never-started`) or `touch` it into this boot, hijacking a session that is
/// still waiting to be restored.
pub fn match_live_terminal<'a, T: ?Sized>(
    terminal_id: &str,
    triple: Option<(&str, &str, &str)>,
    by_id: &HashMap<&str, &'a T>,
    by_triple: &HashMap<(&str, &str, &str), &'a T>,
    held: bool,
) -> Option<&'a T> {
    by_id.get(terminal_id).copied().or_else(|| {
        if held {
            return None;
        }
        by_triple.get(&triple?).copied()
    })
}

/// Rewrite a [`classify`] verdict for a record whose boot restore is withheld
/// (see [`withheld_boot_restore_candidate`]). Modelled on the
/// `restore_pending` guard inside `classify`: the no-match arms
/// (`NoMatchWait`, `CloseNoTerminal`) become `Skip`, so a withheld record is
/// never closed `"no-terminal"` (non-restorable) and accumulates no no-match
/// ticks — the orphan debounce starts from zero once the hold lifts. Arms
/// that saw a live terminal are this-tick evidence and pass through.
pub fn hold_for_withheld_boot_restore(action: PollAction, held: bool) -> PollAction {
    if held
        && matches!(
            action,
            PollAction::NoMatchWait | PollAction::CloseNoTerminal
        )
    {
        PollAction::Skip
    } else {
        action
    }
}

// ---------------------------------------------------------------------------
// Liveness-poll decision core (pure)
// ---------------------------------------------------------------------------

/// What the liveness poll should do with one open session this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollAction {
    /// The session is alive and busy — refresh its `last_seen_at`.
    KeepAlive,
    /// The session's shell pty is alive but no live Claude is present in its
    /// inclusive subtree, and it has not yet reached [`LIVE_SHELL_DEAD_TICKS`]
    /// consecutive claude-absent ticks — wait more ticks before closing
    /// (debounce a transient snapshot miss / an in-flight relaunch).
    NeedsConfirm,
    /// The session is dead — flip it to `closed` (reason `"poll-dead"`).
    Close,
    /// The record's shell is dead (or claude never appeared) AND the record was
    /// never confirmed — no provider session ever started in this terminal, so
    /// there is nothing that died. Close it `"never-started"`, which is
    /// non-restorable (the restore grace match covers only `"pty-exit"` /
    /// `"poll-dead"`), instead of libelling a bare shell as a dead session.
    CloseNeverStarted,
    /// No live terminal matched this record this tick, and it has not yet
    /// reached [`NO_TERMINAL_ORPHAN_TICKS`] consecutive no-match ticks —
    /// increment the no-match counter and wait (debounce registration races).
    NoMatchWait,
    /// No live terminal matched for > [`NO_TERMINAL_ORPHAN_TICKS`]
    /// consecutive ticks — the record is an orphan; close it with reason
    /// `"no-terminal"` (non-restorable).
    CloseNoTerminal,
    /// Uncertain — do nothing (NEVER close on uncertainty).
    Skip,
}

/// Pure liveness-classification core. Asymmetric by design: we only ever
/// close on a *confident* dead signal (a dead pty, or a no-match streak long
/// enough to be an orphan rather than a race), and `Skip` (never close) on
/// genuine uncertainty (snapshot failure, mid-restore records).
///
/// - `live_is_alive`: `Some(true)` shell pty alive, `Some(false)` dead,
///   `None` no matching pty for this session.
/// - `claude_present`: whether a live Claude process is present in the tracked
///   PID's *inclusive* subtree (the tracked PID's own image is `claude*`, or any
///   descendant's is). This replaces the old `descendant_count > 0` heuristic,
///   which mis-closed an idle **agent** session whose tracked PID *is* `claude`
///   (it spawns zero children while parked on a gate). The invariant: the
///   `Some(true)` arm never reaches `Close` while `claude_present` — a live
///   Claude here is the normal state, never a dead signal. `Close` is reachable
///   from `Some(true)` only when claude is ABSENT for `LIVE_SHELL_DEAD_TICKS`
///   (the preserved bare-shell cleanup: operator quit claude, shell PID lingers).
/// - `consecutive_dead`: count of prior consecutive claude-absent ticks.
/// - `consecutive_no_match`: count of prior consecutive ticks where NO live
///   terminal matched this record. "No matching terminal in THIS instance
///   for many consecutive ticks" is not uncertainty — it is an orphan that
///   would otherwise stay `open` for up to 7 days and re-qualify for restore
///   at every boot. Debounced via [`NO_TERMINAL_ORPHAN_TICKS`].
/// - `snapshot_ok`: whether the system-wide process snapshot succeeded.
/// - `restore_pending`: whether the record carries a restore-pending marker
///   (a boot-restore typed/queued `claude --resume` whose handshake has not
///   been verified yet — or the restore FAILED and awaits an operator retry).
///   A mid-restore record is uncertainty by definition: the restored pane may
///   be a plain shell whose resume never landed, and flipping it closed
///   would destroy the durable `open` state the next attempt needs. So while
///   pending, only a confident "alive and busy" (KeepAlive) observation
///   passes through — which also lets the caller self-heal a stale marker —
///   and every other outcome becomes Skip. In particular a mid-restore row
///   (which keeps its OLD `terminal_id` until the deferred re-assert) must
///   never accumulate no-match ticks: `None` + pending ⇒ Skip, not
///   `NoMatchWait`.
/// - `confirmed`: whether the record carries a `confirmed_at` — i.e. a provider
///   session actually started in this terminal (`POST /control/session-open`,
///   or a transcript-anchored reconcile bind). Every PTY gets a PROVISIONAL
///   record at spawn by design (`apply_identity_seam`, `confirmed_at: None`) so
///   restore has a pre-minted identity; a bare PowerShell pane that never runs
///   a provider therefore holds an unconfirmed record forever. Such a record
///   has no session to lose, so it must never be closed `"poll-dead"` — that
///   reason means "a live session died" and buys a
///   [`RESTORABLE_POLL_DEAD_MS`] restore grace, which is exactly wrong here.
///   Handled symmetrically to `restore_pending`: a parameter that rewrites the
///   base outcome rather than a new lifecycle state (the record already carries
///   the fact).
/// Which session PLANE's evidence governs a lifecycle record's liveness.
///
/// The lifecycle store holds records from two disjoint planes. Terminal-plane
/// records are bound to a `TerminalManager` PTY and are correctly judged by
/// [`classify`]'s `live_is_alive` / `claude_present` inputs. **Phase-2
/// orchestration workers are not**: `dispatch_subtask`
/// (`orchestration_loop/ai_session_executor.rs`) records a worker with
/// `terminal_id == task_run_id` — a value that is not a terminal id — so
/// neither the live-terminal index nor the `(page_id, title, working_dir)`
/// fallback can ever match it. `live_is_alive` is therefore `None` on EVERY
/// tick by construction, and the terminal-plane orphan debounce closed a
/// perfectly live worker's coord session row after
/// [`NO_TERMINAL_ORPHAN_TICKS`].
///
/// A worker's liveness lives in the `SessionManager`, so the poll reads it
/// there and hands the answer in as this parameter. Modelled on the
/// `restore_pending` precedent: a parameter that rewrites the base outcome,
/// not a new lifecycle state (the record already carries the fact, in
/// `task_run_id`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerPlane {
    /// Not a worker record (`task_run_id` is `None`) — classify from
    /// `live_is_alive` exactly as before.
    NotWorker,
    /// A worker record still registered in the `SessionManager`. Alive.
    Registered,
    /// A worker record no longer registered — the worker is genuinely gone,
    /// so the record must still be retired (nothing else in the
    /// orchestration loop closes it).
    Gone,
    /// A worker record whose plane could not be consulted (no
    /// `SessionManager` in app state). Uncertainty: never close.
    Unknown,
}

pub fn classify(
    live_is_alive: Option<bool>,
    claude_present: bool,
    consecutive_dead: u32,
    consecutive_no_match: u32,
    snapshot_ok: bool,
    restore_pending: bool,
    confirmed: bool,
    worker_plane: WorkerPlane,
) -> PollAction {
    // Worker-plane arm — HIGHEST precedence, ahead of the snapshot guard.
    // A Phase-2 orchestration worker has no `TerminalManager` PTY by design,
    // so every terminal-plane input below is meaningless for it: the process
    // snapshot is irrelevant (its liveness is an in-process `SessionManager`
    // read, not a PID walk), and `live_is_alive` is `None` on every tick, which
    // the orphan debounce would turn into a close of a live session. Judge it
    // by its own plane or not at all.
    match worker_plane {
        // Registered in the SessionManager — alive, and idle is normal for a
        // worker parked between turns. Never a close.
        WorkerPlane::Registered => return PollAction::KeepAlive,
        // Gone from the SessionManager. The record must still be retired:
        // nothing in `orchestration_loop` ever closes a worker row, so this is
        // the only path that does. Reuse the existing non-restorable orphan
        // variant rather than minting a new `PollAction` and a new
        // `close_reason` — "no terminal, and the worker is gone" is exactly
        // what `CloseNoTerminal` already means.
        WorkerPlane::Gone => return PollAction::CloseNoTerminal,
        // The plane could not be consulted. Uncertainty dominates, same as a
        // failed process snapshot below.
        WorkerPlane::Unknown => return PollAction::Skip,
        WorkerPlane::NotWorker => {}
    }
    if !snapshot_ok {
        return PollAction::Skip;
    }
    let base = match live_is_alive {
        None => {
            if consecutive_no_match < NO_TERMINAL_ORPHAN_TICKS {
                PollAction::NoMatchWait
            } else {
                PollAction::CloseNoTerminal
            }
        }
        Some(false) => PollAction::Close,
        Some(true) => {
            if claude_present {
                // A live Claude in the inclusive subtree — KeepAlive
                // unconditionally, no matter how long it has idled. This is the
                // floor that fixes the false poll-dead close of idle agents.
                PollAction::KeepAlive
            } else if consecutive_dead < LIVE_SHELL_DEAD_TICKS {
                // No Claude present, but debounce several ticks before closing:
                // absorbs a transient snapshot miss, and a restart in this
                // window does not drop a still-live session.
                PollAction::NeedsConfirm
            } else {
                // Claude absent for the full debounce — genuine poll-dead (e.g.
                // operator quit claude and only the bare shell PID lingers).
                PollAction::Close
            }
        }
    };
    // Restore-pending guard arm (never-close-on-uncertainty): a record mid-
    // restore (or whose restore failed) must keep its `open` state intact —
    // never Close, and don't even accumulate NeedsConfirm or no-match ticks
    // against it.
    if restore_pending && base != PollAction::KeepAlive {
        return PollAction::Skip;
    }
    // Never-confirmed guard: a provisional record whose provider never started
    // cannot have "died". Rewrite the poll-dead close to the non-restorable
    // `never-started` close so a bare shell is not preserved as a restore
    // candidate — and so `poll-dead` keeps meaning what it says.
    //
    // It stays NARROW deliberately, and widening it to `CloseNoTerminal` is NOT
    // the worker fix (a 2026-07-26 plan proposed exactly that; the 2026-09-04
    // vet refuted it). `CloseNeverStarted` is *also* a close — `main.rs` handles
    // it with `record_close(.., "never-started")`, which fires the same close
    // observer — so the rewrite would change a `close_reason` string and leave a
    // live worker's coord row closed all the same. The plane arm at the top of
    // this function is the fix; `classify_never_confirmed_leaves_other_arms_intact`
    // pins this guard's narrowness.
    if !confirmed && base == PollAction::Close {
        return PollAction::CloseNeverStarted;
    }
    base
}

/// How the liveness poll matched an open row to a live terminal this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollTerminalMatch {
    /// The row's own `terminal_id` is a live terminal.
    Direct,
    /// Matched only by the `(page_id, title, working_dir)` fallback — some
    /// live terminal carries the row's page, title and directory, which does
    /// not make it the row's terminal.
    Fallback,
    /// No live terminal matched.
    Unmatched,
}

impl PollTerminalMatch {
    /// How `rec` matched this tick: `Direct` when its own (non-blank)
    /// `terminal_id` is live per `is_live_terminal`, else `Fallback` when the
    /// `(page_id, title, working_dir)` lookup found a terminal, else
    /// `Unmatched`. A held row is unbound
    /// ([`SessionLifecycleStore::mark_awaiting_account`]), so it can never match
    /// `Direct` — in particular not through its old terminal id once that id
    /// hosts another session.
    pub fn for_record(
        rec: &TerminalSessionRecord,
        is_live_terminal: impl Fn(&str) -> bool,
        fallback_matched: bool,
    ) -> Self {
        if !rec.terminal_id.trim().is_empty() && is_live_terminal(&rec.terminal_id) {
            Self::Direct
        } else if fallback_matched {
            Self::Fallback
        } else {
            Self::Unmatched
        }
    }
}

/// The liveness poll's awaiting-account branch, for one open row this tick:
/// `true` = the poll must SKIP the row (no classification, no close).
///
/// A `needs-account` row the boot restore left for the operator has no
/// terminal BY DESIGN. Closing it `no-terminal` would drop it from the roster
/// and from the next boot's restore set while the operator is still being
/// asked about it, so a row that is awaiting an account is held
/// ([`SessionLifecycleStore::poll_hold_awaiting_account`] — never refreshed,
/// bounded by the prune age) and its close-detection streaks are reset, so a later
/// end of the hold starts counting from zero. Only a [`PollTerminalMatch::Direct`]
/// match releases the hold — the row's own terminal is live, so it is classified
/// as usual. A held row is unbound, so it reaches `Direct` only once a bind
/// (a verified resume) has already ended the hold; never through its OLD
/// terminal id, which may now host another session. A
/// [`PollTerminalMatch::Fallback`] match does NOT release it: another tab on the
/// same page, title and directory is not this row's resume, and classifying the
/// row against it would let that tab's shell close the held row.
pub fn poll_holds_unmatched_row(
    store: &SessionLifecycleStore,
    claude_session_id: &str,
    terminal_match: PollTerminalMatch,
    now_ms: i64,
    consecutive_dead: &mut HashMap<String, u32>,
    consecutive_no_match: &mut HashMap<String, u32>,
) -> bool {
    if terminal_match == PollTerminalMatch::Direct
        || !store.poll_hold_awaiting_account(claude_session_id, now_ms)
    {
        return false;
    }
    consecutive_dead.remove(claude_session_id);
    consecutive_no_match.remove(claude_session_id);
    true
}

/// The `close_reason` a [`PollAction::Close`] verdict should actually be
/// recorded under, given the record's last restore outcome.
///
/// ## Why `Close` alone is not enough to pick `"poll-dead"`
///
/// `classify`'s `Close` verdict means "a live shell went idle with no Claude
/// present for the full debounce" — true both for a real conversation that
/// ended AND for a bare shell that [`RESTORE_TIER_TERMINAL_ONLY`] already
/// established can never host one (a confirmed session with no transcript, or
/// a terminal-only-tier provider — see `classifyRestoreAction` on the
/// frontend, `useTerminalInitialization.ts`). The two cases must not share a
/// close reason: `"poll-dead"` is what [`SessionLifecycleStore::
/// restorable_records`] grants grace to (`RESTORABLE_POLL_DEAD_MS`), which is
/// exactly right for a session that might come back and exactly wrong for a
/// tile that was already restored honestly empty. Recording the latter as
/// `"poll-dead"` hands the *next* restore pass the same unresumable record,
/// which recreates the same blank terminal, which idles out the same way —
/// an unbounded cycle of empty panes, each one costing a `terminal_create`
/// call (and its resource-guard check) on every first activation of the page,
/// with nothing ever actually restored.
///
/// ## Why this is a separate function rather than a `classify` arm
///
/// `classify` is deliberately kept narrow (see the `never-confirmed` guard's
/// own comment above, and `classify_never_confirmed_leaves_other_arms_intact`
/// — a 2026-09-04 vet already refused widening `classify` itself for a
/// related worker-retirement case). This reads `restore_tier`, a field
/// `classify` never touches and has no other reason to accept; keeping the
/// decision here, downstream of the verdict, leaves `classify`'s contract
/// untouched. Pure + exported so the mapping is unit-testable without the
/// poll loop.
///
/// Any reason other than `"poll-dead"` / `"pty-exit"` / `"launch-failed"` is
/// automatically excluded from `restorable_records`'s grace window (it matches
/// those strings by name and falls through to "not restorable" otherwise), so
/// picking a new honest reason here needs no matching change there. The poll
/// hands this function's `"poll-dead"` to the `launch-failed` rule
/// ([`crate::terminal::launch_failure`]), which may rewrite it; it never
/// rewrites `"terminal-only-idle"`.
pub fn close_reason_for_dead_shell(restore_tier: Option<&str>) -> &'static str {
    if restore_tier == Some(RESTORE_TIER_TERMINAL_ONLY) {
        CLOSE_REASON_TERMINAL_ONLY_IDLE
    } else {
        CLOSE_REASON_POLL_DEAD
    }
}

/// A minimal open record for `id`, for tests OUTSIDE this module that need a
/// session the store knows (the finish route, the registrar).
#[cfg(test)]
pub(crate) fn test_open_record(id: &str) -> TerminalSessionRecord {
    TerminalSessionRecord {
        resume_flags: None,
        claude_session_id: id.to_string(),
        config_dir: None,
        working_dir: None,
        page_id: "default".to_string(),
        zone_index: 0,
        title: None,
        terminal_id: format!("term-{id}"),
        opened_at: 0,
        last_seen_at: 0,
        state: "open".to_string(),
        closed_at: None,
        close_reason: None,
        provider: DEFAULT_PROVIDER.to_string(),
        lane: SessionLane::Pty,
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Terminal liveness for [`SessionLifecycleStore::mark_awaiting_account`]
    /// in tests where no PTY of the process is live.
    const NONE_LIVE: fn(&str) -> bool = |_| false;

    /// Characterization of the WRITE side, which
    /// `2026-08-10-temp-runner-session-restore-isolation` Phase 4 did NOT change
    /// — [`snapshot_history_path`] was already instance-scoped, so this test
    /// passes verbatim against pre-Phase-4 code and does NOT gate that phase.
    /// It is kept as a contract pin for the property the readers now depend on:
    /// a secondary's history is not under the unscoped hook dir at all, and two
    /// spawns on one recycled port do not share a file.
    ///
    /// **The test that actually gates Phase 4 is
    /// [`readers_must_not_re_derive_the_snapshot_history_path`].** Phase 4's
    /// change was entirely in the two READERS
    /// (`commands/terminal.rs:terminal_session_list_history`,
    /// `mcp/sessions.rs:list_history`), which used to derive
    /// `session-snapshots[-<port>].jsonl` under
    /// [`crate::session::claude_hook::session_restore_dir`]. For the primary on
    /// 9876 the two coincide, which is why the divergence stayed invisible; for
    /// ANY secondary they are a different DIRECTORY *and* a different FILENAME,
    /// so the readers opened a file nothing wrote — and on a recycled
    /// temp-runner port, a prior temp's history.
    ///
    /// Sets only `QONTINUI_INSTANCE_NAME`, which `resolve_data_subdir` answers
    /// on its first branch without reading the port that `scheduler_service`'s
    /// tests mutate concurrently.
    #[test]
    fn snapshot_history_path_is_instance_scoped_and_outside_the_hook_dir() {
        let _amb = crate::test_env::isolated_ambient();
        let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_INSTANCE_NAME"]);

        std::env::set_var("QONTINUI_INSTANCE_NAME", "test-19f6faa3bf8-0");
        let secondary = snapshot_history_path();
        let hook_dir = crate::session::claude_hook::session_restore_dir();
        assert!(
            !secondary.starts_with(&hook_dir),
            "a secondary's snapshot history must not live in the UNSCOPED hook dir {} (got {})",
            hook_dir.display(),
            secondary.display()
        );
        assert!(
            secondary.ends_with("session-snapshots.jsonl"),
            "the filename stays plain — the instance lives in the directory"
        );

        // Two spawns on one recycled port must not share the file.
        std::env::set_var("QONTINUI_INSTANCE_NAME", "test-19f6fd50c26-2");
        assert_ne!(secondary, snapshot_history_path());
    }

    /// Finding 3 (code review 2026-08-10): grep-shaped guard for what Phase 4
    /// ACTUALLY changed — the two readers. Follows the precedent the plan cites,
    /// `qontinui-supervisor` `process/claude_env.rs:every_known_spawn_site_file_still_calls_the_strip`.
    ///
    /// The failure it exists to catch: a future reader (a new MCP route, a
    /// diagnostic command) re-derives `session_restore_dir().join("session-snapshots…")`
    /// — which is exactly the shape the neighbouring [`crate::session::snapshot_history::tree_reset_path_for_port`]
    /// still legitimately uses — and silently re-introduces the divergence for
    /// every secondary. Silent because the wrong file simply does not exist, so
    /// it reads as "no history" rather than as a bug. Until this test, the only
    /// thing preventing that was a comment.
    ///
    /// Three assertions:
    /// 1. Both readers resolve through [`snapshot_history_path`].
    /// 2. The deleted port-keyed reader helper has not come back.
    /// 3. Outside the two modules that legitimately own this pairing (this file,
    ///    the writer; and `snapshot_history.rs`, which documents it and hosts
    ///    the port-keyed tree-reset sibling), no source file mentions BOTH
    ///    `session_restore_dir` and the `session-snapshots` filename — a reader
    ///    re-deriving the path has to name both.
    ///
    /// The needle for assertion 2 is assembled with `concat!` and appears
    /// nowhere in this file as a contiguous literal, deliberately: a
    /// grep-shaped guard that writes its own needle in prose flags ITSELF, which
    /// is how the first draft of this test failed.
    ///
    /// ## What this guard does NOT cover
    ///
    /// It catches the NAMED shape, not all re-derivation. Two known gaps, stated
    /// so nobody reads a green here as broader assurance than it is:
    /// - Assertion 1 is satisfied by a *mention* of `snapshot_history_path()`
    ///   anywhere in the file, including inside a doc comment. A reader that
    ///   keeps the comment while re-deriving the path elsewhere still passes.
    /// - Assertion 3's needle is the co-occurrence of `session_restore_dir` and
    ///   `session-snapshots`. A path hand-rolled without naming the helper is
    ///   invisible to it. That evasion shape already exists in-tree:
    ///   `instance.rs` composes
    ///   `base.join("session-restore").join("session-snapshots.jsonl")` and this
    ///   guard does not see it. That instance is benign — it is a pure
    ///   path-composition test with no runtime reader behind it — but it proves
    ///   the gap is reachable rather than theoretical.
    #[test]
    fn readers_must_not_re_derive_the_snapshot_history_path() {
        // Split so this file does not contain the literal it searches for.
        const DELETED_HELPER: &str = concat!("snapshot_path", "_for_port");
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src, &mut files);
        // Anchored to the real tree size (1486 files at the time of writing).
        // A low floor is worse than none: it lets a whole subtree drop out of
        // the walk while the assert still passes — `src/mcp/` alone is 152
        // files and `src/commands/` 112.
        assert!(
            files.len() > 1_000,
            "sanity: expected to walk the whole src tree, found only {} files — \
             a subtree is missing and this guard has scanned less than it thinks",
            files.len()
        );

        // 1. Both readers go through the write-side helper.
        for reader in ["commands/terminal.rs", "mcp/sessions.rs"] {
            let body = std::fs::read_to_string(src.join(reader))
                .unwrap_or_else(|e| panic!("reading {reader}: {e}"));
            assert!(
                body.contains("snapshot_history_path()"),
                "{reader} must resolve the snapshot history through \
                 session_lifecycle_store::snapshot_history_path()"
            );
        }

        // 2 + 3. Exempt by RELATIVE PATH, never by basename: a future
        // `src/mcp/snapshot_history.rs` or `src/diagnostics/session_lifecycle_store.rs`
        // would otherwise be silently exempt from assertion 3 — precisely the
        // "new reader in a new file" case this guard exists for, defeated by
        // choice of filename.
        const OWNS_THE_PAIRING: &[&str] = &[
            "session/session_lifecycle_store.rs",
            "session/snapshot_history.rs",
        ];
        for path in &files {
            let rel = path
                .strip_prefix(&src)
                .unwrap_or_else(|e| {
                    panic!("{} is not under {}: {e}", path.display(), src.display())
                })
                .to_string_lossy()
                .replace('\\', "/");
            let body = std::fs::read_to_string(path)
                .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
            assert!(
                !body.contains(DELETED_HELPER),
                "{rel} references the DELETED port-keyed reader helper ({DELETED_HELPER}) — \
                 it WAS the read/write divergence; resolve through snapshot_history_path()"
            );
            if OWNS_THE_PAIRING.contains(&rel.as_str()) {
                continue;
            }
            assert!(
                !(body.contains("session_restore_dir") && body.contains("session-snapshots")),
                "{rel} mentions BOTH `session_restore_dir` and `session-snapshots`, which is \
                 how the Phase 4 divergence was written: the hook dir is deliberately UNSCOPED \
                 (it is the Claude SessionStart materialization target), so a snapshot path \
                 built from it points at a file nothing writes on every secondary. Resolve \
                 through session_lifecycle_store::snapshot_history_path() instead."
            );
        }
    }

    /// Recursively collect `*.rs` under `dir` (test helper for the grep-shaped
    /// guard above).
    ///
    /// PANICS on any walk error rather than skipping the subtree. Returning
    /// early on `Err` would drop a whole directory from the scan while the
    /// caller's file-count floor still passed — the guard would report green
    /// having examined less than it thinks (`verification-and-evidence`
    /// `silent-empty-is-unknown`). A Windows long-path or transient permission
    /// error on `src/mcp/` alone would hide 152 files.
    fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let entries =
            std::fs::read_dir(dir).unwrap_or_else(|e| panic!("walking {}: {e}", dir.display()));
        for entry in entries {
            let entry =
                entry.unwrap_or_else(|e| panic!("reading an entry of {}: {e}", dir.display()));
            let path = entry.path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    fn rec(id: &str) -> TerminalSessionRecord {
        TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: id.to_string(),
            config_dir: Some("C:/cfg".to_string()),
            working_dir: Some("C:/repo".to_string()),
            page_id: "default".to_string(),
            zone_index: 2,
            title: Some("Claude 1".to_string()),
            terminal_id: "term-abc".to_string(),
            // These get overwritten by record_open; seed sane values.
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: DEFAULT_PROVIDER.to_string(),
            lane: SessionLane::Pty,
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

    /// Age fields on the persisted registry that no public mutator can reach
    /// (`closed_at`, `last_seen_at`), the WAL-model-correct way.
    ///
    /// Under the write-ahead log a mutation lands as ONE appended delta and the
    /// JSON snapshot is only rewritten on compaction, so the pre-WAL idiom —
    /// read the snapshot, edit it, write it back — read a stale (or, on a store
    /// that has never compacted, an absent) file and then had the un-folded
    /// deltas replayed straight back over the edit on the next `open`.
    /// [`SessionLifecycleStore::compact`] first makes the snapshot the
    /// authoritative copy and truncates the WAL, so the edit is the last word:
    /// reopening the path afterwards loads exactly the tampered map.
    ///
    /// Callers must reopen the store afterwards — `store`'s in-memory map is
    /// deliberately NOT updated, matching the "aged on disk, then restarted"
    /// scenario every caller is reproducing.
    fn age_persisted_records(
        store: &SessionLifecycleStore,
        path: &Path,
        edit: impl FnOnce(&mut HashMap<String, TerminalSessionRecord>),
    ) {
        store.compact();
        let raw = std::fs::read(path).unwrap();
        let mut m: HashMap<String, TerminalSessionRecord> = serde_json::from_slice(&raw).unwrap();
        edit(&mut m);
        std::fs::write(path, serde_json::to_vec_pretty(&m).unwrap()).unwrap();
    }

    /// `records_where_checked` clones exactly the records its predicate
    /// accepts, open or closed. A rejected record never appears, an accepted
    /// CLOSED one does, and a keep-all predicate agrees with `all_records`. On
    /// a poisoned lock it answers `Err(RegistryUnavailable)` — never the empty
    /// `Vec` that reads as "no record" — whatever the predicate.
    #[test]
    fn records_where_checked_returns_exactly_the_accepted_records() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("live"));
        store.record_open(rec("gone"));
        store.record_open(rec("kept-closed"));
        store.record_close("gone", "pty-exit");
        store.record_close("kept-closed", "pty-exit");

        let mut ids: Vec<String> = store
            .records_where_checked(|r| r.state == "open" || r.claude_session_id == "kept-closed")
            .unwrap()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["kept-closed".to_string(), "live".to_string()]);

        let mut every: Vec<String> = store
            .records_where_checked(|_| true)
            .unwrap()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        every.sort();
        let mut all: Vec<String> = store
            .all_records()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        all.sort();
        assert_eq!(every, all);
        assert_eq!(every.len(), 3);
        assert!(store.records_where_checked(|_| false).unwrap().is_empty());

        store.poison_for_test();
        assert!(matches!(
            store.records_where_checked(|_| true),
            Err(RegistryUnavailable)
        ));
        assert!(matches!(
            store.records_where_checked(|_| false),
            Err(RegistryUnavailable)
        ));
    }

    /// `get_checked` keeps apart what `get` collapses: a record, no record,
    /// and a store that cannot be read (a poisoned lock). The third is never
    /// `Ok(None)`, so the transcript-bind door refuses on it rather than
    /// reading the session as unhosted.
    #[test]
    fn get_checked_tells_an_unreadable_store_from_a_missing_record() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        store.record_open(rec("present"));
        assert_eq!(
            store
                .get_checked("present")
                .unwrap()
                .map(|r| r.claude_session_id),
            Some("present".to_string())
        );
        assert!(store.get_checked("absent").unwrap().is_none());

        store.poison_for_test();
        assert_eq!(
            store.get_checked("present").unwrap_err(),
            RecordUnknown::Poisoned
        );
        assert!(
            store.get("present").is_none(),
            "get still collapses an unreadable store to None"
        );
    }

    /// A store whose snapshot was loaded DEGRADED cannot say an id it does not
    /// hold is absent — the load may have lost that very record — so
    /// `get_checked` answers it `Err`, for each of the three degraded shapes.
    /// An id it does hold (loaded, or recorded since) is still `Ok(Some)`, and
    /// every other reader is unchanged (`get` answers `None`).
    #[test]
    fn get_checked_answers_an_unheld_id_unknown_after_a_degraded_load() {
        // A file that is not a JSON object.
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::write(&path, b"[]").unwrap();
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(matches!(
            store.get_checked("absent"),
            Err(RecordUnknown::Degraded(_))
        ));
        assert!(store.get("absent").is_none(), "get is unchanged");
        store.record_open(rec("recorded-since"));
        assert_eq!(
            store
                .get_checked("recorded-since")
                .unwrap()
                .map(|r| r.claude_session_id),
            Some("recorded-since".to_string())
        );
        // A reload from a snapshot that now reads in full is STILL degraded:
        // the marker outlives the bad file. Only maintenance clears it.
        std::fs::write(&path, b"{}").unwrap();
        store.reload_from_disk().unwrap();
        assert!(store.is_load_degraded());
        assert!(matches!(
            store.get_checked("absent"),
            Err(RecordUnknown::Degraded(_))
        ));
        store.clear_degraded_marker().unwrap();
        assert!(!store.is_load_degraded());
        assert!(store.get_checked("absent").unwrap().is_none());
        drop(store);
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(
            store.get_checked("absent").unwrap().is_none(),
            "a cleared marker stays cleared across a reopen"
        );

        // A dropped malformed row: the good row is held, an unheld id is UNKNOWN.
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let good = serde_json::to_value(rec("good")).unwrap();
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({ "good": good, "bad": 42 })).unwrap(),
        )
        .unwrap();
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            store
                .get_checked("good")
                .unwrap()
                .map(|r| r.claude_session_id),
            Some("good".to_string())
        );
        assert!(matches!(
            store.get_checked("bad"),
            Err(RecordUnknown::Degraded(_))
        ));
        assert!(matches!(
            store.get_checked("absent"),
            Err(RecordUnknown::Degraded(_))
        ));

        // A read error: the snapshot path is a directory.
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::create_dir(&path).unwrap();
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(matches!(
            store.get_checked("absent"),
            Err(RecordUnknown::Degraded(_))
        ));

        // The control: an absent snapshot is a fresh install, not degraded.
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        assert!(store.get_checked("absent").unwrap().is_none());
    }

    /// The files a degraded load preserved beside `path`
    /// (`<snapshot>.quarantine-<ms>`).
    fn quarantined(path: &std::path::Path) -> Vec<std::path::PathBuf> {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let mut out: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&format!("{name}.quarantine-"))
            })
            .collect();
        out.sort();
        out
    }

    /// Open `path` (degraded), record a session, COMPACT — which rewrites the
    /// snapshot from the partial map — drop, and reopen. The reopened store
    /// must still answer an unheld id UNKNOWN: the record the first load lost
    /// is not "unhosted" because a compaction happened in between.
    fn degraded_survives_compaction_and_reopen(path: &std::path::Path) {
        let store = SessionLifecycleStore::open(path).unwrap();
        assert!(store.is_load_degraded());
        let marker_before = std::fs::read(degraded_marker_path(path)).unwrap();
        store.record_open(rec("recorded-since"));
        store.compact();
        // The compaction published a CLEAN snapshot of the partial map.
        let on_disk: HashMap<String, TerminalSessionRecord> =
            serde_json::from_slice(&std::fs::read(path).unwrap())
                .expect("the compacted snapshot parses cleanly");
        assert!(on_disk.contains_key("recorded-since"));
        drop(store);
        let store = SessionLifecycleStore::open(path).unwrap();
        assert!(
            store.is_load_degraded(),
            "the compaction rewrote a clean snapshot, and the reopen must not read it as clean"
        );
        assert_eq!(
            std::fs::read(degraded_marker_path(path)).unwrap(),
            marker_before,
            "the first degradation's marker is kept, not rewritten"
        );
        assert_eq!(
            store.get_checked("absent").unwrap_err(),
            RecordUnknown::Degraded(DegradedLoad::FromEarlierLoad),
            "the reopen read the compacted snapshot in full; the marker is an earlier load's"
        );
        assert!(store.get_checked("recorded-since").unwrap().is_some());
    }

    /// M1 (round-2 review): the degraded state is DURABLE. For each degraded
    /// shape the original snapshot is preserved byte-for-byte before the
    /// compaction can overwrite it, and the state survives compaction and a
    /// restart.
    #[test]
    fn a_degraded_load_survives_compaction_and_restart_and_keeps_the_original() {
        // Not a JSON object.
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::write(&path, b"[\"not-an-object\"]").unwrap();
        degraded_survives_compaction_and_reopen(&path);
        let q = quarantined(&path);
        assert_eq!(q.len(), 1, "{q:?}");
        assert_eq!(std::fs::read(&q[0]).unwrap(), b"[\"not-an-object\"]");

        // A dropped malformed row.
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let original = serde_json::to_vec(&serde_json::json!({
            "good": serde_json::to_value(rec("good")).unwrap(),
            "bad": 42,
        }))
        .unwrap();
        std::fs::write(&path, &original).unwrap();
        degraded_survives_compaction_and_reopen(&path);
        let q = quarantined(&path);
        assert_eq!(q.len(), 1, "{q:?}");
        assert_eq!(std::fs::read(&q[0]).unwrap(), original);

        // A read error (the snapshot path is a directory): there are no bytes
        // to copy, so the original is moved aside whole.
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), b"kept").unwrap();
        degraded_survives_compaction_and_reopen(&path);
        let q = quarantined(&path);
        assert_eq!(q.len(), 1, "{q:?}");
        assert_eq!(std::fs::read(q[0].join("inside")).unwrap(), b"kept");
    }

    /// The read-error shape that happens in the field: a snapshot FILE this
    /// process cannot read. It is moved aside (a rename needs no read), and
    /// its bytes survive the compaction untouched.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_snapshot_is_moved_aside_with_its_bytes_intact() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let original = serde_json::to_vec(&serde_json::json!({
            "lost": serde_json::to_value(rec("lost")).unwrap(),
        }))
        .unwrap();
        std::fs::write(&path, &original).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            // Running as a user permissions do not bind (root): no read error
            // can be produced this way.
            eprintln!("skipped: this user can read a mode-000 file");
            return;
        }
        degraded_survives_compaction_and_reopen(&path);
        let q = quarantined(&path);
        assert_eq!(q.len(), 1, "{q:?}");
        std::fs::set_permissions(&q[0], std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&q[0]).unwrap(), original);
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(
            matches!(store.get_checked("lost"), Err(RecordUnknown::Degraded(_))),
            "the record the unreadable snapshot held is UNKNOWN, never unhosted"
        );
    }

    /// A repeat of the same degraded load (the snapshot was never rewritten)
    /// keeps the FIRST marker — its reason and time — and writes no second
    /// quarantine copy of identical bytes.
    #[test]
    fn a_repeated_degraded_load_keeps_the_first_marker_and_one_quarantine() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::write(&path, b"[]").unwrap();
        drop(SessionLifecycleStore::open(&path).unwrap());
        let first = std::fs::read(degraded_marker_path(&path)).unwrap();
        assert!(String::from_utf8_lossy(&first).contains("not a JSON object"));
        std::thread::sleep(std::time::Duration::from_millis(5));
        drop(SessionLifecycleStore::open(&path).unwrap());
        assert_eq!(std::fs::read(degraded_marker_path(&path)).unwrap(), first);
        assert_eq!(quarantined(&path).len(), 1);
    }

    /// The marker is written but the QUARANTINE step fails: the original is
    /// unpreserved, so the snapshot is never overwritten, and the marker
    /// still makes the next open degraded.
    #[test]
    fn a_failed_quarantine_after_the_marker_never_overwrites_the_snapshot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::write(&path, b"[]").unwrap();
        FAIL_QUARANTINE_FOR_TEST.with(|f| f.set(true));
        let store = SessionLifecycleStore::open(&path);
        FAIL_QUARANTINE_FOR_TEST.with(|f| f.set(false));
        let store = store.unwrap();
        assert_eq!(
            store.get_checked("absent").unwrap_err(),
            RecordUnknown::Degraded(DegradedLoad::OnlyCopy)
        );
        assert!(
            degraded_marker_path(&path).is_file(),
            "the marker was written"
        );
        assert!(quarantined(&path).is_empty(), "the quarantine failed");
        store.record_open(rec("recorded-since"));
        store.compact();
        assert_eq!(std::fs::read(&path).unwrap(), b"[]", "never overwritten");
        drop(store);
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store.is_load_degraded());
        assert!(store.get_checked("recorded-since").unwrap().is_some());
    }

    /// Read-error arm, rename branch: a DIRECTORY at the snapshot path cannot
    /// be read or copied, so it is moved aside whole — the snapshot path is
    /// then free, and the moved directory keeps its contents.
    #[test]
    fn an_unreadable_snapshot_directory_is_renamed_aside() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), b"kept").unwrap();
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            store.get_checked("absent").unwrap_err(),
            RecordUnknown::Degraded(DegradedLoad::Quarantined)
        );
        assert!(!path.exists(), "the directory was moved, not copied");
        let q = quarantined(&path);
        assert_eq!(q.len(), 1, "{q:?}");
        assert_eq!(std::fs::read(q[0].join("inside")).unwrap(), b"kept");
    }

    /// Read-error arm, NO rename: a read error that is neither
    /// `PermissionDenied` nor `IsADirectory` (forced through the seam) on a
    /// snapshot that also cannot be copied (a directory) leaves it where it
    /// is, unpreserved — the only copy — and the store never writes it.
    #[test]
    fn another_read_error_leaves_the_snapshot_in_place_and_unwritable() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), b"kept").unwrap();
        FORCE_READ_ERROR_FOR_TEST.with(|f| f.set(Some(std::io::ErrorKind::Interrupted)));
        let store = SessionLifecycleStore::open(&path);
        FORCE_READ_ERROR_FOR_TEST.with(|f| f.set(None));
        let store = store.unwrap();
        assert_eq!(
            store.get_checked("absent").unwrap_err(),
            RecordUnknown::Degraded(DegradedLoad::OnlyCopy)
        );
        assert!(path.is_dir(), "left in place");
        assert!(
            quarantined(&path).is_empty(),
            "no partial quarantine left behind"
        );
        store.record_open(rec("recorded-since"));
        store.compact();
        assert!(path.is_dir(), "never overwritten");
        assert_eq!(std::fs::read(path.join("inside")).unwrap(), b"kept");
    }

    /// A1 (round-5 review): an earlier quarantine that is READ-ONLY (mode
    /// 0444) still dedupes — its fsync goes through a read-only handle — so
    /// the load is Quarantined, never OnlyCopy.
    #[cfg(unix)]
    #[test]
    fn a_read_only_earlier_quarantine_still_counts_as_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let older = path.with_extension("json.quarantine-1");
        std::fs::write(&older, b"[]").unwrap();
        std::fs::set_permissions(&older, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&older).is_ok() {
            // A user permissions do not bind (root) can write a 0444 file, so
            // the read-only case cannot be produced this way.
            eprintln!("skipped: this user can write a mode-0444 file");
            return;
        }
        std::fs::write(&path, b"[]").unwrap();
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            store.get_checked("absent").unwrap_err(),
            RecordUnknown::Degraded(DegradedLoad::Quarantined)
        );
        assert_eq!(
            quarantined(&path),
            vec![older],
            "deduped onto the read-only copy"
        );
    }

    /// `fsync_existing` on an ordinary writable file succeeds on every OS —
    /// the case the quarantine dedupe relies on.
    #[test]
    fn fsync_existing_syncs_a_writable_file() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("plain");
        std::fs::write(&f, b"bytes").unwrap();
        fsync_existing(&f).unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"bytes");
    }

    /// Unix: a file this user may not open for writing (mode 0444) is
    /// fsynced through the read-only fallback.
    #[cfg(unix)]
    #[test]
    fn fsync_existing_falls_back_to_a_read_only_handle_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let f = dir.path().join("read-only");
        std::fs::write(&f, b"bytes").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&f).is_ok() {
            eprintln!("skipped: this user can write a mode-0444 file");
            return;
        }
        fsync_existing(&f).unwrap();
    }

    /// A5 (round-5 review): a copy that fails AFTER creating its destination
    /// removes the partial file it created — no half-written "preserved
    /// original" is left behind.
    #[test]
    fn a_copy_failing_after_create_leaves_no_partial_quarantine() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::write(&path, b"{}").unwrap();
        // The read "fails" with a kind that has no rename fallback, so the
        // copy is the only preservation attempted.
        FORCE_READ_ERROR_FOR_TEST.with(|f| f.set(Some(std::io::ErrorKind::Interrupted)));
        FAIL_COPY_AFTER_CREATE_FOR_TEST.with(|f| f.set(true));
        let store = SessionLifecycleStore::open(&path);
        FAIL_COPY_AFTER_CREATE_FOR_TEST.with(|f| f.set(false));
        FORCE_READ_ERROR_FOR_TEST.with(|f| f.set(None));
        let store = store.unwrap();
        assert!(
            quarantined(&path).is_empty(),
            "the partial copy was removed"
        );
        assert_eq!(
            store.get_checked("absent").unwrap_err(),
            RecordUnknown::Degraded(DegradedLoad::OnlyCopy)
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"{}", "left in place");
    }

    /// A copy whose destination name is already TAKEN is a failed
    /// preservation, and the existing file is not removed.
    #[test]
    fn a_quarantine_name_collision_is_a_failed_preservation() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"someone else's").unwrap();
        assert!(matches!(
            copy_synced(&src, &dst),
            Err(CopyFailure::Collision(_))
        ));
        assert_eq!(std::fs::read(&dst).unwrap(), b"someone else's");
    }

    /// The quarantine dedupe compares BYTES: an earlier quarantine holding
    /// different bytes is not a copy of this snapshot, so a second one is
    /// written.
    #[test]
    fn a_quarantine_of_different_bytes_does_not_dedupe() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let older = path.with_extension("json.quarantine-1");
        std::fs::write(&older, b"[\"older\"]").unwrap();
        std::fs::write(&path, b"[]").unwrap();
        drop(SessionLifecycleStore::open(&path).unwrap());
        let q = quarantined(&path);
        assert_eq!(q.len(), 2, "{q:?}");
        assert!(q.iter().any(|f| std::fs::read(f).unwrap() == b"[]"));
        assert_eq!(std::fs::read(&older).unwrap(), b"[\"older\"]");
    }

    /// `reload_from_disk` on an unpreserved snapshot neither rewrites it nor
    /// truncates the WAL — the WAL is the only durable record of the state.
    #[test]
    fn reload_of_an_unpreserved_snapshot_keeps_the_wal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::write(&path, b"[]").unwrap();
        std::fs::create_dir(degraded_marker_path(&path)).unwrap();
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("recorded-since"));
        let wal = wal_path_for(&path);
        let wal_before = std::fs::read(&wal).unwrap();
        assert!(
            !wal_before.is_empty(),
            "precondition: the mutation reached the WAL"
        );
        store.reload_from_disk().unwrap();
        assert_eq!(std::fs::read(&wal).unwrap(), wal_before, "the WAL is kept");
        assert_eq!(std::fs::read(&path).unwrap(), b"[]", "never overwritten");
        assert!(store.get_checked("recorded-since").unwrap().is_some());
    }

    /// A4 (reviewer): when a degraded load cannot PRESERVE the original (here
    /// the marker cannot be written, because a directory sits at its path),
    /// the store never writes over the snapshot — a compaction keeps the WAL
    /// and leaves the original bytes exactly as they were.
    #[test]
    fn an_unpreserved_degraded_snapshot_is_never_overwritten() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::write(&path, b"[]").unwrap();
        std::fs::create_dir(path.with_extension("json.degraded")).unwrap();
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("recorded-since"));
        store.compact();
        assert_eq!(std::fs::read(&path).unwrap(), b"[]");
        assert!(quarantined(&path).is_empty());
        drop(store);
        // The WAL kept the mutation.
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store.get_checked("recorded-since").unwrap().is_some());
        assert!(matches!(
            store.get_checked("absent"),
            Err(RecordUnknown::Degraded(_))
        ));
    }

    // ── Write-ahead log (Phase 6, B1) ───────────────────────────────────────
    //
    // A mutation costs ONE appended delta line instead of a whole-map JSON
    // rewrite. These prove the three properties that buys us nothing without:
    // deltas survive a reopen, a torn tail loses only the uncommitted line, and
    // compaction is idempotent against replay.

    fn sdd(tenant: Option<&str>) -> SpawnDeviceDefault {
        SpawnDeviceDefault {
            tenant_id: tenant.map(str::to_string),
            unresolvable: false,
        }
    }

    /// W-B (plan 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential):
    /// the spawn-time device default is written onto a record THIS spawn created,
    /// survives a reopen (a runner restart), and is never replaced — not by a
    /// second stamp, not by a re-record, and not by a restore re-spawn whose
    /// record pre-dates it.
    #[test]
    fn the_spawn_device_default_is_recorded_once_and_survives_a_restart() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            let before_spawn = Utc::now().timestamp_millis();
            store.record_open(rec("sess-spawn"));
            assert!(store.record_spawn_device_default(
                "term-abc",
                sdd(Some("tenant-a")),
                before_spawn
            ));
            // A later stamp (a restore-time default) never overwrites it.
            assert!(!store.record_spawn_device_default(
                "term-abc",
                sdd(Some("tenant-b")),
                before_spawn
            ));
            // Nor does a re-record carrying nothing.
            store.record_open(rec("sess-spawn"));
        }
        let reopened = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            reopened.get("sess-spawn").unwrap().spawn_device_default,
            Some(sdd(Some("tenant-a"))),
            "the value of the SPAWN must survive a restart"
        );
    }

    /// Plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`
    /// Phase 6 (review r1, M2/L3): `set_resume_flags` writes only a `startup`
    /// report, only onto an open record on the reporting terminal, only once,
    /// and never creates a record; `record_open` and a reopen keep the flags.
    #[test]
    fn set_resume_flags_startup_only_terminal_match_first_write_wins_never_creates() {
        use crate::session::resume_argv::ResumeFlags;
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        let flags = |f: &[&str]| ResumeFlags::Replay {
            flags: f.iter().map(|s| s.to_string()).collect(),
        };
        let term = rec("sess-f").terminal_id;

        assert_eq!(
            store.set_resume_flags("sess-f", &term, Some("startup"), flags(&["--verbose"])),
            ResumeFlagsWrite::NoOpenRecordOnTerminal,
            "never creates a record"
        );
        assert!(store.get("sess-f").is_none());

        store.record_open(rec("sess-f"));
        assert_eq!(
            store.set_resume_flags("sess-f", "other-term", Some("startup"), flags(&["--ide"])),
            ResumeFlagsWrite::NoOpenRecordOnTerminal,
            "only the reporting terminal's record"
        );

        assert_eq!(
            store.set_resume_flags(
                "sess-f",
                &term,
                Some("startup"),
                flags(&["--model", "opus"])
            ),
            ResumeFlagsWrite::Written
        );
        assert_eq!(
            store.set_resume_flags("sess-f", &term, Some("startup"), flags(&["--ide"])),
            ResumeFlagsWrite::AlreadySet,
            "first write wins"
        );
        assert_eq!(
            store.get("sess-f").unwrap().resume_flags,
            Some(flags(&["--model", "opus"]))
        );

        // A re-record carries no flags and must not erase them.
        store.record_open(rec("sess-f"));
        assert_eq!(
            store.get("sess-f").unwrap().resume_flags,
            Some(flags(&["--model", "opus"]))
        );
        // Durable across a reopen of the store.
        drop(store);
        let reopened = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            reopened.get("sess-f").unwrap().resume_flags,
            Some(flags(&["--model", "opus"]))
        );

        // A FIRST report that is not a startup closes the slot: a later
        // (spoofed) startup cannot fill it (review r2, N4).
        for (n, source) in [None, Some("resume"), Some("clear"), Some("compact")]
            .into_iter()
            .enumerate()
        {
            let id = format!("sess-r{n}");
            reopened.record_open(rec(&id));
            assert_eq!(
                reopened.set_resume_flags(&id, &term, source, flags(&["--ide"])),
                ResumeFlagsWrite::ClosedNotStartup,
                "{source:?}"
            );
            assert_eq!(
                reopened.get(&id).unwrap().resume_flags,
                Some(ResumeFlags::Refused {
                    reason: CLOSED_NOT_STARTUP.into()
                })
            );
            assert_eq!(
                reopened.set_resume_flags(&id, &term, Some("startup"), flags(&["--ide"])),
                ResumeFlagsWrite::AlreadySet
            );
        }
        // A startup with no argv leaves the slot open for the hook's POST.
        reopened.record_open(rec("sess-shim"));
        assert_eq!(
            reopened.close_resume_flags("sess-shim", &term, Some("startup")),
            ResumeFlagsWrite::NoOpenRecordOnTerminal
        );
        assert_eq!(reopened.get("sess-shim").unwrap().resume_flags, None);
        assert_eq!(
            reopened.close_resume_flags("sess-shim", &term, Some("resume")),
            ResumeFlagsWrite::ClosedNotStartup
        );

        // A closed record is not written either.
        reopened.record_open(rec("sess-closed"));
        reopened.record_close("sess-closed", "explicit");
        assert_eq!(
            reopened.set_resume_flags("sess-closed", &term, Some("startup"), flags(&["--ide"])),
            ResumeFlagsWrite::NoOpenRecordOnTerminal
        );
    }

    /// A record that existed BEFORE the spawn (a resume / boot restore of an
    /// older session, possibly one that predates the field) is not stamped with
    /// the default read now: that is the restore-time default, and it stays
    /// unrecorded rather than wrong.
    #[test]
    fn a_restore_re_spawn_never_stamps_a_pre_existing_record() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        store.record_open(rec("sess-old"));
        let spawn_after_the_record = Utc::now().timestamp_millis() + 60_000;
        assert!(!store.record_spawn_device_default(
            "term-abc",
            sdd(Some("tenant-restore-time")),
            spawn_after_the_record
        ));
        assert_eq!(store.get("sess-old").unwrap().spawn_device_default, None);
    }

    /// The row the tenancy report reads is often NOT the seam's provisional row
    /// but the one an account launcher's typed `claude --session-id` creates on
    /// the same terminal. A brand-new record inherits the terminal's recorded
    /// spawn default; a record that already existed does not.
    #[test]
    fn a_new_record_on_the_terminal_inherits_the_recorded_spawn_default() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let before = Utc::now().timestamp_millis();
        store.record_open(rec("seam-row"));
        assert!(store.record_spawn_device_default("term-abc", sdd(None), before));
        store.record_open(rec("launcher-row"));
        assert_eq!(
            store.get("launcher-row").unwrap().spawn_device_default,
            Some(sdd(None)),
            "recorded-with-no-default is inherited as recorded, not as absent"
        );

        let mut elsewhere = rec("older-session");
        elsewhere.terminal_id = "term-other".to_string();
        store.record_open(elsewhere.clone());
        elsewhere.terminal_id = "term-abc".to_string();
        store.record_open(elsewhere);
        assert_eq!(
            store.get("older-session").unwrap().spawn_device_default,
            None,
            "a pre-existing record re-bound to the terminal is a resume, not this spawn"
        );
    }

    /// A pane row for the resolver tests below, on `term-abc`.
    fn pane_row(id: &str, confirmed_at: Option<i64>) -> TerminalSessionRecord {
        TerminalSessionRecord::bound_to_pane(
            id,
            "C:/cfg",
            ORIGIN_AUTHORITATIVE,
            confirmed_at,
            PaneBinding {
                terminal_id: "term-abc".to_string(),
                working_dir: Some("C:/repo".to_string()),
                page_id: "default".to_string(),
                zone_index: 2,
                title: None,
            },
        )
    }

    /// Review r7 A1 / r9 A2: a pane spawned CHOOSING tenant B on a device
    /// whose default is A. Every later id on that single-session pane — the
    /// SessionStart hook's row, the binder's `bound_to_pane` row, a `/clear`
    /// successor — inherits the pane's chosen tenant B and its spawn default A
    /// (every carrier on the pane agrees), so the session resolves to B even
    /// where the pane's coord slot names no tenant (`None` data plane: the
    /// create window before the bind, a failed registration, a holder-adopted
    /// pane before its re-bind), and also where it names B.
    ///
    /// Mutation checks: dropping the tenant inherit leaves the hook row's
    /// `tenant_id` None and, with no data plane, its owner resolves to A —
    /// the stamp assertion and the `None` owner assertion fail.
    #[test]
    fn a_new_id_on_a_pane_spawned_for_b_resolves_b_with_or_without_a_data_plane() {
        use crate::auth::{BindingTenantRead, TenantScope};
        use crate::session::duplicate_hosts::{session_owner, SessionOwner};
        const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
        const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
        let (a, b) = (
            uuid::Uuid::parse_str(A).unwrap(),
            uuid::Uuid::parse_str(B).unwrap(),
        );
        let live_default_a = BindingTenantRead::Bound(a);
        let resolves_b = |row: &TerminalSessionRecord, what: &str| {
            assert_eq!(
                row.tenant_id.as_deref(),
                Some(B),
                "{what}: the pane's tenant"
            );
            assert_eq!(
                row.spawn_device_default,
                Some(sdd(Some(A))),
                "{what}: the pane's spawn default"
            );
            for data_plane in [
                None,
                Some(TenantScope::Owned(b)),
                Some(TenantScope::Unresolved),
            ] {
                assert_eq!(
                    session_owner(row, data_plane, live_default_a),
                    SessionOwner::Known(b),
                    "{what}: B with data plane {data_plane:?}, never the default A"
                );
            }
        };

        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let before = Utc::now().timestamp_millis();
        let mut spawn_row = rec("spawn-row");
        spawn_row.tenant_id = Some(B.to_string());
        store.record_open(spawn_row);
        assert!(store.record_spawn_device_default("term-abc", sdd(Some(A)), before));

        // The SessionStart hook's row: a new id carrying neither.
        store.record_open(rec("hook-row"));
        resolves_b(&store.get("hook-row").unwrap(), "hook row");
        // The binder's row, built by `bound_to_pane`.
        store.record_open(pane_row("binder-row", None));
        resolves_b(&store.get("binder-row").unwrap(), "binder row");
        // A row bringing its own tenant keeps it.
        let mut own = rec("own-tenant-row");
        own.tenant_id = Some(A.to_string());
        store.record_open(own);
        assert_eq!(
            store.get("own-tenant-row").unwrap().tenant_id.as_deref(),
            Some(A)
        );

        // A `/clear` successor through the confirmed re-bind.
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let before = Utc::now().timestamp_millis();
        let mut confirmed = pane_row("pred-row", Some(1));
        confirmed.tenant_id = Some(B.to_string());
        store.record_open(confirmed);
        assert!(store.record_spawn_device_default("term-abc", sdd(Some(A)), before));
        assert!(matches!(
            store.open_successor_if_unchanged("pred-row", pane_row("clear-succ", Some(2)), None),
            crate::session::session_lifecycle_store::SuccessorOutcome::Opened(_)
        ));
        resolves_b(&store.get("clear-succ").unwrap(), "/clear successor");
    }

    /// The data plane of a real pane fixture: a `TerminalManager` pane bound
    /// (`bind_coord_session`) to a registry row stamped `tenant` — the pane's
    /// spawn registration — read through `coord_session_id` and the
    /// registry's `tenant_scope_of_with` (the only injected read is the
    /// credential store: a device bound to every tenant). Returns the scope
    /// and the fixture's guards, which must outlive the reads.
    fn pane_slot_data_plane(
        tenant: uuid::Uuid,
    ) -> (
        Option<crate::auth::TenantScope>,
        (crate::test_env::IsolatedAmbient, tempfile::TempDir),
    ) {
        let amb = crate::test_env::isolated_ambient();
        let reg_dir = tempdir().unwrap();
        let (registry, _outbox) = crate::session::coord_identity::tests::registry(reg_dir.path());
        let mut spawn_intent = crate::session::coord_identity::tests::intent();
        spawn_intent.tenant_id = Some(tenant);
        let slot = registry
            .register_external_with_lineage(spawn_intent, None, None)
            .unwrap();
        let tm = crate::terminal::TerminalManager::new();
        let pane = std::sync::Arc::new(crate::terminal::session::tests::make_test_session_with_id(
            "term-abc",
        ));
        tm.insert_for_test("term-abc", pane.clone());
        tm.bind_coord_session(&pane, slot);
        let data_plane = crate::commands::session_info::data_plane_scope_of_row_with(
            tm.get("term-abc").and_then(|t| t.coord_session_id()),
            |id| registry.tenant_scope_of_with(id, &|_| true),
        );
        (data_plane, (amb, reg_dir))
    }

    /// Review r8 A1 / r9 A1+A4 / r10 A1: two open, confirmed rows on one pane
    /// that are BOTH this pane's (each opened brand-new on it, so each
    /// donates) — P (chose B, spawned under default A) and X (chose C) — then
    /// `/clear` opens Y.
    ///
    /// The donors disagree on the tenant, so by the unanimity rule Y inherits
    /// NEITHER field, whatever order the HashMap yields them in (repeated over
    /// fresh stores, each with its own hash seed) — not even when X's spawn
    /// default is also A, where a per-field rule would hand Y that default
    /// alone. Y's owner is then the pane's data plane: derived from a real
    /// pane fixture (see [`pane_slot_data_plane`]) bound to P's registration
    /// in B, it resolves to B, the tenancy report's answer (a typed
    /// `claude --resume` never re-binds the slot; only the create doors bind).
    /// With NO data plane (an unbound slot) it is not recorded — never the
    /// default A that neither session chose.
    ///
    /// Mutation checks: Y's `tenant_id == None` assertion is what catches a
    /// revived first-in-order inheritance (it stamps B or C by hash order);
    /// a per-field rule fails the `spawn_device_default == None` assertion of
    /// the shared-default round, and its owner resolves to A.
    #[test]
    fn a_clear_on_a_pane_with_two_disagreeing_donors_inherits_nothing() {
        use crate::auth::BindingTenantRead;
        use crate::session::duplicate_hosts::{session_owner, SessionOwner};
        const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
        const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
        const C: &str = "cccccccc-0000-4000-8000-000000000003";
        const D: &str = "dddddddd-0000-4000-8000-000000000004";
        let parse = |t: &str| uuid::Uuid::parse_str(t).unwrap();
        let live_default_a = BindingTenantRead::Bound(parse(A));
        let (slot_b, _fixture) = pane_slot_data_plane(parse(B));
        assert_eq!(slot_b, Some(crate::auth::TenantScope::Owned(parse(B))));

        for x_default in [D, A] {
            for round in 0..16 {
                let what = format!("X default {x_default}, round {round}");
                let dir = tempdir().unwrap();
                let store =
                    SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
                let mut p = pane_row("p-row", Some(1));
                p.tenant_id = Some(B.to_string());
                p.spawn_device_default = Some(sdd(Some(A)));
                store.record_open(p);
                // X opens brand-new on the pane provisionally (a confirmed
                // incoming would retire P as a superseded run) and its
                // SessionStart hook then confirms it — `confirm_session`
                // retires nothing, so both rows stay open and confirmed.
                let mut x = rec("x-row");
                x.tenant_id = Some(C.to_string());
                x.spawn_device_default = Some(sdd(Some(x_default)));
                store.record_open(x);
                store.confirm_session("x-row");
                for id in ["p-row", "x-row"] {
                    let row = store.get(id).unwrap();
                    assert_eq!(row.state, "open", "{what}: {id} open");
                    assert!(row.confirmed_at.is_some(), "{what}: {id} confirmed");
                }

                // `/clear`: the SessionStart hook's row for the new id Y.
                store.record_open(rec("y-row"));
                let y = store.get("y-row").unwrap();
                assert_eq!(
                    y.tenant_id, None,
                    "{what}: no tenant from disagreeing donors"
                );
                assert_eq!(
                    y.spawn_device_default, None,
                    "{what}: no spawn default either while the tenants disagree"
                );
                assert_eq!(
                    session_owner(&y, slot_b, live_default_a),
                    SessionOwner::Known(parse(B)),
                    "{what}: Y resolves to the pane's slot, P's B"
                );
                assert_eq!(
                    session_owner(&y, None, live_default_a),
                    SessionOwner::NotRecorded,
                    "{what}: with no data plane Y's owner is not recorded, never A"
                );
            }
        }
    }

    /// Review r11 A3: the donor mark is PERSISTED. A pane's pin (B, A) is
    /// written; a fresh store opened over the same snapshot + WAL (a runner
    /// restart; a holder adoption keeps the terminal id) still has it as the
    /// pane's donor, so a new id on the old terminal inherits B and A. A
    /// record serialized without the field reads unmarked; a marked one
    /// round-trips it. A record that moves to another terminal loses it.
    ///
    /// Mutation checks: making the field `#[serde(skip)]` (in-memory only)
    /// leaves the new id with no tenant after the reopen; keeping the mark
    /// across `rebind_terminal` fails the moved-record assertion.
    #[test]
    fn the_donor_mark_survives_a_reopen_and_is_lost_on_a_move() {
        const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
        const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        {
            let store = SessionLifecycleStore::open(path.clone()).unwrap();
            let mut pin = rec("pin-row");
            pin.tenant_id = Some(B.to_string());
            pin.spawn_device_default = Some(sdd(Some(A)));
            store.record_open(pin);
            assert_eq!(
                store
                    .get("pin-row")
                    .unwrap()
                    .pane_native_terminal
                    .as_deref(),
                Some("term-abc")
            );
        }
        let store = SessionLifecycleStore::open(path).unwrap();
        assert_eq!(
            store
                .get("pin-row")
                .unwrap()
                .pane_native_terminal
                .as_deref(),
            Some("term-abc"),
            "the mark reloads from disk"
        );
        store.record_open(rec("after-restart"));
        let n = store.get("after-restart").unwrap();
        assert_eq!(n.tenant_id.as_deref(), Some(B));
        assert_eq!(n.spawn_device_default, Some(sdd(Some(A))));

        // Serialization: None is not written; a record written before the
        // field (a literal legacy row, which never had the key) reads
        // unmarked; a marked one round-trips.
        assert!(
            serde_json::to_value(rec("unmarked"))
                .unwrap()
                .get("paneNativeTerminal")
                .is_none(),
            "None is not written"
        );
        let legacy: TerminalSessionRecord = serde_json::from_value(serde_json::json!({
            "claudeSessionId": "legacy",
            "pageId": "default",
            "zoneIndex": 0,
            "terminalId": "term-abc",
            "openedAt": 1,
            "lastSeenAt": 1,
            "state": "open",
            "tenantId": B,
        }))
        .unwrap();
        assert_eq!(legacy.pane_native_terminal, None);
        let marked = store.get("pin-row").unwrap();
        let back: TerminalSessionRecord =
            serde_json::from_value(serde_json::to_value(&marked).unwrap()).unwrap();
        assert_eq!(back.pane_native_terminal.as_deref(), Some("term-abc"));

        // A move clears it.
        store.rebind_terminal("pin-row", "term-elsewhere", 2);
        assert_eq!(store.get("pin-row").unwrap().pane_native_terminal, None);
    }

    /// Review r12 A3: `bound_this_process` is process-scoped and describes the
    /// map it was taken over, so `reload_from_disk` — which replaces that map
    /// — clears it, while the record (and its persisted donor mark) reloads.
    ///
    /// Mutation check: dropping the clear from `reload_from_disk` leaves the
    /// reloaded record bound.
    #[test]
    fn a_reload_clears_the_bound_by_this_process_marks() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        store.record_open(rec("bound-row"));
        assert!(store.bound_by_this_process("bound-row"));
        store.reload_from_disk().unwrap();
        let reloaded = store.get("bound-row").expect("the record reloads");
        assert_eq!(reloaded.pane_native_terminal.as_deref(), Some("term-abc"));
        assert!(
            !store.bound_by_this_process("bound-row"),
            "the bound mark does not"
        );
    }

    /// Review r13 A1: what makes a resumed session its pane's donor is the
    /// pane noted as CREATED to run it, never the restore marker, which names
    /// no pane. With a fresh marker and no note, or a note naming another
    /// pane, nothing is marked; the noted pane is. The note is keyed by
    /// session, so it is taken for a record that is closed (or absent) when
    /// the tab is created, and a later note replaces it.
    ///
    /// Mutation checks: marking on the fresh marker marks the first open;
    /// dropping the terminal comparison marks the second; a note that needs
    /// an open record is lost for the closed one; a mark that does not
    /// consume the note, a consume that ignores which tab the note names, or
    /// a retain that keeps a closed tab's note, fails the last assertions.
    #[test]
    fn only_the_pane_noted_as_created_for_a_session_makes_it_a_donor() {
        // This test's store writes reach `workspace_paths::workspace_root`,
        // which reads settings (the env-write gate refused it unguarded).
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let mark = |terminal: &str| {
            crate::commands::terminal::mark_created_pane_native(&store, "x-sid", terminal, "test")
        };
        let mut x = rec("x-sid");
        x.terminal_id = "term-old".to_string();
        store.record_open(x);
        store.record_close("x-sid", "exited");
        store.note_pane_created_for("absent-sid", "term-any");
        assert!(store.pane_created_for("absent-sid", "term-any"));

        // A fresh marker on a re-opened record, with no pane noted.
        let mut reopened = rec("x-sid");
        reopened.terminal_id = "term-zone".to_string();
        store.record_open(reopened);
        store.mark_restore_pending("x-sid", true);
        assert!(!mark("term-zone"), "a fresh marker alone marks nothing");
        assert_eq!(store.get("x-sid").unwrap().pane_native_terminal, None);

        // Noted for another pane (taken while the record was closed).
        store.record_close("x-sid", "exited");
        store.note_pane_created_for("x-sid", "term-created");
        let mut on_zone = rec("x-sid");
        on_zone.terminal_id = "term-zone".to_string();
        store.record_open(on_zone);
        assert!(!mark("term-zone"), "not the pane created for it");
        assert_eq!(store.get("x-sid").unwrap().pane_native_terminal, None);

        // The noted pane.
        let mut on_created = rec("x-sid");
        on_created.terminal_id = "term-created".to_string();
        store.record_open(on_created);
        assert!(mark("term-created"));
        assert_eq!(
            store.get("x-sid").unwrap().pane_native_terminal.as_deref(),
            Some("term-created")
        );

        assert!(
            !store.pane_created_for("x-sid", "term-created"),
            "the mark consumed the note"
        );

        // A later note replaces the earlier one.
        store.note_pane_created_for("x-sid", "term-created");
        store.note_pane_created_for("x-sid", "term-newer");
        assert!(!store.pane_created_for("x-sid", "term-created"));
        assert!(store.pane_created_for("x-sid", "term-newer"));

        // Consuming a note checks the tab it names (review r15 A3): a note
        // for another tab survives; the matching one goes.
        store.forget_pane_created_for("x-sid", "term-created");
        assert!(
            store.pane_created_for("x-sid", "term-newer"),
            "another tab's note"
        );
        store.forget_pane_created_for("x-sid", "term-newer");
        assert!(!store.pane_created_for("x-sid", "term-newer"));
        store.note_pane_created_for("x-sid", "term-newer");

        // A note whose tab closed is dropped (review r14 A1).
        store.note_pane_created_for("y-sid", "term-closed");
        assert_eq!(store.retain_created_panes(|t| t != "term-closed"), 1);
        assert!(!store.pane_created_for("y-sid", "term-closed"));
        assert!(store.pane_created_for("x-sid", "term-newer"));
    }

    /// Review r10 A2: a RESUMED session's re-opened record never donates —
    /// its tenant is the one ITS spawn chose, not this pane's.
    ///
    /// - One row: the pane's first `claude` is a typed `claude --resume X`.
    ///   X's existing record (chose C) re-opens on the pane confirmed, and the
    ///   hook's open supersedes the unconfirmed seam pin (B, A). A `/clear` Y
    ///   then has no donor: it inherits nothing and resolves through the
    ///   pane's slot to B (not recorded without one) — never X's C.
    /// - Two rows: the pane's own confirmed row P (B, A) stays open beside the
    ///   resumed X. P is the only donor, so Y inherits B and A and resolves to
    ///   B with or without the slot — the same answer as the one-row state.
    ///
    /// Mutation check: letting every open row donate hands Y C in the
    /// one-row state (it outranks the slot), and disagreement — nothing — in
    /// the two-row state; both fail.
    #[test]
    fn a_resumed_record_never_donates_its_tenant_to_a_new_id_on_the_pane() {
        use crate::auth::BindingTenantRead;
        use crate::session::duplicate_hosts::{session_owner, SessionOwner};
        const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
        const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
        const C: &str = "cccccccc-0000-4000-8000-000000000003";
        const D: &str = "dddddddd-0000-4000-8000-000000000004";
        let parse = |t: &str| uuid::Uuid::parse_str(t).unwrap();
        let live_default_a = BindingTenantRead::Bound(parse(A));
        let (slot_b, _fixture) = pane_slot_data_plane(parse(B));
        // X as an EXISTING record: opened on an earlier pane, then closed.
        let existing_x = |store: &SessionLifecycleStore| {
            let mut x = rec("x-row");
            x.terminal_id = "term-old".to_string();
            x.tenant_id = Some(C.to_string());
            x.spawn_device_default = Some(sdd(Some(D)));
            store.record_open(x);
            store.record_close("x-row", "exited");
        };

        for round in 0..8 {
            // One row.
            let dir = tempdir().unwrap();
            let store =
                SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
            existing_x(&store);
            let mut pin = rec("pin-row");
            pin.origin = Some(ORIGIN_AUTHORITATIVE.to_string());
            pin.tenant_id = Some(B.to_string());
            pin.spawn_device_default = Some(sdd(Some(A)));
            store.record_open(pin);
            let mut resumed = rec("x-row");
            resumed.confirmed_at = Some(5);
            store.record_open(resumed);
            assert_eq!(
                store.get("pin-row").unwrap().state,
                "closed",
                "round {round}"
            );
            let x = store.get("x-row").unwrap();
            assert_eq!(
                (
                    x.state.as_str(),
                    x.terminal_id.as_str(),
                    x.tenant_id.as_deref()
                ),
                ("open", "term-abc", Some(C)),
                "round {round}: X re-opened on the pane with its own tenant"
            );
            store.record_open(rec("y-row"));
            let y = store.get("y-row").unwrap();
            assert_eq!(
                (y.tenant_id.as_deref(), y.spawn_device_default.as_ref()),
                (None, None),
                "round {round}: one row — no donor, nothing inherited"
            );
            assert_eq!(
                session_owner(&y, slot_b, live_default_a),
                SessionOwner::Known(parse(B)),
                "round {round}: one row — the pane's slot B, never X's C"
            );
            assert_eq!(
                session_owner(&y, None, live_default_a),
                SessionOwner::NotRecorded,
                "round {round}: one row, no slot — not recorded"
            );

            // Two rows.
            let dir = tempdir().unwrap();
            let store =
                SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
            existing_x(&store);
            let mut p = pane_row("p-row", Some(1));
            p.tenant_id = Some(B.to_string());
            p.spawn_device_default = Some(sdd(Some(A)));
            store.record_open(p);
            store.record_open(rec("x-row"));
            store.confirm_session("x-row");
            for id in ["p-row", "x-row"] {
                let row = store.get(id).unwrap();
                assert_eq!(
                    (row.state.as_str(), row.terminal_id.as_str()),
                    ("open", "term-abc"),
                    "round {round}: {id}"
                );
            }
            store.record_open(rec("y-row"));
            let y = store.get("y-row").unwrap();
            assert_eq!(
                (y.tenant_id.as_deref(), y.spawn_device_default.clone()),
                (Some(B), Some(sdd(Some(A)))),
                "round {round}: two rows — only P donates"
            );
            for slot in [slot_b, None] {
                assert_eq!(
                    session_owner(&y, slot, live_default_a),
                    SessionOwner::Known(parse(B)),
                    "round {round}: two rows — B with slot {slot:?}"
                );
            }
        }
    }

    /// A mutation is durable via the WAL alone — no compaction needed — and the
    /// JSON snapshot has NOT been rewritten (that is the whole O(1) point).
    #[test]
    fn wal_makes_a_mutation_durable_without_rewriting_the_snapshot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let wal = wal_path_for(&path);

        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            store.record_open(rec("sess-wal"));
            assert!(wal.exists(), "the mutation must have landed in the WAL");
            let snapshot = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(
                !snapshot.contains("sess-wal"),
                "the whole-map snapshot must NOT be rewritten per mutation — that is the \
                 O(total sessions) cost this replaces (snapshot was: {snapshot})"
            );
        }

        let reopened = SessionLifecycleStore::open(&path).unwrap();
        assert!(
            reopened.get("sess-wal").is_some(),
            "a WAL-only mutation must survive a reopen"
        );
    }

    /// Every mutation kind round-trips through the WAL, including the two that
    /// DELETE (`remove_session`, `rekey_session`) — a replay that only ever
    /// upserts would resurrect them.
    #[test]
    fn wal_replays_upserts_removals_and_rekeys_in_order() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            store.record_open(rec("keep"));
            store.record_open(rec("drop"));
            store.record_open(rec("old-id"));
            store.remove_session("drop");
            store.rekey_session("old-id", "new-id");
            store.update_title_by_terminal("term-abc", "renamed");
        }
        let reopened = SessionLifecycleStore::open(&path).unwrap();
        assert!(reopened.get("keep").is_some());
        assert!(
            reopened.get("drop").is_none(),
            "a Remove delta must survive replay"
        );
        assert!(reopened.get("old-id").is_none(), "the rekey source is gone");
        assert!(
            reopened.get("new-id").is_some(),
            "the rekey target is there"
        );
    }

    /// CRASH SAFETY. A process killed mid-append leaves a partial final line.
    /// Every line before it is committed and must be replayed; the partial one
    /// was never committed and must be dropped — not fatal, and not silently
    /// half-parsed.
    #[test]
    fn torn_wal_tail_drops_only_the_uncommitted_line() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let wal = wal_path_for(&path);
        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            store.record_open(rec("committed-1"));
            let mut r = rec("committed-2");
            r.terminal_id = "term-two".to_string();
            store.record_open(r);
        }
        // Append a HALF-written third delta: valid prefix, no newline.
        let torn = serde_json::to_string(&LifecycleDelta::Upsert {
            rec: Box::new(rec("torn")),
        })
        .unwrap();
        let mut f = std::fs::OpenOptions::new().append(true).open(&wal).unwrap();
        f.write_all(&torn.as_bytes()[..torn.len() / 2]).unwrap();
        drop(f);

        let reopened = SessionLifecycleStore::open(&path).unwrap();
        assert!(
            reopened.get("committed-1").is_some() && reopened.get("committed-2").is_some(),
            "a torn tail must not cost the committed records before it"
        );
        assert!(
            reopened.get("torn").is_none(),
            "an unterminated tail line was never committed and must be dropped"
        );
        // The damaged log is folded into a clean snapshot on open, so the NEXT
        // append can never be concatenated onto the partial line.
        assert_eq!(
            std::fs::read_to_string(&wal).unwrap(),
            "",
            "a damaged WAL must be compacted away at open"
        );
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("committed-1"));
    }

    /// A complete-but-unparsable delta (schema drift, media corruption) costs
    /// only itself — the same fail-soft rule `load_map` applies to the snapshot.
    #[test]
    fn malformed_wal_line_drops_only_that_delta() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let wal = wal_path_for(&path);
        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            store.record_open(rec("before"));
        }
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&wal).unwrap();
            writeln!(f, "{{\"op\":\"upsert\",\"rec\":\"not a record\"}}").unwrap();
            let mut r = rec("after");
            r.terminal_id = "term-after".to_string();
            let good = serde_json::to_string(&LifecycleDelta::Upsert { rec: Box::new(r) }).unwrap();
            writeln!(f, "{good}").unwrap();
        }
        let reopened = SessionLifecycleStore::open(&path).unwrap();
        assert!(reopened.get("before").is_some());
        assert!(
            reopened.get("after").is_some(),
            "a bad line must not abort the replay of the good ones after it"
        );
    }

    /// Compaction publishes the snapshot BEFORE truncating the WAL, so the
    /// crash window replays deltas the snapshot already holds. Replay is
    /// last-writer-wins per key, so that is a no-op — prove it.
    #[test]
    fn replaying_a_wal_the_snapshot_already_contains_is_idempotent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let wal = wal_path_for(&path);
        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            store.record_open(rec("sess-x"));
            let before = std::fs::read_to_string(&wal).unwrap();
            store.compact();
            // Simulate the crash window: snapshot written + renamed, WAL not
            // yet truncated.
            std::fs::write(&wal, before).unwrap();
        }
        let reopened = SessionLifecycleStore::open(&path).unwrap();
        let all = reopened.all_records();
        assert_eq!(all.len(), 1, "a replayed-twice record must not duplicate");
        assert_eq!(all[0].claude_session_id, "sess-x");
    }

    /// The WAL is bounded: past [`WAL_COMPACT_APPENDS`] the store folds it into
    /// the snapshot on its own, so boot replay cost stays bounded no matter how
    /// long the runner has been up.
    #[test]
    fn wal_compacts_itself_past_the_append_bound() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let wal = wal_path_for(&path);
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("sess-touch"));
        for _ in 0..WAL_COMPACT_APPENDS {
            store.touch("sess-touch");
        }
        assert!(
            std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0) < 4096,
            "the WAL must have been folded into the snapshot, not grown without bound"
        );
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("sess-touch"));
    }

    /// Idle compaction: the liveness poll's heartbeat folds a dirty WAL into
    /// the snapshot, so an idle runner converges without any mutation paying an
    /// O(N) rewrite.
    #[test]
    fn heartbeat_folds_a_dirty_wal_into_the_snapshot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let wal = wal_path_for(&path);
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("sess-hb"));
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);
        store.snapshot_heartbeat();
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        assert!(std::fs::read_to_string(&path).unwrap().contains("sess-hb"));
    }

    /// The `terminal_id -> claude_session_id` reverse index that the enriched
    /// `terminal_list` (`sessionIdsByTerminal`) relies on to re-attach
    /// `claudeSessionId` to reconnected tabs: an OPEN record resolves by its
    /// terminal id (carrying the session id + config dir), and an unknown
    /// terminal resolves to `None`.
    #[test]
    fn find_open_by_terminal_resolves_session_id_for_reconnect() {
        let dir = tempdir().unwrap();
        let store =
            SessionLifecycleStore::open(&dir.path().join("terminal-sessions.json")).unwrap();

        let mut r = rec("sess-1");
        r.terminal_id = "term-1".to_string();
        store.record_open(r);

        let found = store
            .find_open_by_terminal("term-1")
            .expect("open record resolvable by its terminal id");
        assert_eq!(found.claude_session_id, "sess-1");
        assert_eq!(found.config_dir.as_deref(), Some("C:/cfg"));

        assert!(
            store.find_open_by_terminal("term-unknown").is_none(),
            "an unknown terminal id resolves to None"
        );
    }

    /// `find_confirmed_open_by_terminal` — the gate `terminal_list`'s
    /// `sessionIdsByTerminal` uses — returns a record ONLY once it is confirmed.
    /// The spawn-time identity seam records an authoritative-but-PROVISIONAL
    /// `open` row for every terminal (plain shells included, and non-pinned
    /// launches whose minted uuid is never the run id); surfacing those would
    /// bind phantom / wrong ids onto tabs. Provisional ⇒ `None`, confirmed ⇒
    /// `Some`, while the unfiltered `find_open_by_terminal` still resolves both.
    #[test]
    fn find_confirmed_open_by_terminal_excludes_provisional_phantoms() {
        let dir = tempdir().unwrap();
        let store =
            SessionLifecycleStore::open(&dir.path().join("terminal-sessions.json")).unwrap();

        // A provisional (unconfirmed) row — the phantom-shell / minted-uuid shape.
        let mut phantom = rec("phantom-sess");
        phantom.terminal_id = "term-phantom".to_string();
        phantom.confirmed_at = None;
        store.record_open(phantom);

        assert!(
            store
                .find_confirmed_open_by_terminal("term-phantom")
                .is_none(),
            "an unconfirmed (provisional) record is NOT surfaced to session-scoped UI"
        );
        assert!(
            store.find_open_by_terminal("term-phantom").is_some(),
            "the unfiltered lookup still resolves the provisional record"
        );

        // A confirmed row — a real session with a fired hook / start-anchored bind.
        let mut real = rec("real-sess");
        real.terminal_id = "term-real".to_string();
        real.confirmed_at = Some(1_700_000_000_000);
        store.record_open(real);

        let found = store
            .find_confirmed_open_by_terminal("term-real")
            .expect("a confirmed record resolves by its terminal id");
        assert_eq!(found.claude_session_id, "real-sess");
        assert_eq!(found.config_dir.as_deref(), Some("C:/cfg"));

        assert!(
            store
                .find_confirmed_open_by_terminal("term-unknown")
                .is_none(),
            "an unknown terminal id resolves to None"
        );
    }

    /// A pane pinned to P whose operator then ran `/resume X` keeps BOTH rows
    /// open (the hook bind evicts only unconfirmed siblings), and the terminal
    /// lookups must name X — the session actually running — every time, not
    /// whichever row the `HashMap` yields first. Incident 2026-10-29: the
    /// token-exhaustion migration resolved terminal `5b27af82` to its stale
    /// pane session, resumed that, and closed the pane running the real one.
    /// Driven through the same calls `POST /control/session-open` makes.
    #[test]
    fn terminal_lookups_name_the_resumed_session_not_the_stale_pane_row() {
        for _ in 0..32 {
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            for id in ["pane-p", "resumed-x"] {
                store.record_open(auth_on(id, "term-r"));
                store.confirm_session(id);
                store.note_session_start_hook(id);
            }
            assert_eq!(
                store.get("pane-p").unwrap().state,
                "open",
                "precondition: the stale pane row survives the resume"
            );
            // An unconfirmed row bound later must not displace X from the
            // confirmed lookup.
            let mut phantom = rec("phantom");
            phantom.terminal_id = "term-r".to_string();
            phantom.origin = Some(ORIGIN_OBSERVED.to_string());
            store.record_open(phantom);

            assert_eq!(
                store
                    .find_open_by_terminal("term-r")
                    .unwrap()
                    .claude_session_id,
                "resumed-x"
            );
            assert_eq!(
                store
                    .find_confirmed_open_by_terminal("term-r")
                    .unwrap()
                    .claude_session_id,
                "resumed-x"
            );
        }
    }

    /// The same answer after a restart: the process-local hook order is gone
    /// (a holder-adopted pane fires no new hook), so the durable
    /// `last_session_start_at` must carry it. The resumed session is given the
    /// OLDER `confirmed_at` — it was confirmed in another pane before this one
    /// — which is exactly the case `confirmed_at` alone gets wrong.
    #[test]
    fn resumed_session_still_wins_after_reload() {
        for _ in 0..32 {
            let dir = tempdir().unwrap();
            let path = dir.path().join("s.json");
            {
                let store = SessionLifecycleStore::open(&path).unwrap();
                let mut x = auth_on("resumed-x", "term-r");
                x.confirmed_at = Some(1_000);
                store.record_open(x);
                store.record_open(auth_on("pane-p", "term-r"));
                store.confirm_session("pane-p");
                store.note_session_start_hook("pane-p");
                std::thread::sleep(std::time::Duration::from_millis(2));
                store.note_session_start_hook("resumed-x");
                assert_eq!(store.get("pane-p").unwrap().state, "open");
            }
            let reloaded = SessionLifecycleStore::open(&path).unwrap();
            assert!(reloaded
                .get("resumed-x")
                .unwrap()
                .last_session_start_at
                .is_some());
            assert_eq!(
                reloaded
                    .find_open_by_terminal("term-r")
                    .unwrap()
                    .claude_session_id,
                "resumed-x"
            );
        }
    }

    /// A page move relocates every open row on the pane, so the stale sibling
    /// cannot be restored on the page the pane left.
    #[test]
    fn update_page_by_terminal_moves_every_open_row_on_the_pane() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        for id in ["pane-p", "resumed-x"] {
            store.record_open(auth_on(id, "term-r"));
            store.confirm_session(id);
        }
        store.record_open(auth_on("elsewhere", "term-other"));
        store.update_page_by_terminal("term-r", "page-2");
        assert_eq!(store.get("pane-p").unwrap().page_id, "page-2");
        assert_eq!(store.get("resumed-x").unwrap().page_id, "page-2");
        assert_eq!(store.get("elsewhere").unwrap().page_id, "default");
    }

    /// `confirm_session` flips provisional→confirmed monotonically, a
    /// provisional re-record never clears it, and pre-Phase-2 rows load
    /// provisional (session-restore-redesign Phase 2 coordinator refinement).
    #[test]
    fn confirm_session_flips_provisional_and_record_open_never_clears_it() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        // Spawn-time write is PROVISIONAL (confirmed_at unset).
        store.record_open(rec("sess-1"));
        assert!(
            store.get("sess-1").unwrap().confirmed_at.is_none(),
            "spawn-time record is provisional"
        );

        // The provider's SessionStart hook fires → confirm.
        store.confirm_session("sess-1");
        let confirmed_at = store.get("sess-1").unwrap().confirmed_at;
        assert!(confirmed_at.is_some(), "hook flips it to confirmed");

        // Confirmation is monotonic: a second confirm (a later resume hook) is a
        // no-op (does NOT bump the timestamp).
        store.confirm_session("sess-1");
        assert_eq!(
            store.get("sess-1").unwrap().confirmed_at,
            confirmed_at,
            "second confirm is a no-op (first hook wins)"
        );

        // A PROVISIONAL re-record (spawn-time writer / zone-move backstop) must
        // NOT clear an existing confirmation.
        store.record_open(rec("sess-1"));
        assert_eq!(
            store.get("sess-1").unwrap().confirmed_at,
            confirmed_at,
            "provisional re-record preserves confirmation"
        );

        // Durable across reload + confirming an absent id is a no-op.
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store.get("sess-1").unwrap().confirmed_at.is_some());
        store.confirm_session("ghost"); // no panic

        // A pre-Phase-2 on-disk record (no confirmedAt key) loads provisional.
        let json = r#"{"old": {
            "claudeSessionId":"old","configDir":null,"workingDir":"C:/repo",
            "pageId":"default","zoneIndex":1,"title":"Old","terminalId":"t",
            "openedAt":1,"lastSeenAt":2,"state":"open","closedAt":null,"closeReason":null
        }}"#;
        let p2 = dir.path().join("legacy.json");
        std::fs::write(&p2, json).unwrap();
        let s2 = SessionLifecycleStore::open(&p2).unwrap();
        assert!(
            s2.get("old").unwrap().confirmed_at.is_none(),
            "pre-Phase-2 record loads provisional"
        );
    }

    /// Session-identity fabric Phase 1 — the `fsh_` handle round-trips through
    /// disk, is STICKY across a handle-less re-record, only writes on change,
    /// the server wins on divergence, `set_handle` never creates records, and
    /// a LEGACY on-disk row without the field loads cleanly as `None`.
    #[test]
    fn handle_persists_sticky_and_legacy_rows_load_without_it() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        store.record_open(rec("sess-h"));
        assert!(
            store.get("sess-h").unwrap().handle.is_none(),
            "no handle until acquired"
        );

        // Acquire → persisted.
        store.set_handle("sess-h", "fsh_abc");
        assert_eq!(
            store.get("sess-h").unwrap().handle.as_deref(),
            Some("fsh_abc")
        );

        // A handle-less re-record (zone-move backstop / boot re-assert /
        // provider hook) must NOT clear it — sticky like config_dir.
        store.record_open(rec("sess-h"));
        assert_eq!(
            store.get("sess-h").unwrap().handle.as_deref(),
            Some("fsh_abc"),
            "handle-less re-record preserves the handle"
        );

        // Same value re-set is a no-op; a DIVERGENT server value overwrites
        // (server wins — rebind is keyed on claude_session_id server-side).
        store.set_handle("sess-h", "fsh_abc");
        store.set_handle("sess-h", "fsh_new");
        assert_eq!(
            store.get("sess-h").unwrap().handle.as_deref(),
            Some("fsh_new")
        );

        // set_handle on an absent id never creates a record (a handle-only
        // row would be a phantom restore candidate).
        store.set_handle("ghost", "fsh_ghost");
        assert!(store.get("ghost").is_none());

        // Durable across reload, and a record_open CARRYING a handle sets it.
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            store.get("sess-h").unwrap().handle.as_deref(),
            Some("fsh_new"),
            "handle survives a reload"
        );
        let mut r = rec("sess-h2");
        r.handle = Some("fsh_h2".to_string());
        store.record_open(r);
        assert_eq!(
            store.get("sess-h2").unwrap().handle.as_deref(),
            Some("fsh_h2")
        );

        // A legacy on-disk row without the `handle` key loads cleanly as None
        // (serde default — the fabric field is purely additive).
        let json = r#"{"old": {
            "claudeSessionId":"old","configDir":null,"workingDir":"C:/repo",
            "pageId":"default","zoneIndex":1,"title":"Old","terminalId":"t",
            "openedAt":1,"lastSeenAt":2,"state":"open","closedAt":null,"closeReason":null
        }}"#;
        let p2 = dir.path().join("legacy-handle.json");
        std::fs::write(&p2, json).unwrap();
        let s2 = SessionLifecycleStore::open(&p2).unwrap();
        assert!(
            s2.get("old").unwrap().handle.is_none(),
            "legacy row without the field loads with no handle"
        );
    }

    /// `config_dir` is STICKY and empty-normalized (G2 — account-correct
    /// restore): a known-good account binding survives a later `record_open`
    /// that omits the account (a provider that doesn't report it, a zone-move
    /// backstop, Gemini), a stray empty/whitespace incoming normalizes to
    /// `None` (never a bogus `CLAUDE_CONFIG_DIR=""` on resume), and a later
    /// non-empty `Some` still updates (sticky ≠ frozen).
    #[test]
    fn record_open_config_dir_is_sticky_and_empty_normalizes_to_none() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        // Bind a known-good account.
        let mut r = rec("sess-cfg");
        r.config_dir = Some("C:/cfg".to_string());
        store.record_open(r);
        assert_eq!(
            store.get("sess-cfg").unwrap().config_dir.as_deref(),
            Some("C:/cfg")
        );

        // A later write that OMITS config_dir (None) must NOT clobber it.
        let mut r2 = rec("sess-cfg");
        r2.config_dir = None;
        store.record_open(r2);
        assert_eq!(
            store.get("sess-cfg").unwrap().config_dir.as_deref(),
            Some("C:/cfg"),
            "a None re-record must preserve the known account binding"
        );

        // An empty/whitespace-only incoming normalizes to None → also preserves.
        let mut r3 = rec("sess-cfg");
        r3.config_dir = Some("   ".to_string());
        store.record_open(r3);
        assert_eq!(
            store.get("sess-cfg").unwrap().config_dir.as_deref(),
            Some("C:/cfg"),
            "an empty incoming normalizes to None and preserves the binding"
        );

        // A brand-new record whose only config_dir is empty stores None, never "".
        let mut r4 = rec("sess-empty");
        r4.config_dir = Some(String::new());
        store.record_open(r4);
        assert!(
            store.get("sess-empty").unwrap().config_dir.is_none(),
            "empty config_dir normalizes to None on a fresh record"
        );

        // A later non-empty Some DOES update (sticky is not frozen).
        let mut r5 = rec("sess-cfg");
        r5.config_dir = Some("C:/other".to_string());
        store.record_open(r5);
        assert_eq!(
            store.get("sess-cfg").unwrap().config_dir.as_deref(),
            Some("C:/other"),
            "a later non-empty Some updates the binding"
        );
    }

    // ---------------------------------------------------------------------
    // D1 — durable session-info fields (account, name, tenant, restore tier)
    // ---------------------------------------------------------------------

    /// A LEGACY on-disk record carrying none of the D1 fields must load
    /// cleanly, with every one of them `None`.
    ///
    /// This is the whole claim of the additive `#[serde(default)]` migration:
    /// the on-disk format did not change, so a registry written by any prior
    /// build restores exactly as before. A regression here silently wipes every
    /// restorable on-screen session at boot (`load_map` drops rows it cannot
    /// deserialize), which is why it gets its own test rather than riding along
    /// with the behavioural ones.
    #[test]
    fn legacy_record_loads_with_every_session_info_field_none() {
        let json = r#"{"claudeSessionId":"legacy-sess","configDir":"C:/cfg",
            "workingDir":"C:/repo","pageId":"default","zoneIndex":1,
            "title":"Old","terminalId":"term-old","openedAt":1,"lastSeenAt":2,
            "state":"open","closedAt":null,"closeReason":null}"#;
        let rec: TerminalSessionRecord = serde_json::from_str(json).unwrap();

        assert_eq!(rec.claude_session_id, "legacy-sess");
        assert!(
            rec.account_label.is_none(),
            "no account label on a legacy row"
        );
        assert!(rec.account_wrapper.is_none());
        assert!(rec.session_name.is_none());
        assert!(rec.name_source.is_none());
        assert!(rec.tenant_id.is_none());
        assert!(rec.task_run_id.is_none());
        assert!(rec.bypass_permissions.is_none());
        assert!(rec.restored_from_boot_at.is_none());
        assert!(
            rec.restore_tier.is_none(),
            "never-restored and restore-failed must stay distinguishable"
        );

        // And the same row loads through the real store path, not just serde.
        let dir = tempdir().unwrap();
        let path = dir.path().join("legacy-session-info.json");
        std::fs::write(&path, format!(r#"{{"legacy-sess": {json} }}"#)).unwrap();
        let store = SessionLifecycleStore::open(&path).unwrap();
        let loaded = store
            .get("legacy-sess")
            .expect("legacy row must survive load");
        assert!(loaded.account_label.is_none());
        assert!(loaded.session_name.is_none());

        // Absent fields are also absent on the way back OUT
        // (`skip_serializing_if`), so a legacy row does not grow nine null keys
        // just by being loaded and re-persisted.
        let round = serde_json::to_string(&loaded).unwrap();
        for key in [
            "accountLabel",
            "accountWrapper",
            "sessionName",
            "nameSource",
            "tenantId",
            "taskRunId",
            "bypassPermissions",
            "restoredFromBootAt",
            "restoreTier",
        ] {
            assert!(
                !round.contains(key),
                "absent {key} must not be serialized (got: {round})"
            );
        }
    }

    /// THE stickiness rule: a live-registry read that reports nothing must
    /// never blank a stored account or name — absent ⇒ keep.
    ///
    /// Mirrors `record_open_config_dir_is_sticky_and_empty_normalizes_to_none`,
    /// because it is the same rule: the sources for these fields (the live
    /// per-process registry, the provider hook, the spawn writer) each know
    /// only part of the answer and are absent far more often than they are
    /// wrong. Both write paths are covered — `record_open` and the
    /// `update_identity` overlay — since a hole in either one loses the data.
    #[test]
    fn session_identity_is_sticky_across_record_open_and_update_identity() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        // Spawn stamps the account; the poll later stamps the name.
        let mut r = rec("sess-id");
        r.account_label = Some("gmail".to_string());
        r.account_wrapper = Some("clg".to_string());
        store.record_open(r);
        store.update_identity(
            "sess-id",
            &SessionIdentityUpdate {
                session_name: Some("coord merge train".to_string()),
                name_source: Some(NAME_SOURCE_OPERATOR.to_string()),
                ..Default::default()
            },
        );
        let got = store.get("sess-id").unwrap();
        assert_eq!(got.account_label.as_deref(), Some("gmail"));
        assert_eq!(got.session_name.as_deref(), Some("coord merge train"));

        // A re-record that omits everything (zone move, boot re-assert, a
        // provider that reports no account) must preserve all of it.
        store.record_open(rec("sess-id"));
        let got = store.get("sess-id").unwrap();
        assert_eq!(
            got.account_label.as_deref(),
            Some("gmail"),
            "a None re-record must preserve the known account binding"
        );
        assert_eq!(got.account_wrapper.as_deref(), Some("clg"));
        assert_eq!(
            got.session_name.as_deref(),
            Some("coord merge train"),
            "a None re-record must preserve the known session name"
        );
        assert_eq!(got.name_source.as_deref(), Some(NAME_SOURCE_OPERATOR));

        // An all-empty overlay is a no-op, not a blanking write — this is the
        // shape a failed/partial live-registry read produces.
        assert!(
            !store.update_identity("sess-id", &SessionIdentityUpdate::default()),
            "an empty overlay must not write"
        );
        // Blank strings degrade to "not reported", never to a destructive write.
        assert!(!store.update_identity(
            "sess-id",
            &SessionIdentityUpdate {
                account_label: Some("   ".to_string()),
                session_name: Some(String::new()),
                ..Default::default()
            },
        ));
        let got = store.get("sess-id").unwrap();
        assert_eq!(got.account_label.as_deref(), Some("gmail"));
        assert_eq!(got.session_name.as_deref(), Some("coord merge train"));

        // Sticky is not FROZEN: a real new value still wins (an operator
        // `/rename` must be able to displace Claude's auto-name).
        store.update_identity(
            "sess-id",
            &SessionIdentityUpdate {
                session_name: Some("renamed by operator".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(
            store.get("sess-id").unwrap().session_name.as_deref(),
            Some("renamed by operator")
        );
        // An unchanged overlay costs no durable write.
        assert!(!store.update_identity(
            "sess-id",
            &SessionIdentityUpdate {
                session_name: Some("renamed by operator".to_string()),
                ..Default::default()
            },
        ));

        // Never creates a record: an identity-only row would be a phantom
        // restore candidate.
        assert!(!store.update_identity(
            "ghost",
            &SessionIdentityUpdate {
                session_name: Some("ghost".to_string()),
                ..Default::default()
            },
        ));
        assert!(store.get("ghost").is_none());

        // The restore markers are sticky the same way — a re-record must not
        // erase the census's only evidence that this row was re-materialized.
        store.mark_restored_from_boot("sess-id", RESTORE_TIER_RESUMED);
        store.record_open(rec("sess-id"));
        let got = store.get("sess-id").unwrap();
        assert_eq!(got.restore_tier.as_deref(), Some(RESTORE_TIER_RESUMED));
        assert!(got.restored_from_boot_at.is_some());
        // A tier can still be corrected (a resume that later fails).
        store.mark_restored_from_boot("sess-id", RESTORE_TIER_FAILED);
        assert_eq!(
            store.get("sess-id").unwrap().restore_tier.as_deref(),
            Some(RESTORE_TIER_FAILED)
        );
        store.mark_restored_from_boot("ghost", RESTORE_TIER_TERMINAL_ONLY);
        assert!(
            store.get("ghost").is_none(),
            "restore marker never creates a row"
        );
    }

    /// Every D1 field survives the JSON+WAL durability path — a mutation lands
    /// as an appended delta, is replayed on reopen, and still reads back after
    /// a compaction folds it into the snapshot.
    ///
    /// The two halves matter separately: the WAL leg proves an identity write
    /// is durable WITHOUT a whole-map rewrite (which is what makes it cheap
    /// enough to run on a 45s poll tick), and the compaction leg proves the
    /// fields survive the snapshot serialization too.
    #[test]
    fn session_info_fields_round_trip_through_the_wal_and_a_compaction() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let wal = wal_path_for(&path);

        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            let mut r = rec("sess-rt");
            r.account_label = Some("paktis".to_string());
            r.account_wrapper = Some("clp".to_string());
            r.tenant_id = Some("11111111-2222-3333-4444-555555555555".to_string());
            r.task_run_id = Some("run-77".to_string());
            r.bypass_permissions = Some(true);
            store.record_open(r);
            store.update_identity(
                "sess-rt",
                &SessionIdentityUpdate {
                    session_name: Some("wal round trip".to_string()),
                    name_source: Some(NAME_SOURCE_DERIVED.to_string()),
                    ..Default::default()
                },
            );
            store.mark_restored_from_boot("sess-rt", RESTORE_TIER_TERMINAL_ONLY);

            assert!(wal.exists(), "the mutations must have landed in the WAL");
            let snapshot = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(
                !snapshot.contains("wal round trip"),
                "an identity write must not force a whole-map rewrite (snapshot: {snapshot})"
            );
        }

        // Reopen replays the WAL.
        let reopened = SessionLifecycleStore::open(&path).unwrap();
        let got = reopened
            .get("sess-rt")
            .expect("WAL replay must restore the record");
        assert_eq!(got.account_label.as_deref(), Some("paktis"));
        assert_eq!(got.account_wrapper.as_deref(), Some("clp"));
        assert_eq!(got.session_name.as_deref(), Some("wal round trip"));
        assert_eq!(got.name_source.as_deref(), Some(NAME_SOURCE_DERIVED));
        assert_eq!(
            got.tenant_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(got.task_run_id.as_deref(), Some("run-77"));
        assert_eq!(got.bypass_permissions, Some(true));
        assert_eq!(
            got.restore_tier.as_deref(),
            Some(RESTORE_TIER_TERMINAL_ONLY)
        );
        let restored_at = got.restored_from_boot_at.expect("restore marker persisted");
        assert!(restored_at > 0);

        // And again after compaction folds the deltas into the JSON snapshot.
        reopened.compact();
        let snapshot = std::fs::read_to_string(&path).unwrap();
        assert!(snapshot.contains("wal round trip"));
        assert!(snapshot.contains("accountWrapper"), "camelCase on disk");
        let compacted = SessionLifecycleStore::open(&path).unwrap();
        let got = compacted.get("sess-rt").unwrap();
        assert_eq!(got.session_name.as_deref(), Some("wal round trip"));
        assert_eq!(got.restored_from_boot_at, Some(restored_at));
        assert_eq!(got.bypass_permissions, Some(true));
    }

    /// `durable_name_source` resolves the registry's ABSENT-means-operator
    /// convention at observation time, so a stored `None` keeps its one honest
    /// meaning ("never observed") and a `/rename` can displace `"derived"`.
    #[test]
    fn durable_name_source_resolves_absence_to_operator_and_passes_others_through() {
        assert_eq!(durable_name_source(None), NAME_SOURCE_OPERATOR);
        assert_eq!(durable_name_source(Some("  ")), NAME_SOURCE_OPERATOR);
        assert_eq!(durable_name_source(Some("derived")), NAME_SOURCE_DERIVED);
        // A future CLI variant is not this function's to interpret.
        assert_eq!(durable_name_source(Some("launch-flag")), "launch-flag");
    }

    /// Records predating the origin field must deserialize and read as
    /// reconciled (the conservative default).
    #[test]
    fn pre_origin_record_deserializes_as_reconciled() {
        let json = r#"{"claudeSessionId":"old-sess","configDir":null,"workingDir":"C:/repo",
            "pageId":"default","zoneIndex":1,"title":"Old","terminalId":"term-old",
            "openedAt":1,"lastSeenAt":2,"state":"open","closedAt":null,"closeReason":null}"#;
        let rec: TerminalSessionRecord = serde_json::from_str(json).unwrap();
        // `None` IS the reconciled reading — consumers default absent to
        // "reconciled". Provider defaults to claude for pre-provider rows.
        assert_eq!(
            rec.origin.as_deref().unwrap_or(ORIGIN_RECONCILED),
            ORIGIN_RECONCILED
        );
        assert_eq!(rec.provider, DEFAULT_PROVIDER);
    }

    /// A legacy on-disk record carrying `bindOrigin:"pinned"` must load as
    /// `origin:"authoritative"`, and `bindOrigin:"guessed"` as
    /// `origin:"reconciled"` (the value migration, exercised through the real
    /// load path so the `alias` + `load_map` normalization both fire).
    #[test]
    fn legacy_bind_origin_values_migrate_on_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let file = r#"{
            "pin": {
                "claudeSessionId":"pin","configDir":null,"workingDir":"C:/repo",
                "pageId":"default","zoneIndex":1,"title":"P","terminalId":"t1",
                "openedAt":1,"lastSeenAt":2,"state":"open","closedAt":null,
                "closeReason":null,"bindOrigin":"pinned"
            },
            "guess": {
                "claudeSessionId":"guess","configDir":null,"workingDir":"C:/repo",
                "pageId":"default","zoneIndex":2,"title":"G","terminalId":"t2",
                "openedAt":1,"lastSeenAt":2,"state":"open","closedAt":null,
                "closeReason":null,"bindOrigin":"guessed"
            }
        }"#;
        std::fs::write(&path, file).unwrap();
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            store.get("pin").unwrap().origin.as_deref(),
            Some(ORIGIN_AUTHORITATIVE),
            "legacy pinned migrates to authoritative"
        );
        assert_eq!(
            store.get("guess").unwrap().origin.as_deref(),
            Some(ORIGIN_RECONCILED),
            "legacy guessed migrates to reconciled"
        );
        // Pre-provider rows default to claude.
        assert_eq!(store.get("pin").unwrap().provider, DEFAULT_PROVIDER);
    }

    /// Authoritative origin survives an unasserted re-record; asserted updates.
    #[test]
    fn record_open_preserves_origin_when_unasserted() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let mut auth = rec("sess-1");
        auth.origin = Some(ORIGIN_AUTHORITATIVE.to_string());
        store.record_open(auth);
        store.record_open(rec("sess-1")); // unasserted (None)
        assert_eq!(
            store.open_records()[0].origin.as_deref(),
            Some(ORIGIN_AUTHORITATIVE)
        );
        let mut reconciled = rec("sess-1");
        reconciled.origin = Some(ORIGIN_RECONCILED.to_string());
        store.record_open(reconciled);
        assert_eq!(
            store.open_records()[0].origin.as_deref(),
            Some(ORIGIN_RECONCILED)
        );
    }

    /// `record_open` normalizes a legacy origin value handed in by an
    /// un-migrated caller (`pinned` → `authoritative`).
    #[test]
    fn record_open_normalizes_legacy_origin_value() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let mut legacy = rec("sess-1");
        legacy.origin = Some("pinned".to_string());
        store.record_open(legacy);
        assert_eq!(
            store.open_records()[0].origin.as_deref(),
            Some(ORIGIN_AUTHORITATIVE)
        );
    }

    /// An authoritative record on the named terminal, unconfirmed by default.
    fn auth_on(id: &str, terminal: &str) -> TerminalSessionRecord {
        let mut r = rec(id);
        r.terminal_id = terminal.to_string();
        r.origin = Some(ORIGIN_AUTHORITATIVE.to_string());
        r
    }

    /// Single-tenant-terminal invariant: a new AUTHORITATIVE session binding a
    /// terminal evicts an older UNCONFIRMED phantom sibling on that same
    /// terminal — the identity-seam-vs-account-launcher dual-id split, where the
    /// seam pins a fresh id at shell spawn and the launcher then types
    /// `claude --session-id <its own id>` into that shell.
    #[test]
    fn record_open_supersedes_unconfirmed_phantom_on_same_terminal() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        store.record_open(auth_on("seam-phantom", "term-1"));
        store.record_open(auth_on("real", "term-1"));

        let phantom = store.get("seam-phantom").unwrap();
        assert_eq!(phantom.state, "closed", "phantom superseded");
        assert_eq!(phantom.close_reason.as_deref(), Some("superseded"));
        assert_eq!(store.get("real").unwrap().state, "open", "real stays open");
        let open: Vec<String> = store
            .open_records()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        assert_eq!(open, vec!["real".to_string()], "only the real session open");
    }

    /// Supersede guards: a CONFIRMED sibling, a sibling on a DIFFERENT terminal,
    /// and a non-authoritative insert all leave the sibling untouched.
    #[test]
    fn record_open_supersede_guards() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // (a) A confirmed sibling represents a session that actually started —
        // never superseded here (the exit / poll-dead path retires it).
        let mut confirmed = auth_on("confirmed", "term-a");
        confirmed.confirmed_at = Some(123);
        store.record_open(confirmed);
        store.record_open(auth_on("newer", "term-a"));
        assert_eq!(
            store.get("confirmed").unwrap().state,
            "open",
            "confirmed sibling survives"
        );

        // (b) A sibling on a different terminal is untouched.
        store.record_open(auth_on("other-term", "term-b"));
        store.record_open(auth_on("fresh", "term-c"));
        assert_eq!(
            store.get("other-term").unwrap().state,
            "open",
            "different-terminal sibling survives"
        );

        // (c) A non-authoritative (reconciled) insert never supersedes — it is
        // itself a guess and restore already quarantines it.
        store.record_open(auth_on("phantom2", "term-d"));
        let mut reconciled = rec("guess");
        reconciled.terminal_id = "term-d".to_string();
        reconciled.origin = Some(ORIGIN_RECONCILED.to_string());
        store.record_open(reconciled);
        assert_eq!(
            store.get("phantom2").unwrap().state,
            "open",
            "reconciled insert does not supersede"
        );
    }

    /// Launch-agnostic supersede: a CONFIRMED `observed` bind (process-anchored
    /// unique transcript correlation) evicts an unconfirmed same-terminal
    /// sibling, closing the observed-orphan class while the terminal is alive —
    /// even though `observed` is not authoritative.
    #[test]
    fn record_open_observed_confirmed_supersedes_unconfirmed_sibling() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // Spawn-time seam pin: authoritative but unconfirmed, on term-1.
        store.record_open(auth_on("seam-phantom", "term-1"));

        // The live binder observes the real session on the same terminal and
        // confirms it (a transcript proved it exists).
        let mut observed = rec("observed-real");
        observed.terminal_id = "term-1".to_string();
        observed.origin = Some(ORIGIN_OBSERVED.to_string());
        observed.confirmed_at = Some(999);
        store.record_open(observed);

        let phantom = store.get("seam-phantom").unwrap();
        assert_eq!(phantom.state, "closed", "unconfirmed sibling superseded");
        assert_eq!(phantom.close_reason.as_deref(), Some("superseded"));
        assert_eq!(
            store.get("observed-real").unwrap().state,
            "open",
            "the confirmed observed bind stays open"
        );
    }

    /// An UNconfirmed `observed` bind is itself only a candidate — it must NOT
    /// supersede a sibling (no proof yet a real session owns the terminal).
    #[test]
    fn record_open_observed_unconfirmed_does_not_supersede() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        store.record_open(auth_on("sibling", "term-2"));

        let mut observed = rec("observed-provisional");
        observed.terminal_id = "term-2".to_string();
        observed.origin = Some(ORIGIN_OBSERVED.to_string());
        // confirmed_at stays None.
        store.record_open(observed);

        assert_eq!(
            store.get("sibling").unwrap().state,
            "open",
            "an unconfirmed observed bind does not supersede its sibling"
        );
    }

    /// Terminal-reuse invariant (Phase 3 / P4): when a NEW CONFIRMED session
    /// binds a terminal, a PRIOR CONFIRMED `open` row on that SAME terminal (a
    /// dead prior run whose exit-close never fired) is retired with
    /// `close_reason == "superseded-terminal-reuse"`. A confirmed row on a
    /// DIFFERENT terminal is untouched.
    #[test]
    fn record_open_new_confirmed_retires_prior_confirmed_on_reused_terminal() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // A prior confirmed run on term-reuse (its exit-close never fired).
        let mut prior = auth_on("prior-run", "term-reuse");
        prior.confirmed_at = Some(100);
        store.record_open(prior);

        // A confirmed run on a DIFFERENT terminal — must survive untouched.
        let mut elsewhere = auth_on("other-term-run", "term-other");
        elsewhere.confirmed_at = Some(100);
        store.record_open(elsewhere);

        // A NEW confirmed session binds the SAME reused terminal.
        let mut next = auth_on("next-run", "term-reuse");
        next.confirmed_at = Some(200);
        store.record_open(next);

        let prior = store.get("prior-run").unwrap();
        assert_eq!(prior.state, "closed", "prior confirmed run retired");
        assert_eq!(
            prior.close_reason.as_deref(),
            Some("superseded-terminal-reuse"),
            "retired with the terminal-reuse reason (distinct from the phantom `superseded`)"
        );
        assert_eq!(
            store.get("next-run").unwrap().state,
            "open",
            "the new confirmed session stays open"
        );
        assert_eq!(
            store.get("other-term-run").unwrap().state,
            "open",
            "a confirmed row on a different terminal is untouched"
        );
    }

    /// The confirmed-reuse arm is gated on the INCOMING being confirmed: an
    /// authoritative-but-UNCONFIRMED incoming must NOT retire a confirmed
    /// sibling on the same terminal (it is not yet itself proven).
    #[test]
    fn record_open_unconfirmed_incoming_does_not_retire_confirmed_sibling() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        let mut confirmed = auth_on("confirmed-run", "term-x");
        confirmed.confirmed_at = Some(100);
        store.record_open(confirmed);

        // Authoritative but UNCONFIRMED incoming on the same terminal.
        store.record_open(auth_on("unconfirmed-incoming", "term-x"));

        assert_eq!(
            store.get("confirmed-run").unwrap().state,
            "open",
            "an authoritative-but-unconfirmed incoming must not retire a confirmed sibling"
        );
    }

    /// Part B: an incoming record with an empty/whitespace-only `terminal_id`
    /// must NOT clobber an existing non-empty binding (mirroring the `config_dir`
    /// sticky guard); a later non-empty terminal still updates it.
    #[test]
    fn record_open_empty_terminal_id_does_not_clobber_binding() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        let mut r = rec("sess-term");
        r.terminal_id = "term-real".to_string();
        store.record_open(r);
        assert_eq!(store.get("sess-term").unwrap().terminal_id, "term-real");

        // A later write that omits the terminal (whitespace-only) preserves it.
        let mut r2 = rec("sess-term");
        r2.terminal_id = "   ".to_string();
        store.record_open(r2);
        assert_eq!(
            store.get("sess-term").unwrap().terminal_id,
            "term-real",
            "an empty/whitespace incoming terminal_id preserves the real binding"
        );

        // A later non-empty terminal DOES update (sticky is not frozen).
        let mut r3 = rec("sess-term");
        r3.terminal_id = "term-moved".to_string();
        store.record_open(r3);
        assert_eq!(
            store.get("sess-term").unwrap().terminal_id,
            "term-moved",
            "a later non-empty terminal_id updates the binding"
        );
    }

    /// Phase 6 of plan `2026-10-28-force-exited-runner-restore-set-follow-ups`:
    /// while the runner is shutting down a `pty-exit` close is refused and the
    /// row stays `open`; `explicit` and `poll-dead` still close; a `pty-exit`
    /// before the latch still closes; and the same refused call twice answers
    /// the same.
    #[test]
    fn record_close_gated_refuses_only_pty_exit_during_shutdown() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        for id in ["a", "b", "c", "d"] {
            store.record_open(auth_on(id, &format!("term-{id}")));
        }

        let before = store.record_close_gated(false, "a", Some("term-a"), "pty-exit", None);
        assert_eq!(
            before,
            CloseOutcome::Closed {
                claude_session_id: "a".to_string()
            }
        );
        assert_eq!(store.get("a").unwrap().state, "closed");

        let refused = CloseOutcome::IgnoredDuringShutdown {
            claude_session_id: "b".to_string(),
        };
        assert_eq!(
            store.record_close_gated(true, "b", Some("term-b"), "pty-exit", None),
            refused
        );
        assert_eq!(
            store.record_close_gated(true, "b", Some("term-b"), "pty-exit", None),
            refused
        );
        let b = store.get("b").unwrap();
        assert_eq!(b.state, "open");
        assert!(b.close_reason.is_none());

        for (id, reason) in [("c", "explicit"), ("d", "poll-dead")] {
            let out = store.record_close_gated(true, id, Some(&format!("term-{id}")), reason, None);
            assert_eq!(
                out,
                CloseOutcome::Closed {
                    claude_session_id: id.to_string()
                }
            );
            assert_eq!(store.get(id).unwrap().close_reason.as_deref(), Some(reason));
        }

        store.record_close_gated(false, "b", Some("term-b"), "pty-exit", None);
        assert_eq!(store.get("b").unwrap().state, "closed");
    }

    /// Part C: `repair_terminal_id_collisions` collapses N `open` rows sharing
    /// one terminal_id down to the NEWEST open (by last_seen_at), closing the
    /// rest as `superseded-terminal-reuse`; rows on distinct terminals are
    /// untouched; the return value is the number closed.
    #[test]
    fn repair_terminal_id_collisions_collapses_to_newest_open() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");

        // Three open rows collided on "shared", plus a distinct-terminal open
        // row and an already-closed row (which must not count).
        let mk = |id: &str, terminal: &str, last_seen: i64, state: &str| {
            let mut r = fixture_rec(
                id,
                state,
                last_seen,
                (state == "closed").then_some(last_seen),
                (state == "closed").then_some("pty-exit"),
            );
            r.terminal_id = terminal.to_string();
            r
        };
        write_fixture(
            &path,
            vec![
                mk("old-a", "shared", 1_000, "open"),
                mk("newest", "shared", 3_000, "open"),
                mk("old-b", "shared", 2_000, "open"),
                mk("solo", "other-term", 5_000, "open"),
                mk("already-closed", "shared", 9_000, "closed"),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        let closed = store.repair_terminal_id_collisions();
        assert_eq!(closed, 2, "the two older open rows on the shared terminal");

        // Newest open on the shared terminal survives.
        assert_eq!(store.get("newest").unwrap().state, "open");
        for dead in ["old-a", "old-b"] {
            let r = store.get(dead).unwrap();
            assert_eq!(r.state, "closed", "{dead} collapsed");
            assert_eq!(r.close_reason.as_deref(), Some("superseded-terminal-reuse"));
        }
        // Distinct-terminal row untouched.
        assert_eq!(
            store.get("solo").unwrap().state,
            "open",
            "distinct terminal untouched"
        );
        // A pre-closed row is not the "kept" one and is not re-closed/mutated.
        assert_eq!(
            store.get("already-closed").unwrap().close_reason.as_deref(),
            Some("pty-exit"),
            "an already-closed row is ignored (not counted, not re-stamped)"
        );

        // Idempotent: a second pass closes nothing.
        assert_eq!(store.repair_terminal_id_collisions(), 0, "idempotent");
    }

    /// The boot repair must be CONFIRMED-aware: a CONFIRMED real session on a
    /// reused terminal must survive even when an UNCONFIRMED phantom (a later
    /// zone-move / boot re-assert) carries a marginally NEWER `last_seen_at`.
    /// A naive newest-only rank would close the real session — so it would never
    /// restore — keeping a placeholder phantom instead. Mirrors `open_authority_key`.
    #[test]
    fn repair_terminal_id_collisions_keeps_confirmed_over_newer_unconfirmed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let mk = |id: &str, last_seen: i64, confirmed: Option<i64>| {
            let mut r = fixture_rec(id, "open", last_seen, None, None);
            r.terminal_id = "shared".to_string();
            r.confirmed_at = confirmed;
            r
        };
        write_fixture(
            &path,
            vec![
                mk("real-confirmed", 1_000, Some(1_000)),
                mk("phantom-newer", 2_000, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        assert_eq!(store.repair_terminal_id_collisions(), 1);
        assert_eq!(
            store.get("real-confirmed").unwrap().state,
            "open",
            "the confirmed real session survives despite an older last_seen"
        );
        let phantom = store.get("phantom-newer").unwrap();
        assert_eq!(
            phantom.state, "closed",
            "the unconfirmed newer phantom is closed"
        );
        assert_eq!(
            phantom.close_reason.as_deref(),
            Some("superseded-terminal-reuse")
        );
    }

    /// `rekey_session` moves a row from the old id to the new id, updating the
    /// record's own `claude_session_id`, and is a safe no-op on the edge cases.
    #[test]
    fn rekey_session_moves_row_and_guards_edges() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        let mut r = rec("old");
        r.origin = Some(ORIGIN_AUTHORITATIVE.to_string());
        store.record_open(r);

        store.rekey_session("old", "new");
        assert!(store.get("old").is_none(), "old key removed");
        let moved = store.get("new").expect("row present under new id");
        assert_eq!(moved.claude_session_id, "new", "record id updated to match");
        assert_eq!(moved.origin.as_deref(), Some(ORIGIN_AUTHORITATIVE));

        // Durable across a reload.
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store.get("new").is_some());

        // Edge: absent old id — no-op, no panic.
        store.rekey_session("ghost", "whatever");
        assert!(store.get("whatever").is_none());

        // Edge: old == new — no-op.
        store.rekey_session("new", "new");
        assert!(store.get("new").is_some());

        // Edge: target already present — refuse to clobber.
        store.record_open(rec("other"));
        store.rekey_session("other", "new");
        assert!(store.get("other").is_some(), "source kept on refusal");
        assert_eq!(
            store.get("new").unwrap().claude_session_id,
            "new",
            "target untouched on refusal"
        );
    }

    /// `update_title_by_terminal` durably persists a rename keyed by
    /// terminal id (Phase 3 item 4: the rename call sites hold only a
    /// terminal id), survives a reload, and no-ops cleanly on the edges
    /// (unknown terminal, closed record, already-current title).
    #[test]
    fn update_title_by_terminal_persists_rename_and_guards_edges() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("sess-1")); // terminal "term-abc", title "Claude 1"

        store.update_title_by_terminal("term-abc", "634 agent_pusher fix");
        assert_eq!(
            store.get("sess-1").unwrap().title.as_deref(),
            Some("634 agent_pusher fix")
        );

        // Durable: a fresh open from the same path (simulated restart) sees
        // the renamed title, not the spawn-time one.
        let reloaded = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            reloaded.get("sess-1").unwrap().title.as_deref(),
            Some("634 agent_pusher fix"),
            "rename must survive restart"
        );

        // Edge: unknown terminal — no-op, no panic, nothing changed.
        store.update_title_by_terminal("no-such-terminal", "whatever");
        assert_eq!(
            store.get("sess-1").unwrap().title.as_deref(),
            Some("634 agent_pusher fix")
        );

        // Edge: closed record no longer matches (only OPEN rows are keyed by
        // terminal — a fresh PTY may reuse nothing, but a stale closed row
        // must not swallow the rename).
        store.record_close("sess-1", "pty-exit");
        store.update_title_by_terminal("term-abc", "should-not-land");
        assert_eq!(
            store.get("sess-1").unwrap().title.as_deref(),
            Some("634 agent_pusher fix"),
            "a closed record is not renamed"
        );
    }

    /// `remove_session` deletes a row outright (phantom-prune) so it never
    /// resurrects on a future boot, and is a no-op when the id is absent.
    #[test]
    fn remove_session_deletes_row_and_is_noop_when_absent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("phantom"));
        assert!(store.get("phantom").is_some());

        store.remove_session("phantom");
        assert!(store.get("phantom").is_none(), "row deleted");
        // Durable across reload — the row stays gone (not just closed-in-grace).
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store.get("phantom").is_none(), "stays removed after reload");
        assert!(
            store.restorable_records(None, true).is_empty(),
            "a removed phantom is never restorable"
        );
        // Absent id — no panic, no write.
        store.remove_session("ghost");
    }

    #[test]
    fn record_open_inserts_and_persists() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            store.record_open(rec("sess-1"));
            let open = store.open_records();
            assert_eq!(open.len(), 1);
            assert_eq!(open[0].claude_session_id, "sess-1");
            assert_eq!(open[0].state, "open");
            assert!(open[0].opened_at > 0);
            assert_eq!(open[0].opened_at, open[0].last_seen_at);
        }
        // Survives a "restart".
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(store.open_records().len(), 1);
    }

    #[test]
    fn record_open_dedups_by_key_and_preserves_opened_at() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        store.record_open(rec("sess-1"));
        let opened_at = store.open_records()[0].opened_at;

        std::thread::sleep(std::time::Duration::from_millis(2));

        // Re-open the SAME claude session id with a new zone/terminal.
        let mut r2 = rec("sess-1");
        r2.zone_index = 9;
        r2.terminal_id = "term-xyz".to_string();
        r2.title = Some("Claude 1 (moved)".to_string());
        store.record_open(r2);

        let open = store.open_records();
        // Structural dedup: still exactly one record (no duplicate).
        assert_eq!(open.len(), 1, "same claude_session_id must not duplicate");
        assert_eq!(open[0].opened_at, opened_at, "opened_at preserved");
        assert!(open[0].last_seen_at > opened_at, "last_seen_at bumped");
        assert_eq!(open[0].zone_index, 9, "zone refreshed");
        assert_eq!(open[0].terminal_id, "term-xyz", "terminal refreshed");
    }

    #[test]
    fn record_open_reopens_a_closed_record() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("sess-1"));
        store.record_close("sess-1", "poll-dead");
        assert!(store.open_records().is_empty());

        store.record_open(rec("sess-1"));
        let open = store.open_records();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].state, "open");
        assert!(open[0].closed_at.is_none());
        assert!(open[0].close_reason.is_none());
    }

    #[test]
    fn record_close_marks_closed_and_is_noop_when_absent_or_double() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        // Absent → no-op, no panic.
        store.record_close("ghost", "x");

        store.record_open(rec("sess-1"));
        store.record_close("sess-1", "poll-dead");
        assert!(store.open_records().is_empty());

        // Double close → no-op.
        store.record_close("sess-1", "again");

        // Reload and confirm the closed record persisted with its reason.
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store.open_records().is_empty());
    }

    /// The HEALTHY path: the pair the tab carries matches the pair
    /// `record_open` bound, so the close lands on its own record and reports
    /// `Closed`. A `Redirected` here would itself be the bug report.
    #[test]
    fn record_close_checked_closes_its_own_record_when_the_pair_matches() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(auth_on("mine", "term-mine"));
        store.record_open(auth_on("neighbour", "term-neighbour"));

        let outcome = store.record_close_checked("mine", Some("term-mine"), "explicit");

        assert_eq!(
            outcome,
            CloseOutcome::Closed {
                claude_session_id: "mine".to_string()
            }
        );
        assert_eq!(store.get("mine").unwrap().state, "closed");
        assert_eq!(
            store.get("mine").unwrap().close_reason.as_deref(),
            Some("explicit")
        );
        assert_eq!(
            store.get("neighbour").unwrap().state,
            "open",
            "a matched-pair close must not touch any other terminal's record"
        );
    }

    /// THE DEFECT. A tab carrying a STALE `claudeSessionId` — one that keys a
    /// different terminal's record — must close the record its OWN terminal
    /// owns, and must leave the stale target open. Under the old csid-only
    /// contract this closed the foreign record and the live pty's record never
    /// closed at all.
    #[test]
    fn record_close_checked_redirects_a_stale_csid_to_the_callers_own_terminal() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        // The record the stale id actually keys — a DIFFERENT terminal.
        store.record_open(auth_on("stale-foreign", "term-other"));
        // The record the caller's terminal really owns.
        store.record_open(auth_on("live-real", "term-live"));

        let outcome = store.record_close_checked("stale-foreign", Some("term-live"), "explicit");

        assert_eq!(
            outcome,
            CloseOutcome::Redirected {
                requested: "stale-foreign".to_string(),
                closed: "live-real".to_string(),
                terminal_id: "term-live".to_string(),
            }
        );
        assert_eq!(
            store.get("live-real").unwrap().state,
            "closed",
            "the caller's OWN terminal's record is the one that closes"
        );
        assert_eq!(
            store.get("live-real").unwrap().close_reason.as_deref(),
            Some("explicit")
        );
        assert_eq!(
            store.get("stale-foreign").unwrap().state,
            "open",
            "the foreign record the stale id named must NOT be closed"
        );
    }

    /// `latest_open_on_terminal` ranks hook order, then the durable hook stamp,
    /// then `confirmed_at`, then
    /// `last_seen_at` / `opened_at`, then the id — so it is deterministic on a
    /// full tie, never names the excluded id, and ignores closed rows and other
    /// terminals.
    #[test]
    fn latest_open_on_terminal_ranks_deterministically() {
        for _ in 0..32 {
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            // Inserted as `observed` + unconfirmed, which supersedes nothing,
            // then confirmed in place — how several open confirmed rows come to
            // share one terminal without `record_open`'s supersede arm.
            for id in ["b-tied", "a-tied", "c-tied"] {
                let mut r = rec(id);
                r.terminal_id = "term-t".to_string();
                r.origin = Some(ORIGIN_OBSERVED.to_string());
                store.record_open(r);
            }
            store.record_open(auth_on("other-term", "term-elsewhere"));
            store.note_session_start_hook("other-term");
            {
                let mut m = store.map.lock().unwrap();
                for id in ["a-tied", "b-tied", "c-tied"] {
                    let r = m.get_mut(id).unwrap();
                    r.confirmed_at = Some(5);
                    r.last_seen_at = 7;
                    r.opened_at = 7;
                }
            }
            // Full tie: the greatest id, every time.
            assert_eq!(
                store
                    .latest_open_on_terminal("term-t", "nobody")
                    .unwrap()
                    .claude_session_id,
                "c-tied"
            );
            // The excluded id is never the answer.
            assert_eq!(
                store
                    .latest_open_on_terminal("term-t", "c-tied")
                    .unwrap()
                    .claude_session_id,
                "b-tied"
            );
            // A hook outranks every timestamp, and the latest hook wins.
            store.note_session_start_hook("b-tied");
            store.note_session_start_hook("a-tied");
            assert_eq!(
                store
                    .latest_open_on_terminal("term-t", "nobody")
                    .unwrap()
                    .claude_session_id,
                "a-tied"
            );
            // A closed row is not a candidate however recent its hook.
            store.record_close("a-tied", "explicit");
            assert_eq!(
                store
                    .latest_open_on_terminal("term-t", "nobody")
                    .unwrap()
                    .claude_session_id,
                "b-tied"
            );
            assert!(store.latest_open_on_terminal("term-none", "x").is_none());
            assert!(store.latest_open_on_terminal("", "x").is_none());
        }
    }

    /// The redirect must be correct — and DETERMINISTIC — when the caller's
    /// terminal carries more than one open row (the per-terminal single-open-row
    /// invariant is enforced at open and at boot, never in between). It ranks
    /// with `open_authority_key`, so a CONFIRMED row wins over a newer
    /// unconfirmed one, and every candidate is named.
    ///
    /// A first-match `.find()` over the `HashMap` would
    /// close a nondeterministic row here — a worse failure than the silent
    /// no-op it replaces, because it is not reproducible.
    #[test]
    fn record_close_checked_multi_match_closes_the_authoritative_row_deterministically() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // Two open rows on ONE terminal. Built without `record_open`'s
        // supersede arm (an `observed` UNCONFIRMED bind deliberately does not
        // supersede — see `record_open_observed_unconfirmed_does_not_supersede`),
        // which is how this population arises in production.
        let mut confirmed = auth_on("real-confirmed", "term-dup");
        confirmed.confirmed_at = Some(1_000);
        confirmed.last_seen_at = 1_000;
        store.record_open(confirmed);

        let mut newer_unconfirmed = rec("phantom-newer");
        newer_unconfirmed.terminal_id = "term-dup".to_string();
        newer_unconfirmed.origin = Some(ORIGIN_OBSERVED.to_string());
        store.record_open(newer_unconfirmed);

        assert_eq!(
            store
                .open_records()
                .iter()
                .filter(|r| r.terminal_id == "term-dup")
                .count(),
            2,
            "fixture precondition: the terminal really carries two open rows"
        );

        // Run it repeatedly on identical fixtures: the SAME row must win each
        // time, regardless of HashMap iteration order.
        for _ in 0..8 {
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            let mut confirmed = auth_on("real-confirmed", "term-dup");
            confirmed.confirmed_at = Some(1_000);
            confirmed.last_seen_at = 1_000;
            store.record_open(confirmed);
            let mut newer = rec("phantom-newer");
            newer.terminal_id = "term-dup".to_string();
            newer.origin = Some(ORIGIN_OBSERVED.to_string());
            store.record_open(newer);

            let outcome =
                store.record_close_checked("no-such-session", Some("term-dup"), "explicit");

            match outcome {
                CloseOutcome::RedirectedAmbiguous {
                    ref requested,
                    ref closed,
                    ref terminal_id,
                    ref candidates,
                } => {
                    assert_eq!(requested, "no-such-session");
                    assert_eq!(
                        closed, "real-confirmed",
                        "the CONFIRMED row outranks a newer unconfirmed one"
                    );
                    assert_eq!(terminal_id, "term-dup");
                    assert_eq!(
                        candidates,
                        &vec!["phantom-newer".to_string(), "real-confirmed".to_string()],
                        "every colliding row is named, in a deterministic order"
                    );
                }
                other => panic!("expected RedirectedAmbiguous, got {other:?}"),
            }
            assert_eq!(store.get("real-confirmed").unwrap().state, "closed");
            assert_eq!(
                store.get("phantom-newer").unwrap().state,
                "open",
                "only the ranked winner closes"
            );
        }
    }

    /// A close that resolves to nothing mutates nothing, fires no observer, and
    /// is reported as `NotFound` — never as a success.
    #[test]
    fn record_close_checked_not_found_mutates_nothing_and_fires_no_observer() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let fired = std::sync::Arc::new(AtomicUsize::new(0));
        {
            let fired = fired.clone();
            store.attach_close_observer(move |_| {
                fired.fetch_add(1, Ordering::SeqCst);
            });
        }
        store.record_open(auth_on("bystander", "term-bystander"));

        let outcome = store.record_close_checked("unknown-sess", Some("term-gone"), "explicit");

        assert_eq!(
            outcome,
            CloseOutcome::NotFound {
                requested: "unknown-sess".to_string(),
                terminal_id: Some("term-gone".to_string()),
            }
        );
        assert_eq!(
            store.get("bystander").unwrap().state,
            "open",
            "an unresolvable close must not fall back onto some other row"
        );
        assert_eq!(fired.load(Ordering::SeqCst), 0, "no observer on NotFound");
    }

    /// The account-migration hand-off: the respawn re-keys the session's row
    /// onto the NEW terminal while the old PTY is still alive, then the old
    /// PTY is closed. Its exit-close names `(session, old terminal)`, which no
    /// open row owns — without the register that is a mis-bound `NotFound`
    /// (a `warn!`) on every migration. With it: `Superseded`, nothing mutated,
    /// no observer (coord must not see a `Closed` for a live session), and
    /// the entry is consumed so a genuinely stale close of the same id later
    /// still surfaces as `NotFound`.
    #[test]
    fn record_close_checked_answers_a_superseded_terminal_without_touching_the_live_row() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let fired = std::sync::Arc::new(AtomicUsize::new(0));
        {
            let fired = fired.clone();
            store.attach_close_observer(move |_| {
                fired.fetch_add(1, Ordering::SeqCst);
            });
        }
        // The session opens on the old terminal, then the respawn re-keys the
        // SAME row onto the new one (what `record_pinned_session_open` does).
        store.record_open(auth_on("moving", "term-old"));
        store.record_open(auth_on("moving", "term-new"));
        assert_eq!(store.get("moving").unwrap().terminal_id, "term-new");

        store.mark_terminal_superseded("term-old", "term-new");
        let outcome = store.record_close_checked("moving", Some("term-old"), "pty-exit");

        assert_eq!(
            outcome,
            CloseOutcome::TerminalSuperseded {
                requested: "moving".to_string(),
                terminal_id: "term-old".to_string(),
            }
        );
        let live = store.get("moving").unwrap();
        assert_eq!(live.state, "open", "the live row must not be closed");
        assert_eq!(live.terminal_id, "term-new");
        assert!(live.close_reason.is_none());
        assert_eq!(
            fired.load(Ordering::SeqCst),
            0,
            "no coord Closed for a live session"
        );

        // Consumed: the same close again is the ordinary mis-bound answer.
        assert_eq!(
            store.record_close_checked("moving", Some("term-old"), "pty-exit"),
            CloseOutcome::NotFound {
                requested: "moving".to_string(),
                terminal_id: Some("term-old".to_string()),
            }
        );
        // And the new terminal's own close still works as a real close.
        assert_eq!(
            store.record_close_checked("moving", Some("term-new"), "explicit"),
            CloseOutcome::Closed {
                claude_session_id: "moving".to_string()
            }
        );
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    /// Phase 0 probe 6 of plan
    /// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`:
    /// a record-close for a HANDED-OFF terminal — the webview's `pty-exit`
    /// naming it, or a session-only close of a record open on it — closes
    /// nothing, fires no coord `Closed` observer, and leaves the workdir's
    /// coord-mcp nonce valid; the same close for a terminal NOT handed off
    /// does all three (the non-vacuous baseline).
    #[test]
    fn a_handed_off_terminal_close_neither_closes_the_record_nor_revokes_the_nonce() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let fired = std::sync::Arc::new(AtomicUsize::new(0));
        {
            let fired = fired.clone();
            store.attach_close_observer(move |_| {
                fired.fetch_add(1, Ordering::SeqCst);
            });
        }
        let wd = format!("D:/handoff-wt-{}", uuid::Uuid::now_v7());
        let mut handed = auth_on("handed", "term-handed");
        handed.working_dir = Some(wd.clone());
        store.record_open(handed);
        let nonce = crate::coord_mcp::register_proxy_nonce(&wd, None, None);
        assert!(crate::coord_mcp::proxy_nonce_is_valid(&nonce));

        store.mark_terminal_handed_off("term-handed");
        assert_eq!(
            store.record_close_checked("handed", Some("term-handed"), "pty-exit"),
            CloseOutcome::TerminalHandedOff {
                requested: "handed".to_string(),
                terminal_id: "term-handed".to_string(),
            }
        );
        // A session-only close (no terminal named) is refused too.
        store.record_close("handed", "no-terminal");
        let live = store.get("handed").unwrap();
        assert_eq!(
            live.state, "open",
            "the next runner adopts this very record"
        );
        assert!(live.close_reason.is_none());
        assert_eq!(fired.load(Ordering::SeqCst), 0, "no coord Closed");
        assert!(
            crate::coord_mcp::proxy_nonce_is_valid(&nonce),
            "the live claude's coord-mcp nonce must survive the handoff"
        );
        // Withdrawn (the terminal is live here again): a close is real again,
        // checked below once the D5 read is done.
        // D5: the adopted pane's row is still the ONE restore candidate for its
        // session — not closed, so not dropped, and not duplicated.
        let offered: Vec<String> = store
            .restorable_records(None, false)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        assert_eq!(offered.iter().filter(|id| *id == "handed").count(), 1);
        store.unmark_terminal_handed_off("term-handed");
        assert_eq!(
            store.record_close_checked("handed", Some("term-handed"), "explicit"),
            CloseOutcome::Closed {
                claude_session_id: "handed".to_string()
            },
            "an unmarked terminal's close is a real close"
        );
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert!(!crate::coord_mcp::proxy_nonce_is_valid(&nonce));

        // Baseline: the same close for a terminal that was NOT handed off.
        let wd2 = format!("D:/kill-wt-{}", uuid::Uuid::now_v7());
        let mut killed = auth_on("killed", "term-killed");
        killed.working_dir = Some(wd2.clone());
        store.record_open(killed);
        let nonce2 = crate::coord_mcp::register_proxy_nonce(&wd2, None, None);
        assert_eq!(
            store.record_close_checked("killed", Some("term-killed"), "pty-exit"),
            CloseOutcome::Closed {
                claude_session_id: "killed".to_string()
            }
        );
        assert_eq!(store.get("killed").unwrap().state, "closed");
        assert_eq!(fired.load(Ordering::SeqCst), 2);
        assert!(!crate::coord_mcp::proxy_nonce_is_valid(&nonce2));
    }

    /// The register is keyed by terminal id alone: a superseded entry must not
    /// intercept a close that names a DIFFERENT terminal; a blank id is never
    /// registered; and `unmark` withdraws an entry that will never be consumed
    /// (the old PTY was already gone when the migration went to close it).
    #[test]
    fn superseded_register_matches_only_the_named_terminal() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(auth_on("a", "term-a"));
        store.mark_terminal_superseded("term-elsewhere", "term-x");
        store.mark_terminal_superseded("   ", "term-x");
        assert_eq!(
            store.superseded_terminal_count(),
            1,
            "a blank id is never registered"
        );

        assert_eq!(
            store.record_close_checked("a", Some("term-a"), "explicit"),
            CloseOutcome::Closed {
                claude_session_id: "a".to_string()
            }
        );
        assert_eq!(
            store.superseded_terminal_count(),
            1,
            "a different terminal's close consumes nothing"
        );

        store.unmark_terminal_superseded("term-elsewhere");
        store.unmark_terminal_superseded("never-marked");
        assert_eq!(store.superseded_terminal_count(), 0);
    }

    /// `expect_terminal_id == None` is byte-identical to the historical
    /// csid-only close on the same fixture — the internal closers
    /// (`poll-dead`, `never-started`, `no-terminal`) keep their
    /// semantics exactly.
    #[test]
    fn record_close_checked_without_a_terminal_matches_legacy_record_close() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(auth_on("sess", "term-x"));

        // Closes despite naming no terminal, and despite the row living on a
        // terminal the caller never mentions.
        assert_eq!(
            store.record_close_checked("sess", None, "poll-dead"),
            CloseOutcome::Closed {
                claude_session_id: "sess".to_string()
            }
        );
        assert_eq!(store.get("sess").unwrap().state, "closed");
        assert_eq!(
            store.get("sess").unwrap().close_reason.as_deref(),
            Some("poll-dead")
        );
        // Repeat / absent closes stay no-ops.
        assert_eq!(
            store.record_close_checked("sess", None, "again"),
            CloseOutcome::AlreadyClosed {
                claude_session_id: "sess".to_string()
            }
        );
        assert_eq!(
            store.get("sess").unwrap().close_reason.as_deref(),
            Some("poll-dead"),
            "a repeat close does not re-stamp the reason"
        );
        assert_eq!(
            store.record_close_checked("ghost", None, "x"),
            CloseOutcome::NotFound {
                requested: "ghost".to_string(),
                terminal_id: None,
            }
        );
    }

    /// The provider-less-shell carve-out: a plain shell's provisional row is
    /// retired `never-started` WHILE ITS TERMINAL IS ALIVE, by design. The
    /// user then closes that tab. That must read as a benign repeat close of
    /// this terminal's own record — not as a resolution failure, and above all
    /// not as a redirect onto some other terminal's live session.
    #[test]
    fn record_close_checked_repeat_close_of_own_retired_row_is_already_closed() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(auth_on("bare-shell", "term-shell"));
        store.record_open(auth_on("someone-else", "term-else"));
        store.record_close("bare-shell", "never-started");

        let outcome = store.record_close_checked("bare-shell", Some("term-shell"), "explicit");

        assert_eq!(
            outcome,
            CloseOutcome::AlreadyClosed {
                claude_session_id: "bare-shell".to_string()
            }
        );
        assert_eq!(
            store.get("bare-shell").unwrap().close_reason.as_deref(),
            Some("never-started"),
            "the by-design retirement reason is not overwritten"
        );
        assert_eq!(
            store.get("someone-else").unwrap().state,
            "open",
            "a zero-open-row terminal must not redirect onto a neighbour"
        );
    }

    /// Under a redirect the close observer must fire for the record ACTUALLY
    /// closed, never the one requested — otherwise coord's row for the live
    /// session is evicted while the dead one leaks.
    #[test]
    fn record_close_checked_redirect_fires_observer_with_the_redirected_to_id() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        {
            let seen = seen.clone();
            store.attach_close_observer(move |csid| seen.lock().unwrap().push(csid.to_string()));
        }
        store.record_open(auth_on("stale-foreign", "term-other"));
        store.record_open(auth_on("live-real", "term-live"));

        store.record_close_checked("stale-foreign", Some("term-live"), "pty-exit");

        assert_eq!(
            *seen.lock().unwrap(),
            vec!["live-real".to_string()],
            "the observer sees the id that closed, not the id that was asked for"
        );
    }

    #[test]
    fn close_observer_fires_only_on_real_open_to_closed_transitions() {
        let _amb = crate::test_env::isolated_ambient();
        // Fabric Phase 3 (review W2): the observer must see every REAL
        // open→closed flip exactly once — never an absent-id close, never a
        // repeat close. Unattached stores (every other test) stay no-op.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();

        let fired = std::sync::Arc::new(AtomicUsize::new(0));
        let last: std::sync::Arc<std::sync::Mutex<String>> = Default::default();
        {
            let fired = fired.clone();
            let last = last.clone();
            store.attach_close_observer(move |csid| {
                fired.fetch_add(1, Ordering::SeqCst);
                *last.lock().unwrap() = csid.to_string();
            });
        }

        // Absent id → no fire.
        store.record_close("ghost", "x");
        assert_eq!(fired.load(Ordering::SeqCst), 0);

        // Real transition → fires once with the csid.
        store.record_open(rec("sess-1"));
        store.record_close("sess-1", "poll-dead");
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert_eq!(last.lock().unwrap().as_str(), "sess-1");

        // Repeat close → no refire.
        store.record_close("sess-1", "again");
        assert_eq!(fired.load(Ordering::SeqCst), 1);

        // Reopen + close again → a second REAL transition fires again.
        store.record_open(rec("sess-1"));
        store.record_close("sess-1", "poll-dead");
        assert_eq!(fired.load(Ordering::SeqCst), 2);
    }

    /// A resume under the same id starts a new run: the previous run's
    /// wind-down outcome is cleared when the CLOSED record re-opens, and kept
    /// when an already-open record is re-recorded.
    #[test]
    fn reopening_a_closed_record_clears_its_wind_down_outcome() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec("sess-1"));
        store.set_wind_down_outcome("sess-1", WIND_DOWN_EXIT_STUCK, WIND_DOWN_ARM_DRAIN, 1_000);
        store.record_open(rec("sess-1"));
        assert_eq!(
            store.get("sess-1").unwrap().wind_down_outcome.as_deref(),
            Some(WIND_DOWN_EXIT_STUCK)
        );
        store.set_wind_down_outcome(
            "sess-1",
            WIND_DOWN_CLOSED,
            WIND_DOWN_ARM_FINISHED_CLOSE,
            2_000,
        );
        store.record_close("sess-1", CLOSE_REASON_EXPLICIT);
        store.record_open(rec("sess-1"));
        let r = store.get("sess-1").unwrap();
        assert_eq!(r.wind_down_outcome, None);
        assert_eq!(r.wind_down_at, None);
        assert_eq!(r.wind_down_arm, None);
    }

    #[test]
    fn restorable_records_includes_open_and_in_grace_pty_exit_only() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        // An open record (hard-crash case) — IS restorable.
        store.record_open(rec("open-sess"));
        // A pty-exit close (graceful-restart case) — IS restorable while in grace.
        store.record_open(rec("pty-exit-sess"));
        store.record_close("pty-exit-sess", "pty-exit");
        // An explicit/user close — is NOT restorable.
        store.record_open(rec("user-closed-sess"));
        store.record_close("user-closed-sess", "explicit");
        // A pty-exit close aged beyond the grace window — is NOT restorable.
        store.record_open(rec("stale-pty-exit-sess"));
        store.record_close("stale-pty-exit-sess", "pty-exit");

        let now = Utc::now().timestamp_millis();

        // Age the stale pty-exit record's closed_at past the grace window.
        age_persisted_records(&store, &path, |m| {
            m.get_mut("stale-pty-exit-sess").unwrap().closed_at =
                Some(now - RESTORABLE_PTY_EXIT_MS - 1000);
        });
        let store = SessionLifecycleStore::open(&path).unwrap();

        let mut ids: Vec<String> = store
            .restorable_records(None, true)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            vec!["open-sess".to_string(), "pty-exit-sess".to_string()],
            "open + in-grace pty-exit restorable; explicit + stale-pty-exit excluded"
        );

        // open_records() keeps strict-open semantics (only the open one).
        let open_ids: Vec<String> = store
            .open_records()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        assert_eq!(open_ids, vec!["open-sess".to_string()]);
    }

    /// THE headline behaviour of plan
    /// `2026-09-01-session-finished-marker-and-unfinished-resume`: a rebuilt
    /// runner brings back only the UNFINISHED sessions.
    ///
    /// Finished outranks every liveness arm — an `open` row that would otherwise
    /// be admitted unconditionally is excluded once marked.
    #[test]
    fn restorable_records_excludes_finished_sessions() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        store.record_open(rec("unfinished-open"));
        store.record_open(rec("finished-open"));
        store.record_open(rec("finished-pty-exit"));
        store.record_close("finished-pty-exit", "pty-exit");

        let _ = store.set_finished("finished-open", true, Some("work landed".into()));
        let _ = store.set_finished("finished-pty-exit", true, None);

        let ids: Vec<String> = store
            .restorable_records(None, true)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();

        assert_eq!(
            ids,
            vec!["unfinished-open".to_string()],
            "a finished session is never restorable — not while `open`, and not \
             within the pty-exit grace either"
        );
    }

    /// `finished` is the WORK axis and `state` is LIVENESS. Marking must not
    /// close the session, and closing must not finish it — collapsing the two is
    /// the mistake the field exists to avoid.
    #[test]
    fn finishing_a_session_never_touches_its_liveness_state() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        store.record_open(rec("live"));
        let after = store
            .set_finished("live", true, Some("done".into()))
            .expect("marking a known session reports the new record")
            .record;

        assert_eq!(
            after.state, "open",
            "marking finished must NOT close the PTY"
        );
        assert!(after.closed_at.is_none());
        assert!(after.finished_at.is_some());
        assert_eq!(after.finish_reason.as_deref(), Some("done"));
        assert!(
            !after.finish_synced,
            "a fresh mark is unsynced — coord is still owed the write"
        );

        // And the converse: closing a session says nothing about its work axis.
        store.record_open(rec("other"));
        store.record_close("other", "pty-exit");
        let closed = store
            .all_records()
            .into_iter()
            .find(|r| r.claude_session_id == "other")
            .unwrap();
        assert_eq!(closed.state, "closed");
        assert!(
            closed.finished_at.is_none(),
            "a crashed/exited session is CLOSED, not FINISHED"
        );
    }

    /// A finish coord holds and this store does not is taken over with coord's
    /// own time, as already synced, and nothing is sent. A mark that is as new
    /// stays; an older one gives way, with its reason and its row.
    #[test]
    fn a_finish_coord_already_holds_is_taken_over_and_not_sent_again() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        let sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let sent = sent.clone();
            store.attach_finish_observer(move |_| {
                sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession)
            });
        }
        let row = uuid::Uuid::new_v4();
        assert!(store.adopt_finish("nobody", 5_000, Some(row)).is_none());

        store.record_open(rec("s"));
        let taken = store.adopt_finish("s", 5_000, Some(row)).expect("taken");
        assert_eq!(taken.finished_at, Some(5_000));
        assert!(taken.finish_synced);
        assert_eq!(taken.finish_coord_session_id, Some(row));
        assert_eq!(store.get("s").unwrap().finished_at, Some(5_000));
        assert!(store.adopt_finish("s", 5_000, Some(row)).is_none());
        assert!(store.adopt_finish("s", 4_000, Some(row)).is_none());
        assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 0);

        // An own mark that is older than what coord says gives way.
        let own = store.set_finished("s", true, Some("mine".into())).unwrap();
        let own_at = own.record.finished_at.unwrap();
        assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 1);
        let later = store.adopt_finish("s", own_at + 10, None).expect("newer");
        assert_eq!(later.finished_at, Some(own_at + 10));
        assert!(later.finish_synced);
        assert_eq!(later.finish_reason, None);
        assert_eq!(later.finish_coord_session_id, None);
        assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 1);

        // It survives a reload like any other mark.
        drop(store);
        let again = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(again.get("s").unwrap().finished_at, Some(own_at + 10));
    }

    /// Taking a finish back clears exactly the mark the caller judged, runs the
    /// caller's own message to coord in the same step, and never the finish
    /// observer. A mark that has moved since is left alone and nothing is told.
    #[test]
    fn a_finish_is_taken_back_only_while_it_is_the_one_that_was_judged() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("t.json")).unwrap();
        store.record_open(rec("s"));
        let first = store
            .set_finished("s", true, Some("done".into()))
            .unwrap()
            .record
            .finished_at
            .unwrap();
        let sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let sent = sent.clone();
            store.attach_finish_observer(move |_| {
                sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession)
            });
        }
        assert_eq!(store.take_finish_back("s", first + 1, |_| "told"), None);
        assert_eq!(store.get("s").unwrap().finished_at, Some(first));
        assert_eq!(store.take_finish_back("nobody", first, |_| "told"), None);

        let told = store.take_finish_back("s", first, |rec| {
            assert!(store.finish_forward_held());
            (rec.finished_at, rec.finish_reason.clone())
        });
        assert_eq!(told, Some((None, None)));
        assert_eq!(store.get("s").unwrap().finished_at, None);
        assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 0);

        // The next mark is stamped past the one taken back, so a late answer
        // to the old one cannot be read as an answer to the new one.
        let next = store
            .set_finished("s", true, None)
            .unwrap()
            .record
            .finished_at
            .unwrap();
        assert!(next > first);
    }

    /// A second finish that carries a reason is a new declaration: it
    /// RESTAMPS the mark (always a DIFFERENT stamp), clears `finish_synced` and re-sends
    /// the finish carrying the NEW stamp — so a revived session finished again
    /// is dated by its second finish. A reason-less re-finish is the
    /// read-back / retry door and moves nothing. Unmark must clear the marker,
    /// the reason and the sync flag together.
    #[test]
    fn a_second_finish_restamps_and_re_sends_and_unmark_leaves_no_residue() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        // The finished_at of every record the observer was handed — i.e. of
        // every coord write that was (re-)sent.
        let sent: std::sync::Arc<std::sync::Mutex<Vec<Option<i64>>>> = Default::default();
        {
            let sent = sent.clone();
            store.attach_finish_observer(move |rec| {
                sent.lock().unwrap().push(rec.finished_at);
                FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession)
            });
        }

        store.record_open(rec("s"));
        let first = store.set_finished("s", true, Some("r1".into())).unwrap();
        assert_eq!(first.changed, FinishChange::Marker);
        let stamped = first.record.finished_at.unwrap();
        assert_eq!(*sent.lock().unwrap(), vec![Some(stamped)]);

        // The read-back: reason-less, so it reads and moves nothing.
        let read = store.set_finished("s", true, None).unwrap();
        assert_eq!(
            read.changed,
            FinishChange::None,
            "a reason-less re-finish is a read — no write, no restamp"
        );
        assert_eq!(read.record.finished_at, Some(stamped));
        assert_eq!(
            sent.lock().unwrap().len(),
            2,
            "on an UNSYNCED mark the read re-offers the owed write (the retry door)"
        );
        assert_eq!(
            sent.lock().unwrap()[1],
            Some(stamped),
            "with the SAME stamp"
        );

        store.mark_finish_synced("s", Some(stamped));
        assert!(store.get("s").unwrap().finish_synced);
        assert_eq!(
            store.set_finished("s", true, None).unwrap().coord,
            FinishSync::LocalOnly(LocalOnlyReason::NotRequeued),
            "a reason-less read on a SYNCED mark owes coord nothing"
        );
        assert_eq!(
            store.get("s").unwrap().finished_at,
            Some(stamped),
            "and the read-back still sees the synced mark it is reading"
        );
        assert!(store.get("s").unwrap().finish_synced);
        assert_eq!(sent.lock().unwrap().len(), 2);

        // The session is revived and finishes AGAIN: a declaration, with a
        // reason. Even the SAME reason restamps.
        let again = store.set_finished("s", true, Some("r1".into())).unwrap();
        assert_eq!(
            again.changed,
            FinishChange::Marker,
            "a second declared finish rewrites the mark itself"
        );
        let restamped = again.record.finished_at.unwrap();
        assert_ne!(
            restamped, stamped,
            "the second finish is dated by itself, never by the first"
        );
        assert!(
            !again.record.finish_synced,
            "a restamped mark is unsynced — coord is owed the new time"
        );
        assert_eq!(
            again.coord,
            FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession),
            "the restamp was handed to the forwarder, not reported not_requeued"
        );
        assert_eq!(
            sent.lock().unwrap().last(),
            Some(&Some(restamped)),
            "the re-sent write carries the NEW stamp"
        );
        let on_disk = SessionLifecycleStore::open(&path)
            .unwrap()
            .get("s")
            .expect("persisted");
        assert_eq!(
            on_disk.finished_at,
            Some(restamped),
            "the restamp is durable"
        );
        assert!(!on_disk.finish_synced);

        let un = store.set_finished("s", false, None).unwrap();
        assert_eq!(un.changed, FinishChange::Marker);
        let un = un.record;
        assert!(un.finished_at.is_none());
        assert!(un.finish_reason.is_none(), "the reason is cleared with it");
        assert!(
            !un.finish_synced,
            "the sync flag is cleared too — an unmarked session owes coord \
             nothing about a marker it no longer has"
        );

        assert!(
            matches!(
                store.set_finished("nope", true, None),
                Err(SetFinishedError::UnknownSession)
            ),
            "an unknown session is UnknownSession, never a panic or a phantom record"
        );
    }

    /// An unmark then a re-mark is stamped through `restamp_at` like a direct
    /// re-finish, so the new mark never carries the stamp the unmark cleared.
    #[test]
    fn a_re_mark_after_an_unmark_never_reuses_the_cleared_stamp() {
        // Back-to-back mark/unmark/re-mark lands inside one millisecond on most
        // iterations, which is exactly the window where the re-mark used to
        // take the cleared stamp again (CI, qontinui-runner#3139 run
        // 44964663935). Many iterations make that window near-certain.
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec("s"));
        // Every stamp, not only the previous one: two cycles in one
        // millisecond must not come back to an earlier mark's stamp.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let at = store
                .set_finished("s", true, None)
                .unwrap()
                .record
                .finished_at
                .unwrap();
            assert!(seen.insert(at), "a re-mark reused an earlier stamp {at}");
            store.set_finished("s", false, None).unwrap();
        }
    }

    #[test]
    fn a_new_stamp_clears_every_earlier_one_and_never_runs_far_ahead() {
        assert_eq!(restamp_at(1_000, 1_000), 1_001, "equal-now moves past it");
        assert_eq!(restamp_at(1_001, 1_000), 1_002, "behind the high-water too");
        assert_eq!(
            restamp_at(1_000, 5_000),
            5_000,
            "a later clock is taken as-is"
        );
        assert_eq!(
            restamp_at(10_000, 400),
            400,
            "a clock stepped far back is not dated into the future"
        );
    }

    /// Review round 2, L-a: every observer hand-off — a fresh mark, the
    /// no-op retry's snapshot, an unmark — runs with `finish_forward` held,
    /// so a concurrent unmark cannot enqueue between a snapshot and its
    /// forward and leave coord `finished` for an unmarked record.
    #[test]
    fn set_finished_holds_the_forward_serializer_across_the_observer() {
        let dir = tempdir().unwrap();
        let store =
            std::sync::Arc::new(SessionLifecycleStore::open(dir.path().join("s.json")).unwrap());
        let held: std::sync::Arc<std::sync::Mutex<Vec<bool>>> = Default::default();
        {
            let weak = std::sync::Arc::downgrade(&store);
            let held = held.clone();
            store.attach_finish_observer(move |_rec| {
                let store = weak.upgrade().expect("store alive");
                held.lock()
                    .unwrap()
                    .push(store.finish_forward.try_lock().is_err());
                FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession)
            });
        }
        store.record_open(rec("s"));
        let _ = store.set_finished("s", true, None); // fresh mark
        let _ = store.set_finished("s", true, None); // no-op retry (unsynced)
        let _ = store.set_finished("s", false, None); // unmark
        assert_eq!(
            *held.lock().unwrap(),
            vec![true, true, true],
            "the serializer is held for every forward"
        );
        assert!(
            store.finish_forward.try_lock().is_ok(),
            "and released when set_finished returns"
        );
    }

    /// Review (adoption) M2: the late-delivery door reads AND runs its
    /// enqueue with `finish_forward` held, so it serializes against an unmark
    /// exactly as `set_finished`'s own forwards do.
    #[test]
    fn late_delivery_door_holds_the_forward_serializer() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec("s"));
        let _ = store.set_finished("s", true, None);
        let (ids, held) = store.with_unsynced_finished_records(|recs| {
            (
                recs.into_iter()
                    .map(|r| r.claude_session_id)
                    .collect::<Vec<_>>(),
                store.finish_forward.try_lock().is_err(),
            )
        });
        assert_eq!(ids, vec!["s".to_string()], "the unsynced mark is offered");
        assert!(held, "the serializer is held while the delivery runs");
        assert!(
            store.finish_forward.try_lock().is_ok(),
            "and released when the door returns"
        );
    }

    /// A restamp always clears the old stamp: two finishes inside one
    /// millisecond, or a clock less than a second behind, give one past it;
    /// a clock stepped back a second or more dates the new finish at `now`
    /// rather than pushing it far into the future.
    #[test]
    fn a_restamp_always_differs_and_never_runs_far_ahead_of_the_clock() {
        assert_eq!(restamp_at(1_000, 1_000), 1_001, "equal-now still differs");
        assert_eq!(
            restamp_at(1_000, 5_000),
            5_000,
            "a later clock is taken as is"
        );
        assert_eq!(
            restamp_at(1_000, 400),
            1_001,
            "a clock less than a second behind still clears the old stamp"
        );
        assert_eq!(
            restamp_at(5_000, 400),
            400,
            "a clock stepped far back is not pushed into the future"
        );
        for (prev, now) in [(1_000, 1_000), (1_000, 5_000), (1_000, 400)] {
            assert_ne!(restamp_at(prev, now), prev);
        }
    }

    /// Review (adoption) L1, as amended by the restamp: a blank reason on an
    /// already-finished mark is no reason — a read that rewrites nothing
    /// (`changed: none`). Any real reason, the stored one included, is a new
    /// declaration that restamps the mark (`changed: marker`).
    #[test]
    fn a_blank_reason_rewrites_nothing_and_any_reason_restamps() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec("s"));
        let stamped = store
            .set_finished("s", true, Some("done".into()))
            .expect("fresh mark")
            .record
            .finished_at;
        for r in ["", "   "] {
            let out = store
                .set_finished("s", true, Some(r.to_string()))
                .expect("known id");
            assert_eq!(
                out.changed,
                FinishChange::None,
                "reason {r:?} rewrote nothing"
            );
            assert_eq!(out.record.finish_reason.as_deref(), Some("done"));
            assert_eq!(out.record.finished_at, stamped, "and moved nothing");
        }
        let mut last = stamped;
        for r in ["done", "other"] {
            let out = store
                .set_finished("s", true, Some(r.to_string()))
                .expect("known id");
            assert_eq!(out.changed, FinishChange::Marker, "reason {r:?} restamps");
            assert_eq!(out.record.finish_reason.as_deref(), Some(r));
            assert_ne!(out.record.finished_at, last, "reason {r:?} moved the stamp");
            last = out.record.finished_at;
        }
    }

    /// The finish observer is the producer seam for coord's `Finished` outbox
    /// row: it must fire for a fresh mark and re-fire for a no-op repeat while
    /// the mark is UNSYNCED (the retry door), stay silent on a no-op unmark
    /// and on an unknown id, and — once coord has ACKed — stay silent on a
    /// reason-less re-finish but fire for a reason-carrying one (a restamp).
    #[test]
    fn finish_observer_fires_only_while_a_coord_write_is_owed() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        // (csid, finished?) per notification.
        let seen: std::sync::Arc<std::sync::Mutex<Vec<(String, bool)>>> = Default::default();
        {
            let seen = seen.clone();
            store.attach_finish_observer(move |rec| {
                seen.lock()
                    .unwrap()
                    .push((rec.claude_session_id.clone(), rec.finished_at.is_some()));
                FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession)
            });
        }
        store.record_open(rec("s"));

        let _ = store.set_finished("ghost", true, None);
        let _ = store.set_finished("s", false, None);
        assert!(
            seen.lock().unwrap().is_empty(),
            "an unknown id and a no-op unmark never fire"
        );

        let _ = store.set_finished("s", true, None);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("s".to_string(), true)],
            "fresh mark fires"
        );

        let _ = store.set_finished("s", true, None);
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "a no-op repeat on an UNSYNCED mark re-fires — the retry door"
        );

        let _ = store.set_finished("s", true, Some("reason".into()));
        assert_eq!(
            seen.lock().unwrap().len(),
            3,
            "a reason-carrying re-finish on an UNSYNCED mark restamps and re-fires"
        );

        store.mark_finish_synced("s", None);
        let _ = store.set_finished("s", true, None);
        assert_eq!(
            seen.lock().unwrap().len(),
            3,
            "once coord has ACKed, a reason-less no-op owes coord nothing"
        );
        let _ = store.set_finished("s", true, Some("later reason".into()));
        assert_eq!(
            *seen.lock().unwrap().last().unwrap(),
            ("s".to_string(), true),
            "but a reason-carrying re-finish on a SYNCED mark restamps, so coord \
             is owed — and sent — the new finish"
        );
        assert_eq!(seen.lock().unwrap().len(), 4);

        let _ = store.set_finished("s", false, None);
        assert_eq!(
            seen.lock().unwrap().last(),
            Some(&("s".to_string(), false)),
            "a real unmark fires, so coord is told the session is NOT finished"
        );
    }

    /// After mark → unmark → re-mark, the first mark's late ACK must not stamp
    /// the second mark synced before the second write has drained.
    #[test]
    fn a_stale_ack_never_syncs_a_newer_mark() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec("s"));

        let first = store
            .set_finished("s", true, None)
            .unwrap()
            .record
            .finished_at;
        let _ = store.set_finished("s", false, None);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let second = store
            .set_finished("s", true, None)
            .unwrap()
            .record
            .finished_at;
        assert_ne!(first, second);

        store.mark_finish_synced("s", first);
        assert!(!store.get("s").unwrap().finish_synced, "stale ACK ignored");

        store.mark_finish_synced("s", second);
        assert!(
            store.get("s").unwrap().finish_synced,
            "the matching ACK stamps"
        );
    }

    /// An ACK that arrives after the operator unmarked the session must not
    /// resurrect the marker.
    #[test]
    fn a_late_sync_ack_never_resurrects_a_cleared_marker() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        store.record_open(rec("s"));
        let _ = store.set_finished("s", true, None);
        let _ = store.set_finished("s", false, None);

        store.mark_finish_synced("s", None); // the in-flight ACK lands late

        let snap = store
            .all_records()
            .into_iter()
            .find(|r| r.claude_session_id == "s")
            .unwrap();
        assert!(snap.finished_at.is_none(), "still unmarked");
        assert!(!snap.finish_synced, "and still unsynced");
    }

    /// Every record already on disk predates these three fields. Without
    /// `#[serde(default)]` the WHOLE registry fails to deserialize on the first
    /// boot after the upgrade — losing exactly the sessions this feature exists
    /// to preserve.
    #[test]
    fn legacy_records_without_the_finish_fields_still_deserialize() {
        let legacy = r#"{
            "claudeSessionId": "legacy-1",
            "pageId": "default",
            "zoneIndex": 0,
            "terminalId": "term-1",
            "openedAt": 1,
            "lastSeenAt": 2,
            "state": "open"
        }"#;
        let rec: TerminalSessionRecord =
            serde_json::from_str(legacy).expect("a pre-finish record must still load");
        assert_eq!(rec.claude_session_id, "legacy-1");
        assert!(rec.finished_at.is_none());
        assert!(rec.finish_reason.is_none());
        assert!(!rec.finish_synced);
    }

    /// B5 (phantom-id plan): with a transcript probe attached, every history
    /// entry carries the write-time restorability verdict — so a recovery line
    /// naming a phantom id says so, instead of looking identical to a healthy
    /// one (the 2026-07-08 failure). Without a probe the fields stay absent.
    #[test]
    fn snapshot_history_stamps_restorability_when_a_probe_is_attached() {
        #[derive(Debug)]
        struct FakeProbe;
        impl TranscriptProbe for FakeProbe {
            fn transcript_exists(&self, session_id: &str, _wd: Option<&str>) -> bool {
                session_id == "sess-1"
            }
        }

        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let history_path = dir.path().join("session-snapshots.jsonl");
        store.attach_snapshot_history(Arc::new(
            crate::session::snapshot_history::SnapshotHistory::open(&history_path).unwrap(),
        ));
        store.attach_transcript_probe(Arc::new(FakeProbe));

        let last_line = |path: &Path| -> serde_json::Value {
            let contents = std::fs::read_to_string(path).unwrap_or_default();
            let line = contents.lines().filter(|l| !l.trim().is_empty()).last();
            serde_json::from_str(line.expect("a snapshot line")).unwrap()
        };

        // A transcript-backed, CONFIRMED session → restorable:true.
        let mut healthy = rec("sess-1");
        healthy.confirmed_at = Some(42);
        store.record_open(healthy);
        let s = &last_line(&history_path)["sessions"][0];
        assert_eq!(s["claudeSessionId"], "sess-1");
        assert_eq!(s["transcriptExists"], true);
        assert_eq!(
            s["restorable"], true,
            "the newest entry carries restorable:true + a real id"
        );

        // A phantom (no transcript, unconfirmed) → the line names it as such.
        let mut phantom = rec("0b32d739");
        phantom.terminal_id = "943aa0b6".to_string();
        phantom.confirmed_at = None;
        store.record_open(phantom);
        let sessions = last_line(&history_path)["sessions"]
            .as_array()
            .unwrap()
            .clone();
        let p = sessions
            .iter()
            .find(|s| s["claudeSessionId"] == "0b32d739")
            .expect("the phantom is in the snapshot");
        assert_eq!(p["transcriptExists"], false);
        assert_eq!(p["restorable"], false, "the phantom is flagged, not silent");
    }

    /// The liveness poll calls the heartbeat every 45 s and the history takes one
    /// every 5 min: the calls between must not look for every session's
    /// transcript on disk.
    #[test]
    fn a_heartbeat_that_is_not_due_reads_no_transcript() {
        #[derive(Debug, Default)]
        struct CountingProbe(std::sync::atomic::AtomicUsize);
        impl TranscriptProbe for CountingProbe {
            fn transcript_exists(&self, _: &str, _: Option<&str>) -> bool {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                true
            }
        }
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        store.record_open(rec("sess-1"));
        let history_path = dir.path().join("session-snapshots.jsonl");
        store.attach_snapshot_history(Arc::new(
            crate::session::snapshot_history::SnapshotHistory::open(&history_path).unwrap(),
        ));
        let probe = Arc::new(CountingProbe::default());
        store.attach_transcript_probe(probe.clone());
        let looked = || probe.0.load(std::sync::atomic::Ordering::SeqCst);
        let appended = || {
            std::fs::read_to_string(&history_path)
                .unwrap()
                .lines()
                .count()
        };

        store.snapshot_heartbeat();
        assert_eq!(
            (looked(), appended()),
            (1, 1),
            "nothing was ever appended: due"
        );
        store.snapshot_heartbeat();
        store.snapshot_heartbeat();
        assert_eq!((looked(), appended()), (1, 1), "not due for five minutes");
    }

    /// Phase 4 (session-snapshot history): layout-meaningful mutations
    /// append CHANGE snapshots to the attached history; liveness churn
    /// (`touch`, restore-pending markers) and `prune` do NOT — and pruning
    /// the registry never removes already-appended history lines (the
    /// history outlives the registry's retention).
    #[test]
    fn snapshot_history_captures_changes_but_not_liveness_churn_or_prune() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let history_path = dir.path().join("session-snapshots.jsonl");
        store.attach_snapshot_history(Arc::new(
            crate::session::snapshot_history::SnapshotHistory::open(&history_path).unwrap(),
        ));

        let lines = |path: &Path| -> Vec<serde_json::Value> {
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        };

        // Open → one change snapshot carrying the full recovery tuple.
        store.record_open(rec("sess-1"));
        let recs = lines(&history_path);
        assert_eq!(recs.len(), 1, "record_open appends a change snapshot");
        assert_eq!(recs[0]["reason"], "change");
        let s = &recs[0]["sessions"][0];
        assert_eq!(s["claudeSessionId"], "sess-1");
        assert_eq!(s["configDir"], "C:/cfg");
        assert_eq!(s["workingDir"], "C:/repo");
        assert_eq!(s["provider"], "claude");
        assert_eq!(s["pageId"], "default");
        assert_eq!(s["zoneIndex"], 2);
        assert_eq!(s["title"], "Claude 1");
        assert_eq!(s["state"], "open");

        // Liveness churn must stay silent: touch, restore-pending markers,
        // an identical re-record (boot re-assert), and a snapshot-gated
        // heartbeat right after a change.
        store.touch("sess-1");
        store.mark_restore_pending("sess-1", true);
        store.clear_restore_pending("sess-1");
        store.record_open(rec("sess-1"));
        store.snapshot_heartbeat();
        assert_eq!(
            recs.len(),
            lines(&history_path).len(),
            "churn appends nothing"
        );

        // Close → a change snapshot with the alive-state fields.
        store.record_close("sess-1", "poll-dead");
        let recs = lines(&history_path);
        assert_eq!(recs.len(), 2, "record_close appends a change snapshot");
        let s = &recs[1]["sessions"][0];
        assert_eq!(s["state"], "closed");
        assert_eq!(s["closeReason"], "poll-dead");

        // Prune destroys the registry row (far-future now) but the history
        // keeps every appended line: the audit outlives `prune`.
        store.prune(
            Utc::now().timestamp_millis() + CLOSED_RETENTION_MS + 1_000,
            &HashSet::new(),
        );
        assert!(store.get("sess-1").is_none(), "registry row pruned");
        assert_eq!(lines(&history_path).len(), 2, "history retained past prune");
    }

    #[test]
    fn touch_bumps_last_seen_only_when_present() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("sess-1"));
        let before = store.open_records()[0].last_seen_at;
        std::thread::sleep(std::time::Duration::from_millis(2));
        store.touch("sess-1");
        let after = store.open_records()[0].last_seen_at;
        assert!(after > before);
        // Touching an absent id is a no-op (no panic).
        store.touch("ghost");
    }

    #[test]
    fn prune_drops_old_closed_and_stale_open() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        store.record_open(rec("fresh-open"));
        store.record_open(rec("stale-open"));
        store.record_open(rec("recent-closed"));
        store.record_open(rec("old-closed"));
        store.record_close("recent-closed", "done");
        store.record_close("old-closed", "done");

        let now = Utc::now().timestamp_millis();

        // No public mutator can push `last_seen_at`/`closed_at` into the past,
        // so age `stale-open` and `old-closed` past their thresholds on disk
        // and let the reopen below load them.
        age_persisted_records(&store, &path, |m| {
            m.get_mut("stale-open").unwrap().last_seen_at = now - OPEN_STALE_MS - 1000;
            m.get_mut("old-closed").unwrap().closed_at = Some(now - CLOSED_RETENTION_MS - 1000);
        });

        // Reopen so the store loads the aged timestamps, then prune. No
        // terminal is live, so retention alone decides.
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.prune(now, &HashSet::new());

        let store = SessionLifecycleStore::open(&path).unwrap();
        let raw = std::fs::read(&path).unwrap();
        let m: HashMap<String, TerminalSessionRecord> = serde_json::from_slice(&raw).unwrap();
        assert!(m.contains_key("fresh-open"), "fresh open survives");
        assert!(m.contains_key("recent-closed"), "recent closed survives");
        assert!(!m.contains_key("stale-open"), "stale open pruned");
        assert!(!m.contains_key("old-closed"), "old closed pruned");
        // open_records reflects the pruned set.
        let open_ids: Vec<String> = store
            .open_records()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        assert_eq!(open_ids, vec!["fresh-open".to_string()]);
    }

    /// P4: prune retention vs terminal liveness. A closed row whose terminal
    /// is STILL LIVE survives the prune past `CLOSED_RETENTION_MS` (deleting
    /// it would make a recorded-then-closed terminal look never-recorded);
    /// the same-aged closed row whose terminal is gone is pruned. The
    /// open-stale (7d not-seen) path is gated identically.
    #[test]
    fn prune_keeps_rows_whose_terminal_is_still_live() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        let mut closed_live = rec("closed-live-term");
        closed_live.terminal_id = "term-live".to_string();
        let mut closed_live_older = rec("closed-live-term-older");
        closed_live_older.terminal_id = "term-live".to_string();
        let mut closed_gone = rec("closed-gone-term");
        closed_gone.terminal_id = "term-gone".to_string();
        let mut open_live = rec("open-live-term");
        open_live.terminal_id = "term-live".to_string();
        store.record_open(closed_live);
        store.record_open(closed_live_older);
        store.record_open(closed_gone);
        store.record_open(open_live);
        store.record_close("closed-live-term", "pty-exit");
        store.record_close("closed-live-term-older", "pty-exit");
        store.record_close("closed-gone-term", "pty-exit");

        let now = Utc::now().timestamp_millis();
        // Age both closed rows past retention and the open row past stale.
        age_persisted_records(&store, &path, |m| {
            m.get_mut("closed-live-term").unwrap().closed_at =
                Some(now - CLOSED_RETENTION_MS - 1_000);
            // An OLDER closed sibling under the same live terminal — only the
            // newest closed row per live terminal is retention-exempt.
            m.get_mut("closed-live-term-older").unwrap().closed_at =
                Some(now - CLOSED_RETENTION_MS - 2_000);
            m.get_mut("closed-gone-term").unwrap().closed_at =
                Some(now - CLOSED_RETENTION_MS - 1_000);
            m.get_mut("open-live-term").unwrap().last_seen_at = now - OPEN_STALE_MS - 1_000;
        });

        let store = SessionLifecycleStore::open(&path).unwrap();
        let live: HashSet<String> = ["term-live".to_string()].into_iter().collect();
        store.prune(now, &live);

        let m: HashMap<String, TerminalSessionRecord> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            m.contains_key("closed-live-term"),
            "newest closed row survives while its terminal lives"
        );
        assert!(
            !m.contains_key("closed-live-term-older"),
            "older closed sibling under the same live terminal ages out"
        );
        assert!(
            !m.contains_key("closed-gone-term"),
            "terminal gone → pruned after retention"
        );
        assert!(
            m.contains_key("open-live-term"),
            "stale-open row with a live terminal survives"
        );

        // Once the terminal is gone too, the same aged rows are pruned.
        store.prune(now, &HashSet::new());
        let m: HashMap<String, TerminalSessionRecord> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            !m.contains_key("closed-live-term"),
            "pruned once its terminal is gone"
        );
        assert!(!m.contains_key("open-live-term"));
    }

    #[test]
    fn corrupt_file_starts_empty() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::write(&path, b"{not valid json").unwrap();
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store.open_records().is_empty());
        // Still usable after recovery.
        store.record_open(rec("sess-1"));
        assert_eq!(store.open_records().len(), 1);
    }

    /// Item-1: one malformed record must NOT discard the whole store. A real
    /// boot loads a registry whose object shape is intact but one entry fails
    /// to deserialize (schema skew / partial corruption); the load must KEEP
    /// the valid rows and warn+drop only the bad one — the original
    /// whole-map deserialize wiped everything on the first bad value, silently
    /// losing every restorable on-screen session.
    #[test]
    fn malformed_record_drops_only_that_row_and_keeps_the_rest() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        // Two valid records + one malformed (wrong type for `zoneIndex`, which
        // is a required `i32`, so `from_value` rejects just this entry).
        let file = r#"{
            "good-1": {
                "claudeSessionId":"good-1","configDir":null,"workingDir":"C:/repo",
                "pageId":"default","zoneIndex":1,"title":"Good 1","terminalId":"term-1",
                "openedAt":100,"lastSeenAt":200,"state":"open","closedAt":null,"closeReason":null
            },
            "bad-1": {
                "claudeSessionId":"bad-1","configDir":null,"workingDir":"C:/repo",
                "pageId":"default","zoneIndex":"NOT-AN-INT","title":"Bad","terminalId":"term-bad",
                "openedAt":100,"lastSeenAt":200,"state":"open","closedAt":null,"closeReason":null
            },
            "good-2": {
                "claudeSessionId":"good-2","configDir":null,"workingDir":"C:/repo",
                "pageId":"default","zoneIndex":2,"title":"Good 2","terminalId":"term-2",
                "openedAt":300,"lastSeenAt":400,"state":"open","closedAt":null,"closeReason":null
            }
        }"#;
        std::fs::write(&path, file).unwrap();

        let store = SessionLifecycleStore::open(&path).unwrap();
        let mut ids: Vec<String> = store
            .open_records()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            vec!["good-1".to_string(), "good-2".to_string()],
            "the two valid rows must survive; only the malformed row is dropped"
        );

        // The dropped raw entry is preserved in a `.corrupt` side-car.
        let sidecar = path.with_extension("json.corrupt");
        assert!(
            sidecar.exists(),
            "a .corrupt side-car must capture the drop"
        );
        let side: HashMap<String, serde_json::Value> =
            serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        assert!(side.contains_key("bad-1"), "side-car holds the dropped row");
        assert!(!side.contains_key("good-1"), "side-car excludes good rows");

        // Store stays usable; a fresh write persists the kept-plus-new set.
        store.record_open(rec("new-1"));
        let store = SessionLifecycleStore::open(&path).unwrap();
        let mut ids2: Vec<String> = store
            .open_records()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        ids2.sort();
        assert_eq!(
            ids2,
            vec![
                "good-1".to_string(),
                "good-2".to_string(),
                "new-1".to_string()
            ],
        );
    }

    // --- classify() — every branch -----------------------------------------

    /// Every case below the marker predates the `confirmed` dimension and
    /// asserts the behaviour of a CONFIRMED record (a provider session really
    /// started). Pinning that one dimension here keeps those cases reading as
    /// the liveness matrix they are; the never-confirmed dimension is covered
    /// separately by `classify_never_confirmed_*`.
    fn classify_confirmed(
        live_is_alive: Option<bool>,
        claude_present: bool,
        consecutive_dead: u32,
        consecutive_no_match: u32,
        snapshot_ok: bool,
        restore_pending: bool,
    ) -> PollAction {
        classify(
            live_is_alive,
            claude_present,
            consecutive_dead,
            consecutive_no_match,
            snapshot_ok,
            restore_pending,
            true,
            // Terminal plane: this helper exists to exercise the PTY-bound
            // arms, which is every arm the worker plane bypasses.
            WorkerPlane::NotWorker,
        )
    }

    #[test]
    fn classify_skip_on_snapshot_failure() {
        // snapshot_ok=false dominates every other input.
        assert_eq!(
            classify_confirmed(Some(false), false, 5, 0, false, false),
            PollAction::Skip
        );
        assert_eq!(
            classify_confirmed(Some(true), true, 0, 0, false, false),
            PollAction::Skip
        );
        assert_eq!(
            classify_confirmed(None, false, 0, 0, false, false),
            PollAction::Skip
        );
        // Even a no-match streak past the orphan threshold must Skip (not
        // CloseNoTerminal) when the snapshot failed.
        assert_eq!(
            classify_confirmed(None, false, 0, NO_TERMINAL_ORPHAN_TICKS + 5, false, false),
            PollAction::Skip
        );
    }

    #[test]
    fn classify_no_match_waits_below_orphan_ticks() {
        // A record matching no live terminal accumulates NoMatchWait ticks
        // for every tick strictly below NO_TERMINAL_ORPHAN_TICKS — it must
        // NOT close on a brief registration race.
        for prior in 0..NO_TERMINAL_ORPHAN_TICKS {
            assert_eq!(
                classify_confirmed(None, false, 0, prior, true, false),
                PollAction::NoMatchWait,
                "no match, {prior} prior no-match ticks must NoMatchWait"
            );
        }
        // claude_present/dead-tick inputs are irrelevant to the no-match arm.
        assert_eq!(
            classify_confirmed(None, true, 9, 0, true, false),
            PollAction::NoMatchWait
        );
    }

    #[test]
    fn classify_no_match_closes_no_terminal_after_orphan_ticks() {
        // Once the no-match streak reaches the threshold the record is an
        // orphan — close it with the (non-restorable) "no-terminal" reason.
        // With a 45s poll the close lands on the 4th consecutive tick ≈ 3min.
        assert_eq!(
            classify_confirmed(None, false, 0, NO_TERMINAL_ORPHAN_TICKS, true, false),
            PollAction::CloseNoTerminal
        );
        assert_eq!(
            classify_confirmed(None, false, 0, NO_TERMINAL_ORPHAN_TICKS + 5, true, false),
            PollAction::CloseNoTerminal
        );
    }

    #[test]
    fn classify_close_on_dead_shell() {
        // A dead pty closes regardless of claude_present — the unambiguous
        // confident-dead signal.
        assert_eq!(
            classify_confirmed(Some(false), false, 0, 0, true, false),
            PollAction::Close
        );
        assert_eq!(
            classify_confirmed(Some(false), true, 0, 0, true, false),
            PollAction::Close
        );
    }

    #[test]
    fn classify_keepalive_when_claude_present() {
        // Claude present in the inclusive subtree ⇒ KeepAlive immediately —
        // even with zero prior dead ticks (the idle-agent bug) and even after
        // a long prior claude-absent streak (claude came back).
        assert_eq!(
            classify_confirmed(Some(true), true, 0, 0, true, false),
            PollAction::KeepAlive
        );
        assert_eq!(
            classify_confirmed(Some(true), true, 9, 0, true, false),
            PollAction::KeepAlive
        );
    }

    #[test]
    fn classify_idle_agent_session_is_kept_alive() {
        // Regression for the live incident (2026-06-19): an idle agent /
        // gate-continuation session whose tracked PID *is* claude spawns zero
        // children while parked on a gate. Under the old `descendant_count > 0`
        // heuristic this read as dead and was closed `poll-dead` in ~135s while
        // perfectly alive. With `claude_present` the answer is KeepAlive on the
        // very first tick, forever, no matter how long it idles.
        assert_eq!(
            classify_confirmed(Some(true), true, 0, 0, true, false),
            PollAction::KeepAlive
        );
        assert_eq!(
            classify_confirmed(
                Some(true),
                true,
                LIVE_SHELL_DEAD_TICKS + 100,
                0,
                true,
                false
            ),
            PollAction::KeepAlive
        );
    }

    #[test]
    fn classify_operator_quit_claude_closes_after_debounce() {
        // The preserved bare-shell cleanup: operator quits claude, the shell
        // PID stays alive but no claude remains in its subtree → NeedsConfirm
        // through the debounce, then Close. (prior < LIVE_SHELL_DEAD_TICKS is
        // NeedsConfirm, NOT Close — the plan's test-plan "prior=2 ⇒ Close" bullet
        // predated keeping the 3-tick debounce; Change #2 keeps it, so Close
        // requires the full streak.)
        assert_eq!(
            classify_confirmed(Some(true), false, LIVE_SHELL_DEAD_TICKS - 1, 0, true, false),
            PollAction::NeedsConfirm
        );
        assert_eq!(
            classify_confirmed(Some(true), false, LIVE_SHELL_DEAD_TICKS, 0, true, false),
            PollAction::Close
        );
    }

    #[test]
    fn classify_needs_confirm_while_below_live_shell_dead_ticks() {
        // A live shell with NO claude present stays in NeedsConfirm for every
        // tick strictly below LIVE_SHELL_DEAD_TICKS — it must NOT close on a
        // brief blip (a transient snapshot miss / in-flight relaunch).
        for prior in 0..LIVE_SHELL_DEAD_TICKS {
            assert_eq!(
                classify_confirmed(Some(true), false, prior, 0, true, false),
                PollAction::NeedsConfirm,
                "live shell, claude absent, {prior} prior ticks must NeedsConfirm"
            );
        }
        // Specifically: the second tick (prior == 1) no longer closes.
        assert_eq!(
            classify_confirmed(Some(true), false, 1, 0, true, false),
            PollAction::NeedsConfirm
        );
    }

    #[test]
    fn classify_close_only_after_live_shell_dead_ticks_reached() {
        // Only once we've accumulated LIVE_SHELL_DEAD_TICKS consecutive
        // claude-absent ticks does a live shell finally close (operator quit
        // claude; the bare shell PID lingers).
        assert_eq!(
            classify_confirmed(Some(true), false, LIVE_SHELL_DEAD_TICKS, 0, true, false),
            PollAction::Close
        );
        assert_eq!(
            classify_confirmed(Some(true), false, LIVE_SHELL_DEAD_TICKS + 5, 0, true, false),
            PollAction::Close
        );
    }

    #[test]
    fn classify_restore_pending_never_closes() {
        // The incident shape: a restored pane whose resume silently failed.
        // Dead pty (the restore shell died / was never matched) → Skip, NOT
        // Close — the durable `open` record must survive for the next attempt.
        assert_eq!(
            classify_confirmed(Some(false), false, 0, 0, true, true),
            PollAction::Skip
        );
        // Plain shell with no claude present, even past the debounce ticks
        // (the exact poll-dead flip the incident hit) → Skip.
        assert_eq!(
            classify_confirmed(Some(true), false, LIVE_SHELL_DEAD_TICKS, 0, true, true),
            PollAction::Skip
        );
        assert_eq!(
            classify_confirmed(Some(true), false, LIVE_SHELL_DEAD_TICKS + 5, 0, true, true),
            PollAction::Skip
        );
        // Below the debounce it must not even accumulate NeedsConfirm ticks.
        assert_eq!(
            classify_confirmed(Some(true), false, 0, 0, true, true),
            PollAction::Skip
        );
        // No matching pty → Skip, NOT NoMatchWait: a mid-restore row keeps
        // its OLD terminal_id until the re-assert and must never accumulate
        // no-match ticks toward an orphan close.
        assert_eq!(
            classify_confirmed(None, false, 0, 0, true, true),
            PollAction::Skip
        );
        // Even a streak past the orphan threshold must not close while the
        // restore-pending marker is set.
        assert_eq!(
            classify_confirmed(None, false, 0, NO_TERMINAL_ORPHAN_TICKS + 1, true, true),
            PollAction::Skip
        );
    }

    #[test]
    fn classify_restore_pending_passes_through_confident_alive() {
        // A confidently-alive session (claude present) classifies KeepAlive
        // even while restore-pending — the caller uses this to self-heal a
        // stale marker.
        assert_eq!(
            classify_confirmed(Some(true), true, 0, 0, true, true),
            PollAction::KeepAlive
        );
    }

    /// Item 3 regression: 39 of 42 records on the primary read
    /// `closed/"poll-dead"` while their PTY was demonstrably alive. Every PTY
    /// gets a provisional record at spawn; a bare PowerShell pane never runs a
    /// provider, so `claude_present` is false forever and the debounce
    /// inevitably expires. Such a record must never be called `poll-dead`.
    #[test]
    fn classify_never_confirmed_bare_shell_is_never_poll_dead() {
        // The exact observed shape: live shell, no claude, debounce expired.
        assert_eq!(
            classify(
                Some(true),
                false,
                LIVE_SHELL_DEAD_TICKS,
                0,
                true,
                false,
                false,
                WorkerPlane::NotWorker,
            ),
            PollAction::CloseNeverStarted,
        );
        assert_eq!(
            classify(
                Some(true),
                false,
                LIVE_SHELL_DEAD_TICKS + 5,
                0,
                true,
                false,
                false,
                WorkerPlane::NotWorker,
            ),
            PollAction::CloseNeverStarted,
        );
        // A dead pty for a never-started record is likewise nothing dying.
        assert_eq!(
            classify(
                Some(false),
                false,
                0,
                0,
                true,
                false,
                false,
                WorkerPlane::NotWorker
            ),
            PollAction::CloseNeverStarted,
        );
        // The verification case: a bare terminal after two poll cycles has not
        // reached the debounce, so it is still merely NeedsConfirm — and under
        // no input does it produce Close.
        for prior in 0..=(LIVE_SHELL_DEAD_TICKS + 5) {
            assert_ne!(
                classify(
                    Some(true),
                    false,
                    prior,
                    0,
                    true,
                    false,
                    false,
                    WorkerPlane::NotWorker
                ),
                PollAction::Close,
                "a never-confirmed record must never classify poll-dead ({prior} ticks)"
            );
        }
    }

    /// The guard must be narrow: it only rewrites the `poll-dead` close. A
    /// CONFIRMED record keeps closing `poll-dead` (the operator-quit-claude
    /// cleanup), and the never-confirmed guard never resurrects a record or
    /// suppresses the orphan / keep-alive arms.
    #[test]
    fn classify_never_confirmed_leaves_other_arms_intact() {
        // Confirmed + same inputs ⇒ still the real poll-dead close.
        assert_eq!(
            classify(
                Some(true),
                false,
                LIVE_SHELL_DEAD_TICKS,
                0,
                true,
                false,
                true,
                WorkerPlane::NotWorker,
            ),
            PollAction::Close,
        );
        // An unconfirmed record with a live claude is a real session mid-bind
        // (the hook lands within seconds) — KeepAlive, not a close.
        assert_eq!(
            classify(
                Some(true),
                true,
                0,
                0,
                true,
                false,
                false,
                WorkerPlane::NotWorker
            ),
            PollAction::KeepAlive,
        );
        // Orphan close keeps its own already-non-restorable reason.
        assert_eq!(
            classify(
                None,
                false,
                0,
                NO_TERMINAL_ORPHAN_TICKS,
                true,
                false,
                false,
                WorkerPlane::NotWorker
            ),
            PollAction::CloseNoTerminal,
        );
        // Uncertainty still dominates: snapshot failure and restore-pending.
        assert_eq!(
            classify(
                Some(false),
                false,
                0,
                0,
                false,
                false,
                false,
                WorkerPlane::NotWorker
            ),
            PollAction::Skip,
        );
        assert_eq!(
            classify(
                Some(false),
                false,
                0,
                0,
                true,
                true,
                false,
                WorkerPlane::NotWorker
            ),
            PollAction::Skip,
        );
    }

    /// The exact observed shape: a page whose restore already landed several
    /// records `terminal-only` (confirmed, no transcript) recreates a blank
    /// terminal for each on every first activation; each one idles out and
    /// re-classifies `Close`. Before this fix that closed `"poll-dead"`
    /// (restorable), handing the next restore pass the identical unresumable
    /// record and recreating the identical blank terminal — an unbounded
    /// "many panes, no sessions" accumulation, and (on a machine near the
    /// thread ceiling) a burst of resource-guard refusals from one tab click,
    /// one per phantom pane.
    #[test]
    fn close_reason_for_dead_shell_retires_terminal_only_tiles_non_restorably() {
        assert_eq!(
            close_reason_for_dead_shell(Some(RESTORE_TIER_TERMINAL_ONLY)),
            "terminal-only-idle",
        );
        // `restorable_records` only grants grace to "poll-dead" / "pty-exit" —
        // pin that this reason is neither, so the fix does not also require
        // touching that allowlist.
        assert_ne!(
            close_reason_for_dead_shell(Some(RESTORE_TIER_TERMINAL_ONLY)),
            "poll-dead"
        );
        assert_ne!(
            close_reason_for_dead_shell(Some(RESTORE_TIER_TERMINAL_ONLY)),
            "pty-exit"
        );
    }

    /// The guard stays narrow: every OTHER restore tier (a landed resume, a
    /// still-in-flight/failed restore, or no restore ever recorded) is a
    /// record that might genuinely still be alive right now — those must keep
    /// closing `"poll-dead"` so a real dead session stays restorable.
    #[test]
    fn close_reason_for_dead_shell_leaves_other_tiers_as_poll_dead() {
        assert_eq!(
            close_reason_for_dead_shell(Some(RESTORE_TIER_RESUMED)),
            "poll-dead"
        );
        assert_eq!(
            close_reason_for_dead_shell(Some(RESTORE_TIER_FAILED)),
            "poll-dead"
        );
        assert_eq!(close_reason_for_dead_shell(None), "poll-dead");
    }

    /// The regression that would have failed on runner#871.
    ///
    /// A Phase-2 orchestration worker's lifecycle record carries
    /// `terminal_id == task_run_id`, which matches nothing in the live-terminal
    /// index — so the poll sees `live_is_alive: None` on EVERY tick and the
    /// orphan debounce closed its coord session row after
    /// `NO_TERMINAL_ORPHAN_TICKS`, while the worker was still running. A
    /// registered worker must survive an unbounded no-match streak.
    #[test]
    fn classify_registered_worker_never_orphan_closes() {
        for streak in [
            0,
            NO_TERMINAL_ORPHAN_TICKS,
            NO_TERMINAL_ORPHAN_TICKS + 1,
            NO_TERMINAL_ORPHAN_TICKS + 5,
            NO_TERMINAL_ORPHAN_TICKS + 100,
        ] {
            assert_eq!(
                classify(
                    None,
                    false,
                    0,
                    streak,
                    true,
                    false,
                    false,
                    WorkerPlane::Registered
                ),
                PollAction::KeepAlive,
                "a registered worker must never orphan-close ({streak} no-match ticks)"
            );
        }
        // Confirmed or not, restore-pending or not, snapshot ok or not: the
        // terminal plane's evidence is meaningless for a record with no PTY.
        for confirmed in [true, false] {
            for restore_pending in [true, false] {
                for snapshot_ok in [true, false] {
                    assert_eq!(
                        classify(
                            None,
                            false,
                            0,
                            NO_TERMINAL_ORPHAN_TICKS + 1,
                            snapshot_ok,
                            restore_pending,
                            confirmed,
                            WorkerPlane::Registered
                        ),
                        PollAction::KeepAlive,
                    );
                }
            }
        }
    }

    /// The other half of the fix: suppressing the close outright would LEAK.
    /// Nothing in `orchestration_loop` ever closes a worker's lifecycle row —
    /// this is the only path that retires one — so a worker that has left the
    /// `SessionManager` must still be closed, non-restorably.
    #[test]
    fn classify_gone_worker_is_still_orphan_closed() {
        assert_eq!(
            classify(None, false, 0, 0, true, false, false, WorkerPlane::Gone),
            PollAction::CloseNoTerminal,
        );
        assert_eq!(
            classify(
                None,
                false,
                0,
                NO_TERMINAL_ORPHAN_TICKS + 5,
                true,
                false,
                true,
                WorkerPlane::Gone
            ),
            PollAction::CloseNoTerminal,
        );
    }

    /// Uncertainty never closes: a worker record whose plane could not be
    /// consulted (no `SessionManager` in app state) is skipped, not retired —
    /// the same posture as a failed process snapshot.
    #[test]
    fn classify_worker_plane_unknown_is_skip() {
        for snapshot_ok in [true, false] {
            assert_eq!(
                classify(
                    None,
                    false,
                    0,
                    NO_TERMINAL_ORPHAN_TICKS + 5,
                    snapshot_ok,
                    false,
                    false,
                    WorkerPlane::Unknown
                ),
                PollAction::Skip,
            );
        }
    }

    /// `NotWorker` must leave the terminal plane byte-identical. Every arm of
    /// the pre-existing decision core, re-asserted through the new parameter.
    #[test]
    fn classify_not_worker_preserves_every_terminal_plane_arm() {
        // Orphan debounce, then the orphan close.
        for prior in 0..NO_TERMINAL_ORPHAN_TICKS {
            assert_eq!(
                classify(
                    None,
                    false,
                    0,
                    prior,
                    true,
                    false,
                    true,
                    WorkerPlane::NotWorker
                ),
                PollAction::NoMatchWait,
            );
        }
        assert_eq!(
            classify(
                None,
                false,
                0,
                NO_TERMINAL_ORPHAN_TICKS,
                true,
                false,
                true,
                WorkerPlane::NotWorker
            ),
            PollAction::CloseNoTerminal,
        );
        // Live claude in the subtree — KeepAlive unconditionally.
        assert_eq!(
            classify(
                Some(true),
                true,
                0,
                0,
                true,
                false,
                true,
                WorkerPlane::NotWorker
            ),
            PollAction::KeepAlive,
        );
        // No claude: debounce, then the real poll-dead close.
        assert_eq!(
            classify(
                Some(true),
                false,
                0,
                0,
                true,
                false,
                true,
                WorkerPlane::NotWorker
            ),
            PollAction::NeedsConfirm,
        );
        assert_eq!(
            classify(
                Some(true),
                false,
                LIVE_SHELL_DEAD_TICKS,
                0,
                true,
                false,
                true,
                WorkerPlane::NotWorker
            ),
            PollAction::Close,
        );
        // Dead pty.
        assert_eq!(
            classify(
                Some(false),
                false,
                0,
                0,
                true,
                false,
                true,
                WorkerPlane::NotWorker
            ),
            PollAction::Close,
        );
        // Never-confirmed guard still rewrites ONLY the poll-dead close...
        assert_eq!(
            classify(
                Some(false),
                false,
                0,
                0,
                true,
                false,
                false,
                WorkerPlane::NotWorker
            ),
            PollAction::CloseNeverStarted,
        );
        // ...and still leaves the orphan close alone. Widening it here was the
        // 2026-07-26 plan's proposed fix; the vet refuted it, because
        // `CloseNeverStarted` is a close too and closes the coord row all the same.
        assert_eq!(
            classify(
                None,
                false,
                0,
                NO_TERMINAL_ORPHAN_TICKS,
                true,
                false,
                false,
                WorkerPlane::NotWorker
            ),
            PollAction::CloseNoTerminal,
        );
        // Uncertainty still dominates.
        assert_eq!(
            classify(
                Some(false),
                false,
                0,
                0,
                false,
                false,
                true,
                WorkerPlane::NotWorker
            ),
            PollAction::Skip,
        );
        assert_eq!(
            classify(
                Some(false),
                false,
                0,
                0,
                true,
                true,
                true,
                WorkerPlane::NotWorker
            ),
            PollAction::Skip,
        );
    }

    /// `never-started` must be non-restorable — the whole point of not calling
    /// it `poll-dead`, which buys a [`RESTORABLE_POLL_DEAD_MS`] restore grace.
    #[test]
    fn never_started_close_is_not_restorable() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("bare-shell"));
        store.record_close("bare-shell", "never-started");

        assert!(
            store.restorable_records(None, true).is_empty(),
            "a never-started (bare shell) record must never be a restore candidate"
        );
    }

    #[test]
    fn no_terminal_close_is_not_restorable() {
        let _amb = crate::test_env::isolated_ambient();
        // The poll's orphan close ("no-terminal") must NOT re-qualify for
        // restore — only "pty-exit"/"poll-dead" closes get a grace window.
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("orphan-sess"));
        store.record_close("orphan-sess", "no-terminal");

        assert!(
            store.restorable_records(None, true).is_empty(),
            "a no-terminal close (even seconds old) must not be restorable"
        );
    }

    #[test]
    fn mark_and_clear_restore_pending_round_trip_and_persist() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("sess-1"));
        assert!(store.open_records()[0].restore_pending_at.is_none());

        store.mark_restore_pending("sess-1", true);
        assert!(store.open_records()[0].restore_pending_at.is_some());

        // Durable across a "restart" — the marker must survive a frontend /
        // process crash mid-restore.
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store.open_records()[0].restore_pending_at.is_some());

        store.clear_restore_pending("sess-1");
        assert!(store.open_records()[0].restore_pending_at.is_none());
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store.open_records()[0].restore_pending_at.is_none());

        // Absent ids are no-ops (no panic).
        store.mark_restore_pending("ghost", true);
        store.clear_restore_pending("ghost");
        // Double-clear is a no-op.
        store.clear_restore_pending("sess-1");
    }

    /// Plan item 9(b): the rendered verdict must AGE OUT. A marker whose
    /// resume verification silently died used to report "pending" forever,
    /// which is a worse lie than the pessimistic `failed` the pending
    /// rendering exists to soften.
    #[test]
    fn describe_restore_status_ages_a_stale_pending_marker_out() {
        let now = 1_700_000_000_000i64;

        // --- `failed` tier (the mark_restore_pending stamp) ---
        assert_eq!(
            describe_restore_status(Some(RESTORE_TIER_FAILED), Some(now - 1_000), now),
            "pending (not yet confirmed)",
            "a second-old marker is a restore in flight"
        );
        assert_eq!(
            describe_restore_status(
                Some(RESTORE_TIER_FAILED),
                Some(now - RESTORE_PENDING_TTL_MS),
                now
            ),
            "pending (not yet confirmed)",
            "exactly AT the TTL is still in flight — the boundary is exclusive"
        );
        assert_eq!(
            describe_restore_status(
                Some(RESTORE_TIER_FAILED),
                Some(now - RESTORE_PENDING_TTL_MS - 1),
                now
            ),
            "failed (verification timed out)",
            "one ms past the TTL and the verification is not coming back"
        );

        // --- no tier at all: an ancient marker is just as stale ---
        assert_eq!(
            describe_restore_status(None, Some(now - 1_000), now),
            "pending (not yet confirmed)"
        );
        assert_eq!(
            describe_restore_status(None, Some(now - RESTORE_PENDING_TTL_MS - 1), now),
            "failed (verification timed out)"
        );

        // --- the arms the TTL must NOT touch ---
        assert_eq!(
            describe_restore_status(Some(RESTORE_TIER_FAILED), None, now),
            "failed",
            "marker already cleared without an upgrade — a real failure verdict"
        );
        assert_eq!(
            describe_restore_status(
                Some(RESTORE_TIER_RESUMED),
                Some(now - RESTORE_PENDING_TTL_MS - 1),
                now
            ),
            "resumed",
            "a landed restore is not re-litigated by an old marker"
        );
        assert_eq!(
            describe_restore_status(None, None, now),
            "not-restored",
            "never restored is not a failed restore"
        );

        // Clock skew: a marker stamped in the FUTURE must read as in flight,
        // not wrap into a huge age and report a timeout that never happened.
        assert_eq!(
            describe_restore_status(Some(RESTORE_TIER_FAILED), Some(now + 60_000), now),
            "pending (not yet confirmed)"
        );
    }

    /// Plan item 9(a): a close is the end of the road for a restore, so the
    /// pending marker must be reaped there. Driven through the PUBLIC closer,
    /// not by poking fields.
    #[test]
    fn record_close_reaps_the_restore_pending_marker_and_demotes_failed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("sess-1"));
        store.mark_restore_pending("sess-1", true);
        assert_eq!(
            store.get("sess-1").unwrap().restore_tier.as_deref(),
            Some(RESTORE_TIER_FAILED),
            "precondition: the pessimistic stamp is in place"
        );

        store.record_close("sess-1", "pty-exit");

        let closed = store.get("sess-1").unwrap();
        assert_eq!(closed.state, "closed");
        assert!(
            closed.restore_pending_at.is_none(),
            "a closed record's restore can never be retried — the marker must go"
        );
        assert_eq!(
            closed.restore_tier.as_deref(),
            Some(RESTORE_TIER_TERMINAL_ONLY),
            "the tier must move too: ?include=failed selects on the TIER, so a \
             closed row keeping `failed` is still reported as a broken restore"
        );
        assert_eq!(
            describe_restore_status(
                closed.restore_tier.as_deref(),
                closed.restore_pending_at,
                Utc::now().timestamp_millis()
            ),
            "terminal-only",
            "and the rendered verdict stops claiming a restore is in flight"
        );

        // Durable across a reload — the reap is a real write, not a read-time
        // projection.
        let store = SessionLifecycleStore::open(&path).unwrap();
        let reloaded = store.get("sess-1").unwrap();
        assert!(reloaded.restore_pending_at.is_none());
        assert_eq!(
            reloaded.restore_tier.as_deref(),
            Some(RESTORE_TIER_TERMINAL_ONLY)
        );
    }

    /// The reap clears the MARKER on every close, but demotes only the
    /// pessimistic `failed` tier: a landed restore keeps its verdict, and a
    /// record that was never restored must not acquire one.
    #[test]
    fn record_close_does_not_demote_a_resumed_or_absent_tier() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        // A landed restore: mark → clear promotes `failed` → `resumed`.
        store.record_open(rec("landed"));
        store.mark_restore_pending("landed", true);
        store.clear_restore_pending("landed");
        assert_eq!(
            store.get("landed").unwrap().restore_tier.as_deref(),
            Some(RESTORE_TIER_RESUMED),
            "precondition: the promotion landed"
        );
        store.record_close("landed", "explicit");
        assert_eq!(
            store.get("landed").unwrap().restore_tier.as_deref(),
            Some(RESTORE_TIER_RESUMED),
            "a close must not rewrite the verdict of a restore that DID land"
        );

        // A terminal-only restore is already the demotion target — untouched.
        let mut ghost = rec("ghost");
        ghost.terminal_id = "term-ghost".to_string();
        store.record_open(ghost);
        store.mark_restored_from_boot("ghost", RESTORE_TIER_TERMINAL_ONLY);
        store.record_close("ghost", "pty-exit");
        assert_eq!(
            store.get("ghost").unwrap().restore_tier.as_deref(),
            Some(RESTORE_TIER_TERMINAL_ONLY)
        );

        // Never restored: the close must not invent a tier.
        let mut plain = rec("plain");
        plain.terminal_id = "term-plain".to_string();
        store.record_open(plain);
        store.record_close("plain", "explicit");
        let closed = store.get("plain").unwrap();
        assert_eq!(closed.restore_tier, None, "no restore was ever recorded");
        assert!(closed.restore_pending_at.is_none());
    }

    /// `record_open`'s phantom-sibling eviction is a close writer too — it
    /// stamps `state = "closed"` on a row it never routes through
    /// `record_close`, so it owes the same reap.
    #[test]
    fn record_open_eviction_of_an_unconfirmed_sibling_reaps_the_marker() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        // An UNCONFIRMED phantom holding a restore-pending marker…
        store.record_open(rec("phantom"));
        store.mark_restore_pending("phantom", true);

        // …evicted when a new AUTHORITATIVE session binds the same terminal.
        let mut incoming = rec("real");
        incoming.origin = Some(ORIGIN_AUTHORITATIVE.to_string());
        store.record_open(incoming);

        let evicted = store.get("phantom").unwrap();
        assert_eq!(evicted.state, "closed");
        assert_eq!(evicted.close_reason.as_deref(), Some("superseded"));
        assert!(
            evicted.restore_pending_at.is_none(),
            "the evicted phantom's restore can never be retried"
        );
        assert_eq!(
            evicted.restore_tier.as_deref(),
            Some(RESTORE_TIER_TERMINAL_ONLY),
            "and it must not linger in the ?include=failed bucket"
        );
    }

    /// The second `record_open` close writer: a prior CONFIRMED session retired
    /// when a new confirmed one reuses its terminal.
    #[test]
    fn record_open_terminal_reuse_supersede_reaps_the_marker() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        let mut prior = rec("prior");
        prior.confirmed_at = Some(1_000);
        store.record_open(prior);
        store.mark_restore_pending("prior", true);

        let mut next = rec("next");
        next.confirmed_at = Some(2_000);
        store.record_open(next);

        let retired = store.get("prior").unwrap();
        assert_eq!(retired.state, "closed");
        assert_eq!(
            retired.close_reason.as_deref(),
            Some("superseded-terminal-reuse")
        );
        assert!(retired.restore_pending_at.is_none());
        assert_eq!(
            retired.restore_tier.as_deref(),
            Some(RESTORE_TIER_TERMINAL_ONLY)
        );
    }

    /// The fourth close writer: the boot-time collision repair. It closes the
    /// losing rows in bulk and compacts, so the reap has to survive a reload.
    #[test]
    fn repair_terminal_id_collisions_reaps_the_restore_pending_marker() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");

        let mut keeper = fixture_rec("keeper", "open", 3_000, None, None);
        keeper.terminal_id = "shared".to_string();
        keeper.confirmed_at = Some(3_000);
        let mut loser = fixture_rec("loser", "open", 1_000, None, None);
        loser.terminal_id = "shared".to_string();
        loser.restore_pending_at = Some(1_000);
        loser.restored_from_boot_at = Some(1_000);
        loser.restore_tier = Some(RESTORE_TIER_FAILED.to_string());
        write_fixture(&path, vec![keeper, loser]);

        let store = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(store.repair_terminal_id_collisions(), 1);

        let collapsed = store.get("loser").unwrap();
        assert_eq!(collapsed.state, "closed");
        assert!(
            collapsed.restore_pending_at.is_none(),
            "a collapsed row is closed — its restore can never be retried"
        );
        assert_eq!(
            collapsed.restore_tier.as_deref(),
            Some(RESTORE_TIER_TERMINAL_ONLY)
        );

        // The repair compacts rather than appending deltas — prove the reap is
        // in the compacted snapshot.
        let store = SessionLifecycleStore::open(&path).unwrap();
        let reloaded = store.get("loser").unwrap();
        assert!(reloaded.restore_pending_at.is_none());
        assert_eq!(
            reloaded.restore_tier.as_deref(),
            Some(RESTORE_TIER_TERMINAL_ONLY)
        );
    }

    #[test]
    fn record_open_preserves_restore_pending_marker() {
        // The restore path re-asserts the open record under the fresh terminal
        // id AFTER marking restore-pending — the re-assert must not wipe the
        // marker (only a verified handshake / confident-alive poll clears it).
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("sess-1"));
        store.mark_restore_pending("sess-1", true);

        let mut r2 = rec("sess-1");
        r2.terminal_id = "term-new".to_string();
        store.record_open(r2);

        let open = store.open_records();
        assert_eq!(open[0].terminal_id, "term-new", "re-assert refreshed");
        assert!(
            open[0].restore_pending_at.is_some(),
            "record_open must preserve the restore-pending marker"
        );
    }

    /// Build a fully-specified fixture record (explicit timestamps, unlike
    /// `rec` whose timestamps `record_open` overwrites).
    fn fixture_rec(
        id: &str,
        state: &str,
        last_seen_at: i64,
        closed_at: Option<i64>,
        close_reason: Option<&str>,
    ) -> TerminalSessionRecord {
        TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: id.to_string(),
            config_dir: None,
            working_dir: Some("C:/repo".to_string()),
            page_id: "default".to_string(),
            zone_index: 0,
            title: Some(id.to_string()),
            terminal_id: format!("term-{id}"),
            opened_at: last_seen_at - 1_000,
            last_seen_at,
            state: state.to_string(),
            closed_at,
            close_reason: close_reason.map(str::to_string),
            provider: DEFAULT_PROVIDER.to_string(),
            lane: SessionLane::Pty,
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

    /// Write a registry fixture file directly (bypassing `record_open`'s
    /// now-stamping) so tests control every timestamp.
    fn write_fixture(path: &Path, recs: Vec<TerminalSessionRecord>) {
        let m: HashMap<String, TerminalSessionRecord> = recs
            .into_iter()
            .map(|r| (r.claude_session_id.clone(), r))
            .collect();
        std::fs::write(path, serde_json::to_vec_pretty(&m).unwrap()).unwrap();
    }

    fn restorable_ids(
        store: &SessionLifecycleStore,
        prior_marker_at: Option<i64>,
        boot_was_clean: bool,
    ) -> Vec<String> {
        let mut ids: Vec<String> = store
            .restorable_records(prior_marker_at, boot_was_clean)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        ids.sort();
        ids
    }

    /// Item-1 verification fixture (the on-page repro): two in-grace
    /// pty-exit rows (exactly what a graceful shutdown writes for on-screen
    /// panes), one explicit close, and one stale `open` ghost whose terminal
    /// died 72h before shutdown. After a clean restart only the two pty-exit
    /// rows may restore — the ghost spawns no pane.
    #[test]
    fn restorable_records_exclude_stale_open_ghost_after_clean_restart() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let shutdown = 1_700_000_000_000_i64; // registry's last moment of life
                                              // restart one minute later — irrelevant: admission is anchor-relative.
        write_fixture(
            &path,
            vec![
                fixture_rec(
                    "fixture-onscreen-0001",
                    "closed",
                    shutdown,
                    Some(shutdown),
                    Some("pty-exit"),
                ),
                fixture_rec(
                    "fixture-onscreen-0002",
                    "closed",
                    shutdown,
                    Some(shutdown),
                    Some("pty-exit"),
                ),
                fixture_rec(
                    "fixture-explicit-0003",
                    "closed",
                    shutdown,
                    Some(shutdown),
                    Some("explicit"),
                ),
                fixture_rec(
                    "fixture-ghost-0004",
                    "open",
                    shutdown - 72 * 3_600_000,
                    None,
                    None,
                ),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        let expected = vec![
            "fixture-onscreen-0001".to_string(),
            "fixture-onscreen-0002".to_string(),
        ];
        // With the clean-shutdown marker anchoring the registry…
        assert_eq!(restorable_ids(&store, Some(shutdown), true), expected);
        // …and even without it: the pty-exit closes already anchor the
        // registry at the shutdown instant, so the 72h ghost stays out.
        assert_eq!(restorable_ids(&store, None, true), expected);
    }

    /// Anchored recency is downtime-proof: open rows fresh AT THE CRASH
    /// restore even when the next boot happens hours later (a wall-clock
    /// `now - last_seen <= grace` rule would restore nothing), while the
    /// stale ghost stays excluded.
    #[test]
    fn restorable_records_open_rows_survive_long_downtime_anchor_relative() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let crash = 1_700_000_000_000_i64;
        // booted 6 hours later — irrelevant: admission is anchor-relative.
        write_fixture(
            &path,
            vec![
                fixture_rec("fresh-a", "open", crash, None, None),
                fixture_rec("fresh-b", "open", crash - 30_000, None, None),
                fixture_rec("ghost", "open", crash - 72 * 3_600_000, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        // The crashed process's marker (`clean:false`, stamped at ITS boot,
        // a day earlier) must not shrink the anchor below the fresh rows.
        let prior_marker_at = Some(crash - 86_400_000);
        // Unclean boot: the crashed process's own marker is excluded from the
        // anchor; the dense crash cohort supplies it.
        assert_eq!(
            restorable_ids(&store, prior_marker_at, false),
            vec!["fresh-a".to_string(), "fresh-b".to_string()],
            "fresh-at-crash open rows restore after multi-hour downtime; ghost excluded"
        );
    }

    /// Plan `2026-10-04-runner-session-roster-restore-picker`, Phase 1: the
    /// CLOSED arms are anchor-relative too. A graceful stop stamps every PTY
    /// `pty-exit` at the shutdown instant; a rebuild that boots 3 h later must
    /// still restore all of them (a wall-clock `now - closed_at` rule restored
    /// NOTHING past 10 minutes), while
    /// (b) a `pty-exit` close 30 min BEFORE shutdown stays stale,
    /// (c) a `user-close` / `no-terminal` close is still never restored, and
    /// (d) a finished row is still excluded — on BOTH boot kinds.
    #[test]
    fn restorable_records_closed_rows_are_anchor_relative_across_long_rebuild() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let shutdown = 1_700_000_000_000_i64;
        // (The boot happens 3 h after `shutdown`; nothing below reads a clock.)
        let mut finished = fixture_rec(
            "finished-at-shutdown",
            "closed",
            shutdown,
            Some(shutdown),
            Some("pty-exit"),
        );
        finished.finished_at = Some(shutdown - 60_000);
        write_fixture(
            &path,
            vec![
                // (a) the graceful-stop cohort.
                fixture_rec(
                    "graceful-a",
                    "closed",
                    shutdown,
                    Some(shutdown),
                    Some("pty-exit"),
                ),
                fixture_rec(
                    "graceful-b",
                    "closed",
                    shutdown - 2_000,
                    Some(shutdown - 1_000),
                    Some("pty-exit"),
                ),
                // An idle-but-live shell the poll closed just before shutdown.
                fixture_rec(
                    "poll-dead-recent",
                    "closed",
                    shutdown - 120_000,
                    Some(shutdown - 60_000),
                    Some("poll-dead"),
                ),
                // (b) closed 30 min before shutdown — stale relative to the anchor.
                fixture_rec(
                    "pty-exit-30min-early",
                    "closed",
                    shutdown - 30 * 60_000,
                    Some(shutdown - 30 * 60_000),
                    Some("pty-exit"),
                ),
                fixture_rec(
                    "poll-dead-30min-early",
                    "closed",
                    shutdown - 31 * 60_000,
                    Some(shutdown - 30 * 60_000),
                    Some("poll-dead"),
                ),
                // (c) deliberate closes, at the shutdown instant.
                fixture_rec(
                    "user-closed",
                    "closed",
                    shutdown,
                    Some(shutdown),
                    Some("user-close"),
                ),
                fixture_rec(
                    "orphan",
                    "closed",
                    shutdown,
                    Some(shutdown),
                    Some("no-terminal"),
                ),
                // (d) finished.
                finished,
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        let expected = vec![
            "graceful-a".to_string(),
            "graceful-b".to_string(),
            "poll-dead-recent".to_string(),
        ];
        // Clean boot: the shutdown marker is the anchor.
        assert_eq!(restorable_ids(&store, Some(shutdown), true), expected);
        // Unclean boot (marker excluded): the rows' own stamps anchor at the
        // same instant, so the answer is identical.
        assert_eq!(
            restorable_ids(&store, Some(shutdown - 86_400_000), false),
            expected
        );
    }

    /// The ledger roster ([`SessionLifecycleStore::roster_records`]) is the
    /// restore set with FINISHED rows kept: a graceful-stop cohort (every row
    /// closed `pty-exit`) is non-empty and a finished row stays in it (so
    /// Finish is undoable from the roster), while a stale `open` ghost, a
    /// deliberate close and the losing row of a terminal collision are left
    /// out — exactly as the restore set leaves them out, so the "will come
    /// back" preview matches the next boot's restore census.
    #[test]
    fn roster_records_is_the_restore_set_plus_finished_rows() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let shutdown = 1_700_000_000_000_i64;
        let mut finished = fixture_rec(
            "finished-pty-exit",
            "closed",
            shutdown,
            Some(shutdown),
            Some("pty-exit"),
        );
        finished.finished_at = Some(shutdown - 1_000);
        // Two open rows on ONE terminal: only the newer survives the dedupe.
        let mut collided_old = fixture_rec("collided-old", "open", shutdown - 5_000, None, None);
        collided_old.terminal_id = "term-shared".to_string();
        let mut collided_new = fixture_rec("collided-new", "open", shutdown - 1_000, None, None);
        collided_new.terminal_id = "term-shared".to_string();
        write_fixture(
            &path,
            vec![
                fixture_rec(
                    "graceful",
                    "closed",
                    shutdown,
                    Some(shutdown),
                    Some("pty-exit"),
                ),
                finished,
                fixture_rec("stale-open", "open", shutdown - 72 * 3_600_000, None, None),
                collided_old,
                collided_new,
                fixture_rec(
                    "user-closed",
                    "closed",
                    shutdown,
                    Some(shutdown),
                    Some("user-close"),
                ),
                fixture_rec(
                    "stale-pty-exit",
                    "closed",
                    shutdown - 3_600_000,
                    Some(shutdown - 3_600_000),
                    Some("pty-exit"),
                ),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        let mut ids: Vec<String> = store
            .roster_records(Some(shutdown), true)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            vec![
                "collided-new".to_string(),
                "finished-pty-exit".to_string(),
                "graceful".to_string(),
            ]
        );
        // …and the restore set is exactly its unfinished part.
        assert_eq!(
            restorable_ids(&store, Some(shutdown), true),
            vec!["collided-new".to_string(), "graceful".to_string()]
        );
    }

    /// A restore re-asserts the rows it brings back (`record_open` stamps
    /// `last_seen_at = now`). That must not move the window the REST of the
    /// prior cohort is judged against: rows closed `pty-exit` at the shutdown
    /// instant T stay admitted after a sibling was re-opened 30 minutes into
    /// this process's life — otherwise a second page restored later in a long
    /// rebuild restores nothing and the ledger poll drops that cohort.
    #[test]
    fn this_process_restoring_a_sibling_does_not_age_out_the_prior_cohort() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let shutdown = 1_700_000_000_000_i64;
        let boot = shutdown + 3 * 3_600_000;
        write_fixture(
            &path,
            ["page-a-sib", "page-b-1", "page-b-2"]
                .iter()
                .map(|id| fixture_rec(id, "closed", shutdown, Some(shutdown), Some("pty-exit")))
                .collect(),
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(boot);

        // Page A restores its sibling 30 minutes after boot (any instant after
        // `boot` models it: `record_open` stamps the real clock).
        let mut reopened = fixture_rec("page-a-sib", "open", boot + 30 * 60_000, None, None);
        reopened.terminal_id = "term-new-a".to_string();
        store.record_open(reopened);

        let expected = vec![
            "page-a-sib".to_string(),
            "page-b-1".to_string(),
            "page-b-2".to_string(),
        ];
        assert_eq!(restorable_ids(&store, Some(shutdown), true), expected);
        // The roster (what the ledger poll captures) keeps the cohort too.
        let mut roster: Vec<String> = store
            .roster_records(Some(shutdown), true)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        roster.sort();
        assert_eq!(roster, expected);
    }

    /// A row stamped during THIS process's life is judged against this
    /// process's own latest activity, not the prior anchor: a tab closed
    /// `pty-exit` an hour ago while the runner kept running is stale.
    #[test]
    fn a_close_during_this_process_is_judged_against_this_process() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let boot = 1_700_000_000_000_i64;
        write_fixture(
            &path,
            vec![
                fixture_rec(
                    "closed-an-hour-ago",
                    "closed",
                    boot + 3_600_000,
                    Some(boot + 3_600_000),
                    Some("pty-exit"),
                ),
                fixture_rec("live", "open", boot + 2 * 3_600_000, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(boot);
        assert_eq!(
            restorable_ids(&store, Some(boot - 60_000), true),
            vec!["live".to_string()]
        );
    }

    /// Crash boot, SPARSE registry: the only row is a session the operator
    /// exited (`pty-exit`) five hours before the crash. The rows alone anchor
    /// at that exit and resurrect it; the snapshot history's liveness
    /// heartbeat from just before the crash bounds the anchor and excludes it.
    #[test]
    fn crash_boot_heartbeat_keeps_a_long_exited_session_out() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let exited = 1_700_000_000_000_i64;
        let last_heartbeat = exited + 5 * 3_600_000;
        write_fixture(
            &path,
            vec![fixture_rec(
                "exited-hours-before",
                "closed",
                exited,
                Some(exited),
                Some("pty-exit"),
            )],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        // Without a history the rows are all there is (the documented
        // degraded case) — the exit is its own anchor.
        assert_eq!(
            restorable_ids(&store, None, false),
            vec!["exited-hours-before".to_string()]
        );

        let history_path = dir.path().join("session-snapshots.jsonl");
        std::fs::write(
            &history_path,
            format!(
                "{}\n",
                serde_json::json!({
                    "ts": last_heartbeat,
                    "at": "2023-11-15T03:13:20Z",
                    "reason": "heartbeat",
                    "sessions": []
                })
            ),
        )
        .unwrap();
        store.attach_snapshot_history(Arc::new(SnapshotHistory::open(&history_path).unwrap()));
        assert!(restorable_ids(&store, None, false).is_empty());
        // A clean boot is anchored by its marker, never the heartbeat.
        assert_eq!(
            restorable_ids(&store, Some(exited), true),
            vec!["exited-hours-before".to_string()]
        );
    }

    /// Crash boot after an INTERMEDIATE short-lived boot: an open cohort last
    /// seen at T, and an intermediate boot that heartbeated the snapshot
    /// history at T+1h46m before dying. The heartbeat bounds only the closed
    /// arms, so the open cohort still restores (the 2026-07-19 stranding),
    /// while the sparse-registry `pty-exit` row stays excluded.
    #[test]
    fn crash_boot_intermediate_heartbeat_does_not_strand_an_open_cohort() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        let intermediate_heartbeat = t + 3_600_000 + 46 * 60_000;
        let exited = t - 5 * 3_600_000;
        write_fixture(
            &path,
            vec![
                fixture_rec("cohort-1", "open", t, None, None),
                fixture_rec("cohort-2", "open", t - 60_000, None, None),
                fixture_rec("exited", "closed", exited, Some(exited), Some("pty-exit")),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        let history_path = dir.path().join("session-snapshots.jsonl");
        std::fs::write(
            &history_path,
            format!(
                "{}\n",
                serde_json::json!({
                    "ts": intermediate_heartbeat,
                    "at": "2023-11-14T23:59:20Z",
                    "reason": "heartbeat",
                    "sessions": []
                })
            ),
        )
        .unwrap();
        store.attach_snapshot_history(Arc::new(SnapshotHistory::open(&history_path).unwrap()));
        assert_eq!(
            restorable_ids(&store, None, false),
            vec!["cohort-1".to_string(), "cohort-2".to_string()],
            "the open cohort is anchored by its own rows, never the heartbeat"
        );
    }

    /// A `needs-account` row waiting for the operator is held by the poll
    /// (never refreshed — the hold itself keeps it on the roster and in the
    /// restore set) instead of being closed `no-terminal`, and the wait ends on
    /// a verified re-open, a close, or Finish.
    #[test]
    fn an_awaiting_account_row_is_held_until_resumed_closed_or_finished() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let old = Utc::now().timestamp_millis() - 3_600_000;
        write_fixture(
            &path,
            vec![
                fixture_rec("needs-account", "open", old, None, None),
                fixture_rec("finish-me", "open", old, None, None),
                fixture_rec("close-me", "open", old, None, None),
                fixture_rec("not-waiting", "open", old, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        for id in ["needs-account", "finish-me", "close-me"] {
            store.mark_awaiting_account(id, Utc::now().timestamp_millis(), &NONE_LIVE);
        }
        let now = Utc::now().timestamp_millis();
        assert!(!store.poll_hold_awaiting_account("not-waiting", now));
        assert!(store.poll_hold_awaiting_account("needs-account", now));
        assert_eq!(
            store.get("needs-account").unwrap().last_seen_at,
            old,
            "the hold never refreshes the row's last-seen"
        );

        store
            .set_finished("finish-me", true, None)
            .expect("a known session");
        assert!(!store.poll_hold_awaiting_account("finish-me", now));
        assert_eq!(store.get("finish-me").unwrap().awaiting_account_since, None);
        store.record_close("close-me", "user-close");
        assert!(!store.poll_hold_awaiting_account("close-me", now));
        assert_eq!(store.get("close-me").unwrap().awaiting_account_since, None);
        store.record_open(fixture_rec("needs-account", "open", old, None, None));
        assert!(!store.poll_hold_awaiting_account("needs-account", now));
        assert_eq!(
            store.get("needs-account").unwrap().awaiting_account_since,
            None,
            "a verified resume is new life — the hold clock is cleared"
        );
        // A closed row cannot start waiting.
        store.mark_awaiting_account("close-me", Utc::now().timestamp_millis(), &NONE_LIVE);
        assert!(!store.poll_hold_awaiting_account("close-me", now));
    }

    /// The hold is capped at the open-row prune age measured from the row's
    /// ORIGINAL last-seen; it survives a restart with no re-mark, and a re-mark
    /// does not move the cap.
    #[test]
    fn the_awaiting_account_hold_ends_at_the_prune_age_from_the_original_last_seen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let original = Utc::now().timestamp_millis() - 3_600_000;
        write_fixture(
            &path,
            vec![fixture_rec("waiting", "open", original, None, None)],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.mark_awaiting_account("waiting", Utc::now().timestamp_millis(), &NONE_LIVE);
        assert!(store.poll_hold_awaiting_account("waiting", original + OPEN_STALE_MS));
        assert_eq!(
            store.get("waiting").unwrap().last_seen_at,
            original,
            "held, never refreshed"
        );

        // A restart: the durable stamp alone holds the row, and a re-mark
        // keeps the ORIGINAL last-seen.
        drop(store);
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store.poll_hold_awaiting_account("waiting", original + OPEN_STALE_MS));
        store.mark_awaiting_account("waiting", Utc::now().timestamp_millis(), &NONE_LIVE);
        assert_eq!(
            store.get("waiting").unwrap().awaiting_account_since,
            Some(original)
        );
        assert!(
            !store.poll_hold_awaiting_account("waiting", original + OPEN_STALE_MS + 1),
            "past the prune age from the original last-seen, the wait ends"
        );
        assert_eq!(
            store.get("waiting").unwrap().awaiting_account_since,
            None,
            "an expired hold clears its stamp"
        );
        assert!(
            !store.poll_hold_awaiting_account("waiting", original),
            "and stays ended until something marks it again"
        );
    }

    /// The hold must never move the restore anchor (review MAJOR 1). An
    /// intermediate boot B1 (crash at T, boot at T+2h) holds a needs-account
    /// row for one poll tick and dies; the crash boot B2 must still restore
    /// the un-held open cohort last seen at T, and keep the held row on the
    /// roster as needs-account — with no re-mark.
    #[test]
    fn an_intermediate_boots_hold_never_strands_the_open_cohort() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let crash_at = Utc::now().timestamp_millis() - 2 * 3_600_000;
        write_fixture(
            &path,
            vec![
                fixture_rec("cohort-1", "open", crash_at, None, None),
                fixture_rec("cohort-2", "open", crash_at - 60_000, None, None),
                fixture_rec("held", "open", crash_at - 30_000, None, None),
            ],
        );

        // B1: holds the row, one poll tick, dies.
        let b1 = SessionLifecycleStore::open(&path).unwrap();
        b1.mark_awaiting_account("held", Utc::now().timestamp_millis(), &NONE_LIVE);
        let (mut dead, mut no_match) = (HashMap::new(), HashMap::new());
        assert!(poll_holds_unmatched_row(
            &b1,
            "held",
            PollTerminalMatch::Unmatched,
            Utc::now().timestamp_millis(),
            &mut dead,
            &mut no_match
        ));
        drop(b1);

        // B2: a crash boot (no clean marker).
        let b2 = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            restorable_ids(&b2, None, false),
            vec![
                "cohort-1".to_string(),
                "cohort-2".to_string(),
                "held".to_string()
            ],
            "the un-held cohort is anchored at its own crash instant"
        );
        let roster: Vec<String> = b2
            .roster_records(None, false)
            .into_iter()
            .filter(|r| r.awaiting_account_since.is_some())
            .map(|r| r.claude_session_id)
            .collect();
        assert_eq!(roster, vec!["held".to_string()], "still needs-account");
        assert!(
            b2.poll_hold_awaiting_account("held", Utc::now().timestamp_millis()),
            "held across the restart by its durable stamp alone"
        );
    }

    /// A held row's stamps feed no anchor, even when something else refreshed
    /// it: a held row last seen AFTER the cohort cannot strand the cohort.
    #[test]
    fn a_held_rows_stamp_feeds_no_restore_anchor() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let crash_at = Utc::now().timestamp_millis() - 3 * 3_600_000;
        let mut held = fixture_rec("held", "open", crash_at + 2 * 3_600_000, None, None);
        held.awaiting_account_since = Some(crash_at);
        write_fixture(
            &path,
            vec![fixture_rec("cohort", "open", crash_at, None, None), held],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            restorable_ids(&store, None, false),
            vec!["cohort".to_string(), "held".to_string()]
        );
    }

    /// The poll's hold branch: an unmatched awaiting row is skipped and its
    /// close-detection streaks reset; a matched one, or one not awaiting, is
    /// classified as usual (streaks untouched).
    #[test]
    fn poll_holds_only_an_unmatched_awaiting_row_and_resets_its_streaks() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let seen = Utc::now().timestamp_millis();
        write_fixture(
            &path,
            vec![
                fixture_rec("waiting", "open", seen, None, None),
                fixture_rec("plain", "open", seen, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.mark_awaiting_account("waiting", Utc::now().timestamp_millis(), &NONE_LIVE);
        let streaks = || -> HashMap<String, u32> {
            [("waiting".to_string(), 2), ("plain".to_string(), 2)]
                .into_iter()
                .collect()
        };
        let (mut dead, mut no_match) = (streaks(), streaks());

        assert!(!poll_holds_unmatched_row(
            &store,
            "waiting",
            PollTerminalMatch::Direct,
            seen,
            &mut dead,
            &mut no_match
        ));
        assert_eq!(
            no_match.get("waiting"),
            Some(&2),
            "a matched row is not held"
        );
        assert!(!poll_holds_unmatched_row(
            &store,
            "plain",
            PollTerminalMatch::Unmatched,
            seen,
            &mut dead,
            &mut no_match
        ));
        assert_eq!(
            no_match.get("plain"),
            Some(&2),
            "a row not awaiting is not held"
        );

        assert!(poll_holds_unmatched_row(
            &store,
            "waiting",
            PollTerminalMatch::Unmatched,
            seen,
            &mut dead,
            &mut no_match
        ));
        assert_eq!(dead.get("waiting"), None);
        assert_eq!(no_match.get("waiting"), None);

        // Past the cap the same branch lets the poll classify it again.
        assert!(!poll_holds_unmatched_row(
            &store,
            "waiting",
            PollTerminalMatch::Unmatched,
            seen + OPEN_STALE_MS + 1,
            &mut dead,
            &mut no_match
        ));
    }

    /// At boot, every restore candidate the frontend would call
    /// `needs-account` is held, so a page opened later still finds it: the
    /// classifier's gates first (an unconfirmed, phantom, reconciled,
    /// origin-less or transcript-absent row restores terminal-only and is
    /// never held), then the account — a recorded dir or a unique transcript
    /// holder is not held.
    #[test]
    fn boot_holds_every_restore_candidate_whose_account_is_unknown() {
        #[derive(Debug)]
        struct Holders;
        impl TranscriptProbe for Holders {
            fn transcript_exists(&self, session_id: &str, _: Option<&str>) -> bool {
                session_id != "no-transcript"
            }
            fn transcript_config_dirs(
                &self,
                session_id: &str,
                _: Option<&str>,
            ) -> Option<Vec<PathBuf>> {
                Some(match session_id {
                    "one-holder" => vec![PathBuf::from("/h/.claude-x")],
                    "two-holders" => {
                        vec![PathBuf::from("/h/.claude-x"), PathBuf::from("/h/.claude-y")]
                    }
                    _ => Vec::new(),
                })
            }
        }
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let shutdown = 1_700_000_000_000_i64;
        let unrecorded = |id: &str| {
            let mut r = fixture_rec(id, "open", shutdown, None, None);
            r.config_dir = None;
            r.working_dir = Some("/w".to_string());
            r.origin = Some("authoritative".to_string());
            r.confirmed_at = Some(shutdown - 1_000);
            r
        };
        let mut recorded = unrecorded("recorded");
        recorded.config_dir = Some("/h/.claude-z".to_string());
        let mut observed = unrecorded("observed");
        observed.origin = Some("observed".to_string());
        // Rows the frontend restores terminal-only — never needs-account.
        let mut unconfirmed = unrecorded("unconfirmed");
        unconfirmed.confirmed_at = None;
        let mut phantom = unrecorded("phantom");
        phantom.confirmed_at = None;
        phantom.origin = Some("observed".to_string());
        let mut reconciled = unrecorded("reconciled");
        reconciled.origin = Some("reconciled".to_string());
        let mut no_origin = unrecorded("no-origin");
        no_origin.origin = None;
        let no_transcript = unrecorded("no-transcript");
        // Parity, not a gemini rule: no Gemini profile ships, so the frontend's
        // `providerDescriptorFor` returns null for `gemini` and `profile_for`
        // here returns None — neither falls back to the Claude descriptor, so
        // the row is never needs-account and is NOT held (plan
        // 2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy).
        let mut gemini = unrecorded("gemini");
        gemini.provider = "gemini".to_string();
        write_fixture(
            &path,
            vec![
                recorded,
                observed,
                unconfirmed,
                phantom,
                reconciled,
                no_origin,
                no_transcript,
                gemini,
                unrecorded("one-holder"),
                unrecorded("two-holders"),
                unrecorded("no-holder"),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        let mut held = store.hold_unresolved_account_candidates(Some(shutdown), true, &Holders);
        held.sort();
        assert_eq!(
            held,
            vec![
                "no-holder".to_string(),
                "observed".to_string(),
                "two-holders".to_string()
            ]
        );
        // The poll's first tick after this boot holds them.
        let now = shutdown + 60_000;
        assert!(store.poll_hold_awaiting_account("two-holders", now));
        assert!(store.poll_hold_awaiting_account("no-holder", now));
        assert!(!store.poll_hold_awaiting_account("one-holder", now));
    }

    /// A real on-screen session whose `pty-exit` close never flushed during
    /// a clean shutdown (the webview died before `handleExit` wrote) leaves
    /// an `open` row with a fresh-relative-to-anchor `last_seen_at` — it
    /// must restore on the clean boot (no silent session loss).
    #[test]
    fn restorable_records_admit_unflushed_close_open_row_on_clean_boot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let shutdown = 1_700_000_000_000_i64;
        write_fixture(
            &path,
            vec![
                fixture_rec(
                    "flushed",
                    "closed",
                    shutdown,
                    Some(shutdown),
                    Some("pty-exit"),
                ),
                // Last touched by the 45s poll shortly before shutdown; its
                // pty-exit close never flushed.
                fixture_rec("unflushed", "open", shutdown - 90_000, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(
            restorable_ids(&store, Some(shutdown), true),
            vec!["flushed".to_string(), "unflushed".to_string()],
            "an open row within grace of the anchor restores even on a clean boot"
        );
    }

    /// A registry whose ONLY row is a stale open ghost self-anchors (its own
    /// `last_seen_at` is the max) — the prior shutdown marker supplies the
    /// honest "last moment of life" and excludes it.
    #[test]
    fn restorable_records_marker_anchor_excludes_lone_ghost() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let shutdown = 1_700_000_000_000_i64;
        let ghost_seen = shutdown - 72 * 3_600_000;
        write_fixture(
            &path,
            vec![fixture_rec("ghost", "open", ghost_seen, None, None)],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        assert!(
            restorable_ids(&store, Some(shutdown), true).is_empty(),
            "the clean-boot marker anchor must exclude a lone stale ghost"
        );
        // Documented fallback: with no marker and no sibling rows the ghost
        // self-anchors and is admitted (defensive — better than losing a
        // real lone session on a registry with no other signal).
        assert_eq!(
            restorable_ids(&store, None, true),
            vec!["ghost".to_string()]
        );
    }

    #[test]
    fn restorable_records_includes_in_grace_poll_dead() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        // A poll-dead close inside the grace window IS restorable — the
        // shell was still alive when the poll fired, so an immediate restart
        // must bring it back rather than silently drop it.
        store.record_open(rec("poll-dead-fresh"));
        store.record_close("poll-dead-fresh", "poll-dead");
        // A poll-dead close aged beyond the grace window is NOT restorable.
        store.record_open(rec("poll-dead-stale"));
        store.record_close("poll-dead-stale", "poll-dead");

        let now = Utc::now().timestamp_millis();

        // Age `poll-dead-fresh` to now-30s (well inside grace) and
        // `poll-dead-stale` past the grace window.
        age_persisted_records(&store, &path, |m| {
            m.get_mut("poll-dead-fresh").unwrap().closed_at = Some(now - 30_000);
            m.get_mut("poll-dead-stale").unwrap().closed_at =
                Some(now - RESTORABLE_POLL_DEAD_MS - 1000);
        });
        let store = SessionLifecycleStore::open(&path).unwrap();

        let ids: Vec<String> = store
            .restorable_records(None, true)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        assert!(
            ids.contains(&"poll-dead-fresh".to_string()),
            "poll-dead closed 30s ago must be restorable; got {ids:?}"
        );
        assert!(
            !ids.contains(&"poll-dead-stale".to_string()),
            "poll-dead aged past grace must NOT be restorable; got {ids:?}"
        );
    }

    /// The 2026-07-19 mass-strand, reproduced. A crash cohort dies together at
    /// ~T; the runner is restarted ~2h later; an INTERMEDIATE boot during the
    /// downtime rewrote the shutdown marker to a later instant (T+90m). Under
    /// the old anchor that later marker `at` fed the global max and evicted
    /// every crash row (`anchor - last_seen = 90m > 10m grace`) — 81 sessions
    /// lost. Gating the marker to CLEAN boots only (this boot is unclean) keeps
    /// the whole cohort restorable: the rows supply the anchor themselves, at ~T.
    #[test]
    fn restorable_records_crash_cohort_survives_delayed_restart_marker_gated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64; // crash instant
        let ninety_min = 90 * 60_000_i64;
        // restarted 2h later — irrelevant: admission is anchor-relative.

        // Five open rows that stopped together at ~T (the crash cohort).
        write_fixture(
            &path,
            vec![
                fixture_rec("crash-0", "open", t, None, None),
                fixture_rec("crash-1", "open", t - 1_000, None, None),
                fixture_rec("crash-2", "open", t - 2_000, None, None),
                fixture_rec("crash-3", "open", t - 3_000, None, None),
                fixture_rec("crash-4", "open", t - 4_000, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        // Unclean (crash) boot: the intermediate marker at T+90m is EXCLUDED
        // from the anchor, so the crash rows anchor themselves and all survive.
        let marker_at = Some(t + ninety_min);
        let ids = restorable_ids(&store, marker_at, false);
        assert_eq!(
            ids,
            vec![
                "crash-0".to_string(),
                "crash-1".to_string(),
                "crash-2".to_string(),
                "crash-3".to_string(),
                "crash-4".to_string(),
            ],
            "the whole crash cohort survives a delayed restart (got {ids:?})"
        );

        // Control: on a CLEAN boot the same later marker IS an honest
        // last-moment-of-life signal and correctly evicts the now-stale cohort.
        assert!(
            restorable_ids(&store, marker_at, true).is_empty(),
            "a clean-boot marker 90m newer than the cohort excludes it"
        );
    }

    /// A genuine stale lone ghost (its terminal died 72h before the crash) stays
    /// EXCLUDED: a fresh crash band supplies the anchor and the ghost is far
    /// outside grace below it.
    #[test]
    fn restorable_records_still_excludes_stale_ghost() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        // 1h later — irrelevant: admission is anchor-relative.

        write_fixture(
            &path,
            vec![
                fixture_rec("crash-0", "open", t, None, None),
                fixture_rec("crash-1", "open", t - 1_000, None, None),
                fixture_rec("crash-2", "open", t - 2_000, None, None),
                fixture_rec("stale-ghost", "open", t - 72 * 3_600_000, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        let ids = restorable_ids(&store, None, false);
        assert_eq!(
            ids,
            vec![
                "crash-0".to_string(),
                "crash-1".to_string(),
                "crash-2".to_string(),
            ],
            "the crash band restores; the 72h stale ghost stays excluded"
        );
    }

    /// The incident's measured shape (plan
    /// `2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-restore-set`):
    /// the liveness poll's process snapshots failed for the last stretch of
    /// the prior process's life, so no row was TOUCHED after T, while sessions
    /// kept being spawned up to T+39m. The clean marker was stamped at T+77m.
    /// Boot at T+3h.
    const STARVED_COHORT: [&str; 5] = [
        "starved-0000",
        "starved-0010",
        "starved-0020",
        "starved-0030",
        "starved-0039",
    ];

    /// Five open rows spread from `t` to `t + 39m` (ids name their minute
    /// offset) plus one ghost last seen 72h before `t`.
    fn starved_cohort_fixture(t: i64) -> Vec<TerminalSessionRecord> {
        let minute = 60_000_i64;
        let mut recs: Vec<TerminalSessionRecord> = [0_i64, 10, 20, 30, 39]
            .iter()
            .zip(STARVED_COHORT)
            .map(|(m, id)| fixture_rec(id, "open", t + m * minute, None, None))
            .collect();
        recs.push(fixture_rec(
            "ghost-72h",
            "open",
            t - 72 * 3_600_000,
            None,
            None,
        ));
        recs
    }

    /// Attach an observation epoch to `store` as THIS process would at boot:
    /// when `prior_observed_at` is set, a PRIOR process first records it into
    /// the sidecar under `dir`.
    fn attach_epoch(
        store: &SessionLifecycleStore,
        dir: &Path,
        prior_observed_at: Option<i64>,
    ) -> Arc<ObservationEpoch> {
        let path = dir.join(crate::session::observation_epoch::EPOCH_FILE_NAME);
        if let Some(at) = prior_observed_at {
            assert!(ObservationEpoch::open(&path, at - 3_600_000).record_tick(true, at, &[]));
        }
        let epoch = Arc::new(ObservationEpoch::open(&path, i64::MAX - 1));
        store.attach_observation_epoch(epoch.clone());
        epoch
    }

    /// The prior process's last SUCCESSFUL observation was at T (no touch
    /// landed after it), so the cohort is fresh relative to what the runner
    /// could see; the 72h ghost — stale long before T — stays out.
    #[test]
    fn restorable_records_snapshot_starved_cohort_survives_early_clean_marker() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        let marker_at = t + 77 * 60_000;
        write_fixture(&path, starved_cohort_fixture(t));
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(t + 3 * 3_600_000);
        attach_epoch(&store, dir.path(), Some(t));

        assert_eq!(
            restorable_ids(&store, Some(marker_at), true),
            STARVED_COHORT.map(str::to_string).to_vec(),
            "every session on screen when the snapshots starved is restored; the 72h ghost is not"
        );
    }

    /// The rows of [`starved_cohort_fixture`] within the open-row grace of the
    /// cohort's own newest stamp (`t + 39m`): what self-anchoring admits.
    const STARVED_COHORT_NEWEST_BAND: [&str; 2] = ["starved-0030", "starved-0039"];

    /// The documented one-boot transition, as production runs it: NO epoch
    /// (first boot after the upgrade, or a pre-fix prior process), and the
    /// old marker carries no `teardown_complete` field, so it reads `false`
    /// and boot attaches `false`. The open anchor is then the prior process's
    /// row stamps alone: the rows within the grace of the cohort's newest
    /// stamp restore and the older ones still strand. Pinned so the fallback
    /// is a decision, not an accident.
    #[test]
    fn restorable_records_snapshot_starved_cohort_without_epoch_still_strands() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        write_fixture(&path, starved_cohort_fixture(t));
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(t + 3 * 3_600_000);
        store.attach_prior_teardown_complete(false);
        let epoch = attach_epoch(&store, dir.path(), None);
        assert!(
            epoch.boot_notice().is_some(),
            "the absent epoch is announced"
        );

        assert_eq!(
            restorable_ids(&store, Some(t + 77 * 60_000), true),
            STARVED_COHORT_NEWEST_BAND.map(str::to_string).to_vec()
        );
    }

    /// With no teardown evidence attached at all (the store used standalone),
    /// the marker anchors open rows as it always did, so with no epoch the
    /// whole starved cohort strands.
    #[test]
    fn restorable_records_without_epoch_or_teardown_evidence_keeps_the_marker() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        write_fixture(&path, starved_cohort_fixture(t));
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(t + 3 * 3_600_000);
        attach_epoch(&store, dir.path(), None);

        assert!(restorable_ids(&store, Some(t + 77 * 60_000), true).is_empty());
    }

    /// A corrupt sidecar reads as absent — the same fallback as no epoch, in
    /// the production shape (the pre-field marker attaches `false`).
    #[test]
    fn restorable_records_corrupt_epoch_falls_back_to_prior() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        write_fixture(&path, starved_cohort_fixture(t));
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(t + 3 * 3_600_000);
        store.attach_prior_teardown_complete(false);
        std::fs::write(
            dir.path()
                .join(crate::session::observation_epoch::EPOCH_FILE_NAME),
            b"{\"observedOkAt\": \"not a number\"}",
        )
        .unwrap();
        attach_epoch(&store, dir.path(), None);

        assert_eq!(
            restorable_ids(&store, Some(t + 77 * 60_000), true),
            STARVED_COHORT_NEWEST_BAND.map(str::to_string).to_vec()
        );
    }

    /// An epoch OLDER than every row (the poll last saw the table an hour
    /// before the cohort's earliest stamp) admits the whole cohort; the 72h
    /// ghost is still 71h behind it.
    #[test]
    fn restorable_records_epoch_older_than_every_row_admits_the_cohort() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        write_fixture(&path, starved_cohort_fixture(t));
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(t + 3 * 3_600_000);
        attach_epoch(&store, dir.path(), Some(t - 3_600_000));

        assert_eq!(
            restorable_ids(&store, Some(t + 77 * 60_000), true),
            STARVED_COHORT.map(str::to_string).to_vec()
        );
    }

    /// The grace boundary, both sides, measured from an epoch NEWER than the
    /// rows: 9:59 behind it is admitted, 10:01 behind it is not.
    #[test]
    fn restorable_records_epoch_newer_than_rows_keeps_the_grace_boundary() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let epoch_at = 1_700_000_000_000_i64;
        write_fixture(
            &path,
            vec![
                fixture_rec("behind-0959", "open", epoch_at - 599_000, None, None),
                fixture_rec("behind-1001", "open", epoch_at - 601_000, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(epoch_at + 3 * 3_600_000);
        attach_epoch(&store, dir.path(), Some(epoch_at));

        assert_eq!(
            restorable_ids(&store, Some(epoch_at + 3_600_000), true),
            vec!["behind-0959".to_string()]
        );
    }

    /// A CRASH boot (no clean marker counts) with an epoch: the rows alone
    /// anchor at T+39m and strand the early cohort; the epoch at T admits it.
    #[test]
    fn restorable_records_crash_boot_with_epoch_admits_the_starved_cohort() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        write_fixture(&path, starved_cohort_fixture(t));
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(t + 3 * 3_600_000);
        // Control: without the epoch the crash cohort anchors at its newest
        // spawn and loses every row more than 10 minutes older.
        assert_eq!(
            restorable_ids(&store, Some(t - 3_600_000), false),
            vec!["starved-0030".to_string(), "starved-0039".to_string()]
        );
        attach_epoch(&store, dir.path(), Some(t));
        assert_eq!(
            restorable_ids(&store, Some(t - 3_600_000), false),
            STARVED_COHORT.map(str::to_string).to_vec()
        );
    }

    /// An epoch THIS process writes never feeds the prior arm: its own ticks
    /// (or a restore's re-asserts) cannot move the window the prior cohort
    /// is judged against — in either direction.
    #[test]
    fn restorable_records_this_process_epoch_does_not_feed_prior() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        let boot = t + 3 * 3_600_000;
        write_fixture(&path, starved_cohort_fixture(t));
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(boot);
        // No prior epoch: this process observing early (t) must not rescue
        // the prior cohort, and observing late must not age it further.
        let epoch = attach_epoch(&store, dir.path(), None);
        epoch.record_ok(t);
        assert!(restorable_ids(&store, Some(t + 77 * 60_000), true).is_empty());

        let dir2 = tempdir().unwrap();
        let path2 = dir2.path().join("terminal-sessions.json");
        write_fixture(&path2, starved_cohort_fixture(t));
        let store2 = SessionLifecycleStore::open(&path2).unwrap();
        store2.set_boot_ms_for_test(boot);
        let epoch2 = attach_epoch(&store2, dir2.path(), Some(t));
        epoch2.record_ok(boot + 5 * 3_600_000);
        assert_eq!(
            restorable_ids(&store2, Some(t + 77 * 60_000), true),
            STARVED_COHORT.map(str::to_string).to_vec()
        );
    }

    /// A second boot reads the epoch the first boot's poll wrote.
    #[test]
    fn restorable_records_second_boot_reads_the_first_boots_epoch() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        let epoch_path = dir
            .path()
            .join(crate::session::observation_epoch::EPOCH_FILE_NAME);
        // First boot: a failed tick, then a successful one at T, then failures.
        let first = ObservationEpoch::open(&epoch_path, t - 3_600_000);
        assert!(!first.record_tick(false, t - 45_000, &[]));
        assert!(first.record_tick(true, t, &[]));
        assert!(!first.record_tick(false, t + 45_000, &[]));
        drop(first);

        write_fixture(&path, starved_cohort_fixture(t));
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(t + 3 * 3_600_000);
        let second = Arc::new(ObservationEpoch::open(&epoch_path, t + 3 * 3_600_000));
        assert_eq!(second.prior_observed(), Some(t));
        store.attach_observation_epoch(second);
        assert_eq!(
            restorable_ids(&store, Some(t + 77 * 60_000), true),
            STARVED_COHORT.map(str::to_string).to_vec()
        );
    }

    /// The ghost guard rails hold with an epoch set AFTER the ghost went
    /// stale: successful ticks kept not finding it alive.
    #[test]
    fn ghost_exclusions_hold_with_an_epoch_after_the_ghost() {
        let shutdown = 1_700_000_000_000_i64;
        // `restorable_records_marker_anchor_excludes_lone_ghost` shape.
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        write_fixture(
            &path,
            vec![fixture_rec(
                "ghost",
                "open",
                shutdown - 72 * 3_600_000,
                None,
                None,
            )],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        attach_epoch(&store, dir.path(), Some(shutdown - 60_000));
        assert!(restorable_ids(&store, Some(shutdown), true).is_empty());

        // `restorable_records_exclude_stale_open_ghost_after_clean_restart` shape.
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        write_fixture(
            &path,
            vec![
                fixture_rec(
                    "onscreen",
                    "closed",
                    shutdown,
                    Some(shutdown),
                    Some("pty-exit"),
                ),
                fixture_rec("ghost", "open", shutdown - 72 * 3_600_000, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        attach_epoch(&store, dir.path(), Some(shutdown - 60_000));
        assert_eq!(
            restorable_ids(&store, Some(shutdown), true),
            vec!["onscreen".to_string()]
        );
    }

    /// The live arm still ages out a row this process OBSERVED dead: with a
    /// successful observation 30 minutes after a row's last touch, that row
    /// is stale — the epoch only stops UNOBSERVED stretches counting.
    #[test]
    fn live_arm_still_ages_out_a_row_this_process_observed_dead() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        write_fixture(
            &path,
            vec![
                fixture_rec("touched-at-t", "open", t, None, None),
                fixture_rec("touched-at-t30", "open", t + 30 * 60_000, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(t - 60_000);
        attach_epoch(&store, dir.path(), None).record_ok(t + 30 * 60_000);
        let roster: Vec<String> = store
            .roster_records(Some(t - 120_000), true)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        assert_eq!(roster, vec!["touched-at-t30".to_string()]);
    }

    // Phase 3: the marker anchors open rows only after a FINISHED teardown.

    const SELF_ANCHORED_COHORT: [&str; 3] = ["cohort-00", "cohort-05", "cohort-09"];

    /// Three open rows within 10 minutes of each other, so they self-anchor:
    /// only a marker can exclude them.
    fn self_anchored_cohort(t: i64) -> Vec<TerminalSessionRecord> {
        SELF_ANCHORED_COHORT
            .iter()
            .zip([0_i64, 5, 9])
            .map(|(id, m)| fixture_rec(id, "open", t + m * 60_000, None, None))
            .collect()
    }

    /// A store over `recs`, booted at `boot`, carrying the prior teardown bit.
    fn store_with_teardown(
        dir: &Path,
        recs: Vec<TerminalSessionRecord>,
        boot: i64,
        teardown_complete: bool,
    ) -> SessionLifecycleStore {
        let path = dir.join("terminal-sessions.json");
        write_fixture(&path, recs);
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(boot);
        store.attach_prior_teardown_complete(teardown_complete);
        store
    }

    /// No epoch: a clean marker 77 minutes past a self-anchored cohort does
    /// not exclude it when its teardown was cut short. The finished-teardown
    /// marker in the same place excludes all three, as it always did.
    #[test]
    fn restorable_records_incomplete_teardown_marker_does_not_exclude_the_cohort() {
        let t = 1_700_000_000_000_i64;
        let marker = Some(t + 77 * 60_000);
        let cohort = SELF_ANCHORED_COHORT.map(str::to_string).to_vec();
        for (complete, expected) in [(false, cohort), (true, Vec::new())] {
            let dir = tempdir().unwrap();
            let store = store_with_teardown(
                dir.path(),
                self_anchored_cohort(t),
                t + 3 * 3_600_000,
                complete,
            );
            assert_eq!(
                restorable_ids(&store, marker, true),
                expected,
                "teardown_complete={complete}"
            );
        }
    }

    /// (i) With an observation epoch the teardown bit changes nothing: the
    /// epoch caps the open anchor either way. The lone ghost the poll observed
    /// dead is the shape that tells them apart if the gate ignored the epoch
    /// (the incomplete marker would leave it to self-anchor), so it is pinned
    /// beside the starved cohort.
    #[test]
    fn restorable_records_with_an_epoch_the_teardown_bit_changes_nothing() {
        let t = 1_700_000_000_000_i64;
        let shapes = [
            (
                "starved cohort",
                starved_cohort_fixture(t),
                t,
                t + 77 * 60_000,
                STARVED_COHORT.map(str::to_string).to_vec(),
            ),
            (
                "lone ghost",
                vec![fixture_rec("ghost", "open", t - 72 * 3_600_000, None, None)],
                t - 60_000,
                t,
                Vec::new(),
            ),
        ];
        for (shape, recs, epoch_at, marker_at, expected) in shapes {
            for complete in [true, false] {
                let dir = tempdir().unwrap();
                let store =
                    store_with_teardown(dir.path(), recs.clone(), t + 3 * 3_600_000, complete);
                attach_epoch(&store, dir.path(), Some(epoch_at));
                assert_eq!(
                    restorable_ids(&store, Some(marker_at), true),
                    expected,
                    "{shape}, teardown_complete={complete}"
                );
            }
        }
    }

    /// (ii) No epoch and an interrupted teardown: a lone ghost self-anchors
    /// and RESTORES. Asserted so the trade is a decision, not an accident: a
    /// ghost pane can be closed, a dropped session cannot be rebuilt. A
    /// finished teardown's marker still excludes it (the
    /// `restorable_records_marker_anchor_excludes_lone_ghost` shape).
    #[test]
    fn restorable_records_lone_ghost_restores_only_after_an_interrupted_teardown() {
        let shutdown = 1_700_000_000_000_i64;
        let ghost = || {
            vec![fixture_rec(
                "ghost",
                "open",
                shutdown - 72 * 3_600_000,
                None,
                None,
            )]
        };
        for (complete, expected) in [(false, vec!["ghost".to_string()]), (true, Vec::new())] {
            let dir = tempdir().unwrap();
            let store = store_with_teardown(dir.path(), ghost(), shutdown + 3_600_000, complete);
            assert_eq!(
                restorable_ids(&store, Some(shutdown), true),
                expected,
                "teardown_complete={complete}"
            );
        }
    }

    /// The closed arms keep the marker whatever its teardown bit: a session
    /// exited `pty-exit` an hour before an interrupted teardown is still an
    /// old exit, not a restore candidate.
    #[test]
    fn restorable_records_interrupted_teardown_keeps_the_marker_for_closed_rows() {
        let shutdown = 1_700_000_000_000_i64;
        let exited = shutdown - 3_600_000;
        let dir = tempdir().unwrap();
        let store = store_with_teardown(
            dir.path(),
            vec![fixture_rec(
                "old-exit",
                "closed",
                exited,
                Some(exited),
                Some("pty-exit"),
            )],
            shutdown + 3_600_000,
            false,
        );
        assert!(restorable_ids(&store, Some(shutdown), true).is_empty());
    }

    /// The drain's own marker stamp, end to end through the boot classifier
    /// into admission: a drain stamps `clean` but never a finished teardown,
    /// so a self-anchored cohort its marker sits 77 minutes past is still
    /// admitted on the next boot.
    #[test]
    fn restorable_records_admit_the_cohort_behind_a_drain_only_marker() {
        let dir = tempdir().unwrap();
        let marker_path = dir.path().join("last-shutdown.json");
        crate::drain::stamp_drained_marker(&marker_path);
        let boot = crate::session::shutdown_marker::read_classification(&marker_path, i64::MAX);
        let marker_at = boot.prior_marker_at.expect("the drain wrote a marker");
        let store = store_with_teardown(
            dir.path(),
            self_anchored_cohort(marker_at - 77 * 60_000),
            marker_at + 3_600_000,
            boot.teardown_complete,
        );
        assert_eq!(
            restorable_ids(&store, boot.prior_marker_at, !boot.crash_recovery),
            SELF_ANCHORED_COHORT.map(str::to_string).to_vec()
        );
    }

    /// The in-process arm of the same strand: THIS process booted before the
    /// cohort was spawned, its snapshots then failed, so nothing it wrote was
    /// ever touched. The ledger roster (what the poll captures every tick) must
    /// still hold every row, not only those within 10 minutes of the newest
    /// spawn.
    #[test]
    fn live_roster_keeps_a_starved_cohort() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        let boot = t - 60_000;
        let recs: Vec<TerminalSessionRecord> = starved_cohort_fixture(t)
            .into_iter()
            .filter(|r| r.claude_session_id != "ghost-72h")
            .collect();
        write_fixture(&path, recs);
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(boot);

        let mut roster: Vec<String> = store
            .roster_records(Some(boot - 60_000), true)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        roster.sort();
        assert_eq!(roster, STARVED_COHORT.map(str::to_string).to_vec());
    }

    /// A genuinely-newer band advances the anchor and a crash band more than
    /// `grace` OLDER is EXCLUDED from the (full-restore) set — it is stale
    /// relative to the last moment of life, exactly as an old lone ghost is.
    /// (Its row stays in the registry, so it remains resumable by hand from
    /// Past Sessions; boot restore does not re-offer it.) This pins the fix for the densest-cohort
    /// over-admission regression: an older-but-larger band must NOT re-admit
    /// stale sessions by pinning the anchor into the past.
    #[test]
    fn restorable_records_newer_band_excludes_older_crash_band() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;
        let thirty_min = 30 * 60_000_i64;

        write_fixture(
            &path,
            vec![
                // A LARGER but OLDER band (5 rows) at ~T.
                fixture_rec("old-0", "open", t, None, None),
                fixture_rec("old-1", "open", t - 1_000, None, None),
                fixture_rec("old-2", "open", t - 2_000, None, None),
                fixture_rec("old-3", "open", t - 3_000, None, None),
                fixture_rec("old-4", "open", t - 4_000, None, None),
                // A SMALLER but genuinely-NEWER band (2 rows) 30m later.
                fixture_rec("newer-0", "open", t + thirty_min, None, None),
                fixture_rec("newer-1", "open", t + thirty_min - 1_000, None, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        let ids = restorable_ids(&store, None, false);
        assert_eq!(
            ids,
            vec!["newer-0".to_string(), "newer-1".to_string()],
            "only the newest band restores; the 30m-older band is stale (got {ids:?})"
        );
    }

    /// The read-time one-live-session-per-terminal dedupe: when several admitted
    /// OPEN rows share a `terminal_id`, `restorable_records` returns exactly the
    /// most-authoritative one (CONFIRMED over unconfirmed, else newest), so the
    /// restore read never collapses N rows onto one terminal — regardless of
    /// whether the persistent boot repair has run yet.
    #[test]
    fn restorable_records_dedupes_collided_open_rows_prefers_confirmed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let t = 1_700_000_000_000_i64;

        let mk = |id: &str, terminal: &str, last_seen: i64, confirmed: Option<i64>| {
            let mut r = fixture_rec(id, "open", last_seen, None, None);
            r.terminal_id = terminal.to_string();
            r.confirmed_at = confirmed;
            r
        };
        write_fixture(
            &path,
            vec![
                // Same terminal: an older CONFIRMED real session and a newer
                // UNCONFIRMED phantom (a later re-assert). Confirmed must win.
                mk("confirmed-real", "shared", t - 5_000, Some(t - 5_000)),
                mk("unconfirmed-newer", "shared", t, None),
                // A distinct terminal — always kept.
                mk("solo", "other", t, None),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        let mut ids = restorable_ids(&store, None, false);
        ids.sort();
        assert_eq!(
            ids,
            vec!["confirmed-real".to_string(), "solo".to_string()],
            "the confirmed row wins the shared terminal; the phantom is dropped; solo kept"
        );
    }

    /// The restart half of the 2026-10-29 incident, driven through the calls
    /// the hook route makes. A pane's own row P and the session X its operator
    /// resumed are both open and confirmed; the liveness poll touched P last
    /// and X was confirmed first, so only the SessionStart stamp says X is the
    /// one running. The boot repair must close P, and the restore read must
    /// return X. Ranked without the stamp, both keep P and the repair closes
    /// the running session.
    #[test]
    fn boot_repair_and_restore_read_keep_the_resumed_session() {
        for _ in 0..32 {
            let dir = tempdir().unwrap();
            let path = dir.path().join("s.json");
            {
                let store = SessionLifecycleStore::open(&path).unwrap();
                let mut x = auth_on("resumed-x", "term-r");
                x.confirmed_at = Some(1_000);
                store.record_open(x);
                store.record_open(auth_on("pane-p", "term-r"));
                store.confirm_session("pane-p");
                store.note_session_start_hook("pane-p");
                std::thread::sleep(std::time::Duration::from_millis(2));
                store.note_session_start_hook("resumed-x");
                std::thread::sleep(std::time::Duration::from_millis(2));
                store.touch("pane-p");
            }
            let reloaded = SessionLifecycleStore::open(&path).unwrap();
            let restored = reloaded.restorable_records(None, true);
            let ids: Vec<&str> = restored
                .iter()
                .map(|r| r.claude_session_id.as_str())
                .collect();
            assert_eq!(ids, vec!["resumed-x"], "the restore read names X");

            assert_eq!(reloaded.repair_terminal_id_collisions(), 1);
            assert_eq!(reloaded.get("resumed-x").unwrap().state, "open");
            let pane = reloaded.get("pane-p").unwrap();
            assert_eq!(pane.state, "closed");
            assert_eq!(
                pane.close_reason.as_deref(),
                Some("superseded-terminal-reuse")
            );
        }
    }

    /// The order around the stamp: confirmation still leads it (the dangerous
    /// window of a reused terminal), a stamped row beats an unstamped one even
    /// when the unstamped one was seen later, and two rows with no stamp — every
    /// record written before the field existed — keep the `last_seen_at` order.
    #[test]
    fn open_authority_key_ranks_the_stamp_after_confirmation_before_last_seen() {
        let mk = |last_seen: i64, confirmed: Option<i64>, stamp: Option<i64>| {
            let mut r = fixture_rec("r", "open", last_seen, None, None);
            r.confirmed_at = confirmed;
            r.last_session_start_at = stamp;
            open_authority_key(&r, None)
        };
        assert!(mk(1, Some(1), None) > mk(9, None, Some(9)));
        assert!(mk(1, Some(1), Some(5)) > mk(9, Some(1), Some(4)));
        assert!(mk(1, Some(1), Some(5)) > mk(9, Some(1), None));
        assert!(mk(9, Some(1), None) > mk(1, Some(1), None));
    }

    /// The resumed session has been marked finished but is still open. The
    /// restore read partitions finished rows out before it dedupes, so the
    /// unfinished sibling is the one it restores, and the boot repair must not
    /// close that row on behalf of a row the read never ranked against it.
    #[test]
    fn repair_does_not_close_a_sibling_on_behalf_of_a_finished_row() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.json");
        let shutdown = 1_700_000_000_000_i64;
        let mut pane = fixture_rec("pane-p", "open", shutdown, None, None);
        pane.terminal_id = "term-r".to_string();
        pane.confirmed_at = Some(1_000);
        pane.last_session_start_at = Some(100);
        let mut finished = fixture_rec("resumed-x", "open", shutdown - 1, None, None);
        finished.terminal_id = "term-r".to_string();
        finished.confirmed_at = Some(1_000);
        finished.last_session_start_at = Some(200);
        finished.finished_at = Some(shutdown - 1);
        write_fixture(&path, vec![pane, finished]);
        let store = SessionLifecycleStore::open(&path).unwrap();

        let restored = store.restorable_records(Some(shutdown), true);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].claude_session_id, "pane-p");
        assert_eq!(store.repair_terminal_id_collisions(), 0);
        assert_eq!(store.get("pane-p").unwrap().state, "open");
        assert_eq!(store.get("resumed-x").unwrap().state, "open");
    }

    /// A close whose id does not match the terminal closes the row the boot
    /// repair would keep: the later SessionStart, and on a full tie the greatest
    /// id. Both consumers must name the same row as the one running there.
    #[test]
    fn mismatched_close_picks_the_row_the_repair_would_keep() {
        for (stamps, expected) in [
            ([Some(200), Some(100)], "row-a"),
            ([Some(100), Some(200)], "row-b"),
            ([None, None], "row-b"),
        ] {
            let mk = |id: &str, stamp: Option<i64>| {
                let mut r = fixture_rec(id, "open", 1_000, None, None);
                r.terminal_id = "shared".to_string();
                r.confirmed_at = Some(1_000);
                r.last_session_start_at = stamp;
                r
            };
            // Two stores, two directories: the close's WAL delta would replay
            // over a fixture rewritten at the same path.
            let dir = tempdir().unwrap();
            let path = dir.path().join("s.json");
            write_fixture(&path, vec![mk("row-a", stamps[0]), mk("row-b", stamps[1])]);
            let store = SessionLifecycleStore::open(&path).unwrap();
            let outcome = store.record_close_checked("unknown-id", Some("shared"), "explicit");
            match outcome {
                CloseOutcome::RedirectedAmbiguous { closed, .. } => assert_eq!(closed, expected),
                other => panic!("expected RedirectedAmbiguous, got {other:?}"),
            }

            let dir = tempdir().unwrap();
            let path = dir.path().join("s.json");
            write_fixture(&path, vec![mk("row-a", stamps[0]), mk("row-b", stamps[1])]);
            let store = SessionLifecycleStore::open(&path).unwrap();
            assert_eq!(store.repair_terminal_id_collisions(), 1);
            assert_eq!(store.get(expected).unwrap().state, "open");
        }
    }

    /// On a full key tie the boot repair and the restore read keep the SAME row,
    /// whatever order the `HashMap` yields them in.
    #[test]
    fn repair_and_dedupe_agree_on_a_full_tie() {
        for _ in 0..32 {
            let dir = tempdir().unwrap();
            let path = dir.path().join("s.json");
            let mk = |id: &str| {
                let mut r = fixture_rec(id, "open", 1_000, None, None);
                r.terminal_id = "shared".to_string();
                r.confirmed_at = Some(1_000);
                r
            };
            write_fixture(&path, vec![mk("tied-a"), mk("tied-b"), mk("tied-c")]);
            let store = SessionLifecycleStore::open(&path).unwrap();
            let kept = dedupe_open_by_terminal(store.open_records(), &HashMap::new());
            assert_eq!(kept.len(), 1);
            assert_eq!(kept[0].claude_session_id, "tied-c");
            assert_eq!(store.repair_terminal_id_collisions(), 2);
            assert_eq!(store.get("tied-c").unwrap().state, "open");
        }
    }

    /// Unit coverage for the read-time dedupe helper: confirmed beats a newer
    /// unconfirmed on the same terminal; distinct terminals both survive; an
    /// empty terminal_id is uncorrelatable and passes through; closed rows pass.
    #[test]
    fn dedupe_open_by_terminal_prefers_confirmed_then_newest() {
        let mk = |id: &str, state: &str, terminal: &str, last_seen: i64, confirmed: Option<i64>| {
            let mut r = fixture_rec(id, state, last_seen, None, None);
            r.terminal_id = terminal.to_string();
            r.confirmed_at = confirmed;
            r
        };
        let out = dedupe_open_by_terminal(
            vec![
                mk("conf-old", "open", "A", 1_000, Some(1_000)),
                mk("unconf-new", "open", "A", 2_000, None),
                mk("b-newer", "open", "B", 3_000, None),
                mk("b-older", "open", "B", 1_500, None),
                mk("empty-term-1", "open", "", 4_000, None),
                mk("empty-term-2", "open", "", 5_000, None),
            ],
            &HashMap::new(),
        );
        let mut kept: Vec<String> = out.into_iter().map(|r| r.claude_session_id).collect();
        kept.sort();
        assert_eq!(
            kept,
            vec![
                "b-newer".to_string(),      // newest on terminal B
                "conf-old".to_string(),     // confirmed beats newer unconfirmed on A
                "empty-term-1".to_string(), // empty terminal_id: uncorrelatable, both pass
                "empty-term-2".to_string(),
            ]
        );
    }

    // ---- Phase 2 of 2026-11-27-in-tab-resume-leaves-the-tab-record-on-its-
    // ---- startup-id: restore ranks by what the row HOLDS.

    /// A store over rows on ONE terminal (`term-1`), all confirmed, with the
    /// REAL on-disk transcript probe attached to a temp config dir that holds a
    /// `<id>.jsonl` for exactly the ids in `with_transcript`. Rows are
    /// `(id, last_seen_at, working_dir)`; a `None` working dir makes that row's
    /// probe UNKNOWN (the probe refuses to answer without a project path).
    fn transcript_ranking_store(
        rows: &[(&str, i64, Option<&str>)],
        with_transcript: &[&str],
    ) -> (tempfile::TempDir, SessionLifecycleStore) {
        let dir = tempdir().unwrap();
        let cfg = dir.path().join("claude-cfg");
        let recs: Vec<TerminalSessionRecord> = rows
            .iter()
            .map(|(id, last_seen, wd)| {
                let mut r = fixture_rec(id, "open", *last_seen, None, None);
                r.terminal_id = "term-1".to_string();
                r.confirmed_at = Some(*last_seen);
                r.working_dir = wd.map(str::to_string);
                r
            })
            .collect();
        for id in with_transcript {
            let path = crate::terminal::transcript::session_transcript_path(&cfg, "C:/repo", id);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, r#"{"type":"user"}"#).unwrap();
        }
        let store_path = dir.path().join("terminal-sessions.json");
        write_fixture(&store_path, recs);
        let store = SessionLifecycleStore::open(&store_path).unwrap();
        store.attach_transcript_probe(Arc::new(
            crate::session::reconcile::DiskTranscriptIndex::with_config_dirs(vec![cfg]),
        ));
        (dir, store)
    }

    fn open_ids(store: &SessionLifecycleStore) -> Vec<String> {
        let mut ids: Vec<String> = store
            .open_records()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        ids.sort();
        ids
    }

    /// P = the pane's startup row (confirmed, NEWER `last_seen_at` because the
    /// liveness poll touched it last, no transcript); X = the resumed row
    /// (confirmed, older, holds the transcript). Restore returns X only. The
    /// boot repair closes NOTHING: P loses only on the transcript probe, which
    /// has known false negatives, so the destructive repair leaves it open and
    /// the restore read keeps choosing X.
    ///
    /// Mutation: drop the `transcript != Some(false)` term from
    /// `open_authority_key` -> P (newer) wins the restore read and this
    /// reddens; let the repair close on the full key -> it closes P and this
    /// reddens.
    #[test]
    fn restore_returns_the_row_that_holds_the_transcript_over_a_newer_blank_sibling() {
        let (_d, store) = transcript_ranking_store(
            &[
                ("rank-p", 1_700_000_005_000, Some("C:/repo")),
                ("rank-x", 1_700_000_000_000, Some("C:/repo")),
            ],
            &["rank-x"],
        );
        assert_eq!(
            restorable_ids(&store, None, false),
            vec!["rank-x".to_string()]
        );
        // The read closes nothing.
        assert_eq!(
            open_ids(&store),
            vec!["rank-p".to_string(), "rank-x".to_string()]
        );

        assert_eq!(store.repair_terminal_id_collisions(), 0);
        assert_eq!(
            open_ids(&store),
            vec!["rank-p".to_string(), "rank-x".to_string()]
        );
        assert_eq!(
            restorable_ids(&store, None, false),
            vec!["rank-x".to_string()]
        );
    }

    /// No later id was observed: P alone restores exactly as before.
    #[test]
    fn a_lone_blank_startup_row_still_restores() {
        let (_d, store) =
            transcript_ranking_store(&[("alone-p", 1_700_000_005_000, Some("C:/repo"))], &[]);
        assert_eq!(
            restorable_ids(&store, None, false),
            vec!["alone-p".to_string()]
        );
        assert_eq!(store.repair_terminal_id_collisions(), 0);
        assert_eq!(open_ids(&store), vec!["alone-p".to_string()]);
    }

    /// UNKNOWN never demotes. P's probe cannot run (no working dir) and P is
    /// newer, X holds a transcript: the existing order decides, so P is
    /// returned, and the READ closes neither row (both stay open; the
    /// one-row-per-terminal rule only picks which one this read returns).
    ///
    /// Mutation: treat UNKNOWN as absent (`transcript == Some(true)` in
    /// `open_authority_key`) -> P is demoted and X is returned; this reddens.
    #[test]
    fn an_unknown_probe_never_demotes_a_row() {
        let (_d, store) = transcript_ranking_store(
            &[
                ("unk-p", 1_700_000_005_000, None),
                ("unk-x", 1_700_000_000_000, Some("C:/repo")),
            ],
            &["unk-x"],
        );
        assert_eq!(store.probe_transcript_exists("unk-p", None), None);
        assert_eq!(
            store.probe_transcript_exists("unk-x", Some("C:/repo")),
            Some(true)
        );
        assert_eq!(
            restorable_ids(&store, None, false),
            vec!["unk-p".to_string()]
        );
        assert_eq!(
            open_ids(&store),
            vec!["unk-p".to_string(), "unk-x".to_string()]
        );
    }

    /// X has no transcript either: both probes read absent, so the term ties and
    /// the existing order (newest `last_seen_at`) decides; nothing is closed by
    /// the read.
    ///
    /// Mutation: invert the term (`transcript == Some(false)`) -> still ties
    /// here, so this test is not the one that catches it; the first test is.
    #[test]
    fn two_blank_rows_keep_the_existing_order() {
        let (_d, store) = transcript_ranking_store(
            &[
                ("blank-p", 1_700_000_005_000, Some("C:/repo")),
                ("blank-x", 1_700_000_000_000, Some("C:/repo")),
            ],
            &[],
        );
        assert_eq!(
            restorable_ids(&store, None, false),
            vec!["blank-p".to_string()]
        );
        assert_eq!(
            open_ids(&store),
            vec!["blank-p".to_string(), "blank-x".to_string()]
        );
    }

    /// `rebind_terminal` re-points an open record at the terminal that now
    /// hosts it WITHOUT refreshing `last_seen_at` — the whole reason it exists
    /// rather than a `record_open` re-assert. A stale row must keep aging out
    /// on schedule even after a cold restore rebinds it, or ghost rows become
    /// immortal (the hazard that gated the re-assert to verified resumes and
    /// so let the orphan-PTY leak run unbounded).
    #[test]
    fn rebind_terminal_updates_binding_without_refreshing_liveness() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        store.record_open(rec("s1"));
        let before = store.get("s1").unwrap();
        assert_eq!(before.terminal_id, "term-abc");

        // Age `last_seen_at` so a refresh would be unmistakable.
        let aged = before.last_seen_at - 600_000;
        age_persisted_records(&store, &path, |m| {
            m.get_mut("s1").unwrap().last_seen_at = aged;
        });
        let store = SessionLifecycleStore::open(&path).unwrap();

        store.rebind_terminal("s1", "term-fresh", 5);

        let after = store.get("s1").unwrap();
        assert_eq!(after.terminal_id, "term-fresh", "binding must move");
        assert_eq!(after.zone_index, 5, "zone must move with the binding");
        assert_eq!(
            after.last_seen_at, aged,
            "rebind must NOT refresh last_seen_at (ghost rows would become immortal)"
        );
        assert_eq!(after.state, "open");
        assert_eq!(
            after.confirmed_at, before.confirmed_at,
            "rebind must not touch provenance"
        );

        // Survives a reload — the rebind is persisted, not in-memory only.
        let reloaded = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(reloaded.get("s1").unwrap().terminal_id, "term-fresh");
    }

    /// A rebind is a no-op on a record that is absent or no longer `open` —
    /// a closed row is not a restore target and must not be silently revived.
    #[test]
    fn rebind_terminal_is_a_noop_for_absent_or_closed_records() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        // Absent — must not panic or create a row.
        store.rebind_terminal("ghost", "term-fresh", 1);
        assert!(store.get("ghost").is_none());

        store.record_open(rec("s2"));
        store.record_close("s2", "user-closed");
        store.rebind_terminal("s2", "term-fresh", 1);

        let after = store.get("s2").unwrap();
        assert_eq!(
            after.terminal_id, "term-abc",
            "a closed record must not be rebound"
        );
        assert_eq!(after.state, "closed");
    }

    /// Review fixes 4, item 1: an EXPIRED hold stamp is not a hold, so its open
    /// row feeds the restore anchor again; a live hold still feeds none.
    #[test]
    fn an_expired_hold_stamp_feeds_the_restore_anchor_again() {
        let now = Utc::now().timestamp_millis();
        let mut cohort = fixture_rec("cohort", "open", now - 3 * 3_600_000, None, None);
        cohort.awaiting_account_since = None;
        let mut expired = fixture_rec("expired", "open", now - 3_600_000, None, None);
        expired.awaiting_account_since = Some(now - OPEN_STALE_MS - 60_000);
        let mut held = fixture_rec("held", "open", now - 60_000, None, None);
        held.awaiting_account_since = Some(now - 86_400_000);
        let rows = [cohort, expired, held];
        let anchors = restore_anchors(
            rows.iter(),
            None,
            false,
            None,
            None,
            Observed::default(),
            i64::MAX,
            now,
        );
        assert_eq!(
            anchors.prior,
            Some(now - 3_600_000),
            "the expired-stamp row feeds the anchor; the live hold does not"
        );
    }

    /// Review fixes 4, item 1: a re-mark after the hold expired re-stamps from
    /// the row's current last-seen and starts a new hold.
    #[test]
    fn a_re_mark_after_the_hold_expired_re_stamps() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = Utc::now().timestamp_millis();
        let last_seen = now - 3_600_000;
        let mut row = fixture_rec("waiting", "open", last_seen, None, None);
        row.awaiting_account_since = Some(now - OPEN_STALE_MS - 60_000);
        write_fixture(&path, vec![row]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.mark_awaiting_account("waiting", now, &NONE_LIVE);
        assert_eq!(
            store.get("waiting").unwrap().awaiting_account_since,
            Some(last_seen),
            "an expired stamp is treated as absent"
        );
        assert!(store.poll_hold_awaiting_account("waiting", now));
    }

    /// Review fixes 4, item 2: a profile resume's restore-pending mark sets the
    /// pending marker only — it is not a boot restore, so the census never
    /// counts it.
    #[test]
    fn a_profile_resume_pending_mark_is_not_a_boot_restore() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("profile"));
        store.mark_restore_pending("profile", false);
        let got = store.get("profile").unwrap();
        assert!(got.restore_pending_at.is_some(), "pending is still marked");
        assert_eq!(got.restored_from_boot_at, None);
        assert_eq!(got.restore_tier, None);
        assert!(
            crate::session::restore_census::observe_restored(&store, 0).is_empty(),
            "a profile resume is not in the boot-restore census"
        );
    }

    /// Review fixes 4, item 2: the profile path never marks a closed row.
    #[test]
    fn a_profile_resume_pending_mark_skips_a_closed_row() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(rec("gone"));
        store.record_close("gone", "user-close");
        store.mark_restore_pending("gone", false);
        let got = store.get("gone").unwrap();
        assert_eq!(got.restore_pending_at, None);
        assert_eq!(got.restore_tier, None);
    }

    /// Review fixes 4, item 3: every close path clears the awaiting-account
    /// stamp — the two `record_open` supersede arms and the boot collision
    /// repair, not only `record_close`.
    ///
    /// The rows carry an EXPIRED stamp: a live hold detaches its terminal, so a
    /// live-held row is never superseded at all (see
    /// `a_held_row_is_out_of_terminal_contention_in_the_repair`). An expired
    /// stamp is no hold, so its row contends like any other — and its close
    /// must not leave the stale stamp behind.
    #[test]
    fn a_superseded_close_clears_the_awaiting_account_stamp() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = Utc::now().timestamp_millis();
        let on = |id: &str, terminal: &str, seen: i64, confirmed: bool| {
            let mut r = fixture_rec(id, "open", seen, None, None);
            r.terminal_id = terminal.to_string();
            r.confirmed_at = confirmed.then_some(seen);
            r.awaiting_account_since = Some(now - OPEN_STALE_MS - 60_000);
            r
        };
        write_fixture(
            &path,
            vec![
                on("phantom", "term-a", now - 60_000, false),
                on("prior-run", "term-b", now - 60_000, true),
                on("repair-loser", "term-c", now - 120_000, true),
                on("repair-winner", "term-c", now - 60_000, true),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();

        let mut incoming = rec("new-a");
        incoming.terminal_id = "term-a".to_string();
        incoming.origin = Some("authoritative".to_string());
        store.record_open(incoming);
        let mut incoming = rec("new-b");
        incoming.terminal_id = "term-b".to_string();
        incoming.confirmed_at = Some(now);
        store.record_open(incoming);
        assert_eq!(store.repair_terminal_id_collisions(), 1);

        for (id, reason) in [
            ("phantom", "superseded"),
            ("prior-run", "superseded-terminal-reuse"),
            ("repair-loser", "superseded-terminal-reuse"),
        ] {
            let got = store.get(id).unwrap();
            assert_eq!(got.state, "closed", "{id}");
            assert_eq!(got.close_reason.as_deref(), Some(reason), "{id}");
            assert_eq!(got.awaiting_account_since, None, "{id}: stamp cleared");
        }
    }

    /// Review fixes 4, item 4: only a DIRECT terminal match releases a held
    /// row; a match made by the (page_id, title, working_dir) fallback alone
    /// keeps it held.
    #[test]
    fn a_fallback_only_terminal_match_never_releases_a_held_row() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let seen = Utc::now().timestamp_millis();
        write_fixture(&path, vec![fixture_rec("held", "open", seen, None, None)]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.mark_awaiting_account("held", seen, &NONE_LIVE);
        let (mut dead, mut no_match) = (HashMap::new(), HashMap::new());
        assert!(
            poll_holds_unmatched_row(
                &store,
                "held",
                PollTerminalMatch::Fallback,
                seen,
                &mut dead,
                &mut no_match
            ),
            "a fallback match is not the row's own terminal"
        );
        assert!(!poll_holds_unmatched_row(
            &store,
            "held",
            PollTerminalMatch::Direct,
            seen,
            &mut dead,
            &mut no_match
        ));
    }

    /// Review fixes 4, item 5: a held row never wins a terminal from a row
    /// admitted on recency — the fresh row's terminal is restored, and the
    /// held row is still in the set, still needs-account.
    #[test]
    fn a_held_row_never_wins_a_terminal_from_a_row_admitted_on_recency() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let crash_at = Utc::now().timestamp_millis() - 3_600_000;
        let mut held = fixture_rec("held", "open", crash_at, None, None);
        held.terminal_id = "term-shared".to_string();
        held.confirmed_at = Some(crash_at - 60_000);
        held.awaiting_account_since = Some(crash_at);
        let mut fresh = fixture_rec("fresh", "open", crash_at - 30_000, None, None);
        fresh.terminal_id = "term-shared".to_string();
        write_fixture(&path, vec![held, fresh]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        let restored = store.restorable_records(None, false);
        let on_terminal: Vec<&str> = restored
            .iter()
            .filter(|r| r.terminal_id == "term-shared" && r.awaiting_account_since.is_none())
            .map(|r| r.claude_session_id.as_str())
            .collect();
        assert_eq!(
            on_terminal,
            vec!["fresh"],
            "the fresh row restores the terminal"
        );
        assert!(
            restored
                .iter()
                .any(|r| r.claude_session_id == "held" && r.awaiting_account_since.is_some()),
            "the held row is still offered as needs-account"
        );
    }
    /// Review fixes 5: the fix-4 fixture — a confirmed row held for an account
    /// choice and a fresh unconfirmed row that now owns the held row's old
    /// terminal id. The hold detaches the held row, so the boot collision
    /// repair finds no collision: the fresh row stays open and the held row
    /// stays held.
    #[test]
    fn a_held_row_is_out_of_terminal_contention_in_the_repair() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let crash_at = Utc::now().timestamp_millis() - 3_600_000;
        let mut held = fixture_rec("held", "open", crash_at, None, None);
        held.terminal_id = "term-shared".to_string();
        held.confirmed_at = Some(crash_at - 60_000);
        let mut fresh = fixture_rec("fresh", "open", crash_at - 30_000, None, None);
        fresh.terminal_id = "term-shared".to_string();
        write_fixture(&path, vec![held, fresh]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        let now = Utc::now().timestamp_millis();
        store.mark_awaiting_account("held", now, &NONE_LIVE);

        assert_eq!(
            store.repair_terminal_id_collisions(),
            0,
            "no collision left"
        );
        let fresh = store.get("fresh").unwrap();
        assert_eq!(fresh.state, "open", "the fresh row keeps its terminal");
        assert_eq!(fresh.terminal_id, "term-shared");
        let held = store.get("held").unwrap();
        assert_eq!(held.state, "open");
        assert!(
            awaiting_account_hold(&held, now),
            "the held row is still held"
        );
        assert_eq!(held.terminal_id, "", "held = unbound");
        assert_eq!(held.page_id, "default", "placement is kept");
    }

    /// Review fixes 5: a new confirmed session opening on a held row's old
    /// terminal id does not supersede the held row — it no longer holds that
    /// terminal.
    #[test]
    fn record_open_on_a_held_rows_old_terminal_does_not_close_it() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let seen = Utc::now().timestamp_millis() - 60_000;
        let mut held = fixture_rec("held", "open", seen, None, None);
        held.terminal_id = "term-old".to_string();
        held.confirmed_at = Some(seen);
        held.origin = Some("authoritative".to_string());
        write_fixture(&path, vec![held]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        let now = Utc::now().timestamp_millis();
        store.mark_awaiting_account("held", now, &NONE_LIVE);

        let mut incoming = rec("new-session");
        incoming.terminal_id = "term-old".to_string();
        incoming.origin = Some("authoritative".to_string());
        incoming.confirmed_at = Some(now);
        store.record_open(incoming);

        let held = store.get("held").unwrap();
        assert_eq!(held.state, "open", "not superseded");
        assert_eq!(held.close_reason, None);
        assert!(awaiting_account_hold(&held, now), "still held");
        assert_eq!(
            store
                .find_open_by_terminal("term-old")
                .unwrap()
                .claude_session_id,
            "new-session"
        );
    }

    /// Review fixes 5: the poll never releases a hold through the held row's
    /// OLD terminal id once that id hosts another session — the held row is
    /// unbound, so the match is never `Direct`.
    #[test]
    fn the_poll_never_releases_a_hold_via_a_terminal_now_hosting_another_session() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let seen = Utc::now().timestamp_millis() - 60_000;
        let mut held = fixture_rec("held", "open", seen, None, None);
        held.terminal_id = "term-reused".to_string();
        held.confirmed_at = Some(seen);
        write_fixture(&path, vec![held]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        let now = Utc::now().timestamp_millis();
        store.mark_awaiting_account("held", now, &NONE_LIVE);
        let mut other = rec("other");
        other.terminal_id = "term-reused".to_string();
        store.record_open(other);

        let rec = store.get("held").unwrap();
        let live = |t: &str| t == "term-reused";
        let terminal_match = PollTerminalMatch::for_record(&rec, live, false);
        assert_eq!(terminal_match, PollTerminalMatch::Unmatched);
        let (mut dead, mut no_match) = (HashMap::new(), HashMap::new());
        assert!(
            poll_holds_unmatched_row(
                &store,
                "held",
                terminal_match,
                now,
                &mut dead,
                &mut no_match
            ),
            "still held"
        );
        assert!(awaiting_account_hold(&store.get("held").unwrap(), now));
    }

    /// Review fixes 5: a bind ends the hold — a verified resume's `record_open`
    /// and a `rebind_terminal` both re-bind the row and clear the stamp, so a
    /// bound row is never a held one.
    #[test]
    fn a_bind_ends_the_hold() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let seen = Utc::now().timestamp_millis() - 60_000;
        let mut a = fixture_rec("resumed", "open", seen, None, None);
        a.terminal_id = "term-a".to_string();
        let mut b = fixture_rec("rebound", "open", seen, None, None);
        b.terminal_id = "term-b".to_string();
        write_fixture(&path, vec![a, b]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        let now = Utc::now().timestamp_millis();
        store.mark_awaiting_account("resumed", now, &NONE_LIVE);
        store.mark_awaiting_account("rebound", now, &NONE_LIVE);

        let mut resume = rec("resumed");
        resume.terminal_id = "term-new-a".to_string();
        store.record_open(resume);
        store.rebind_terminal("rebound", "term-new-b", 3);
        for (id, terminal) in [("resumed", "term-new-a"), ("rebound", "term-new-b")] {
            let got = store.get(id).unwrap();
            assert_eq!(got.terminal_id, terminal, "{id}");
            assert_eq!(got.awaiting_account_since, None, "{id}: hold ended");
        }
    }

    /// Review fixes 5: a held row persisted with its old terminal (a file
    /// written before the rule) is detached on load; a row whose stamp has
    /// expired is no hold and keeps its binding.
    #[test]
    fn a_held_row_loaded_from_disk_is_detached() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = Utc::now().timestamp_millis();
        let mut held = fixture_rec("held", "open", now - 60_000, None, None);
        held.terminal_id = "term-held".to_string();
        held.awaiting_account_since = Some(now - 60_000);
        let mut expired = fixture_rec("expired", "open", now - 60_000, None, None);
        expired.terminal_id = "term-expired".to_string();
        expired.awaiting_account_since = Some(now - OPEN_STALE_MS - 60_000);
        write_fixture(&path, vec![held, expired]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert_eq!(store.get("held").unwrap().terminal_id, "");
        assert_eq!(store.get("expired").unwrap().terminal_id, "term-expired");
        drop(store);
        // Read the RAW file, not a reopened store: a reopen detaches again at
        // load, so it could not tell a persisted detach from a re-derived one.
        let (on_disk, _, _) = load_map(&path);
        assert_eq!(on_disk["held"].terminal_id, "", "the detach was persisted");
        assert_eq!(on_disk["expired"].terminal_id, "term-expired");
    }

    /// Review fixes 6, item 2: a finished row is never held — the mark is a
    /// no-op that stamps nothing and detaches nothing.
    #[test]
    fn mark_awaiting_account_is_a_no_op_on_a_finished_row() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = Utc::now().timestamp_millis();
        let mut done = fixture_rec("done", "open", now - 60_000, None, None);
        done.terminal_id = "term-done".to_string();
        done.finished_at = Some(now - 30_000);
        write_fixture(&path, vec![done]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        let wal = wal_path_for(&path);
        let wal_len = || std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        let before = wal_len();
        store.mark_awaiting_account("done", now, &NONE_LIVE);
        let got = store.get("done").unwrap();
        assert_eq!(
            got.awaiting_account_since, None,
            "no hold on a finished row"
        );
        assert_eq!(got.terminal_id, "term-done", "nothing detached");
        assert_eq!(wal_len(), before, "nothing written");
    }

    /// Review fixes 6, item 4: a `record_open` that leaves a held row unbound
    /// (blank incoming terminal) is not a bind — the hold stays; one carrying a
    /// terminal ends it.
    #[test]
    fn record_open_ends_the_hold_only_when_it_binds_a_terminal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = Utc::now().timestamp_millis();
        let mut held = fixture_rec("held", "open", now - 60_000, None, None);
        held.terminal_id = "term-old".to_string();
        write_fixture(&path, vec![held]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.mark_awaiting_account("held", now, &NONE_LIVE);

        let mut unbound = rec("held");
        unbound.terminal_id = String::new();
        store.record_open(unbound);
        let got = store.get("held").unwrap();
        assert_eq!(got.terminal_id, "");
        assert!(
            got.awaiting_account_since.is_some(),
            "a blank re-record keeps the hold"
        );

        let mut bound = rec("held");
        bound.terminal_id = "term-new".to_string();
        store.record_open(bound);
        let got = store.get("held").unwrap();
        assert_eq!(got.terminal_id, "term-new");
        assert_eq!(got.awaiting_account_since, None, "a bind ends the hold");
    }

    /// Review fixes 6, item 2: a rebind to a BLANK terminal is not a bind —
    /// the hold stays.
    #[test]
    fn rebind_to_a_blank_terminal_keeps_the_hold() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = Utc::now().timestamp_millis();
        let mut held = fixture_rec("held", "open", now - 60_000, None, None);
        held.terminal_id = "term-old".to_string();
        write_fixture(&path, vec![held]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.mark_awaiting_account("held", now, &NONE_LIVE);
        store.rebind_terminal("held", "", 2);
        let got = store.get("held").unwrap();
        assert!(awaiting_account_hold(&got, now), "the hold is kept");
        assert_eq!(got.terminal_id, "", "still unbound");
    }

    /// Review fixes 6, item 1 (backend guard): the store declines to hold — and
    /// so to detach — a row whose terminal is a live PTY of this process.
    #[test]
    fn mark_awaiting_account_declines_a_row_on_a_live_terminal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = Utc::now().timestamp_millis();
        let mut alive = fixture_rec("alive", "open", now - 60_000, None, None);
        alive.terminal_id = "term-live".to_string();
        let mut gone = fixture_rec("gone", "open", now - 60_000, None, None);
        gone.terminal_id = "term-dead".to_string();
        write_fixture(&path, vec![alive, gone]);
        let store = SessionLifecycleStore::open(&path).unwrap();
        let live = |t: &str| t == "term-live";
        store.mark_awaiting_account("alive", now, &live);
        store.mark_awaiting_account("gone", now, &live);
        let alive = store.get("alive").unwrap();
        assert_eq!(
            alive.terminal_id, "term-live",
            "a live session is never detached"
        );
        assert_eq!(alive.awaiting_account_since, None, "nor held");
        let gone = store.get("gone").unwrap();
        assert_eq!(
            gone.terminal_id, "",
            "a dead terminal's row is held and detached"
        );
        assert!(awaiting_account_hold(&gone, now));
    }

    /// Review fixes 5, NIT 1: a re-mark that changes nothing writes nothing —
    /// a running hold on an unbound row, and an expired stamp re-stamped to the
    /// same `last_seen_at` (the row was not seen since).
    #[test]
    fn a_re_mark_that_changes_nothing_does_not_persist() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = Utc::now().timestamp_millis();
        let stale_seen = now - OPEN_STALE_MS - 60_000;
        let mut stale = fixture_rec("stale", "open", stale_seen, None, None);
        stale.terminal_id = "term-stale".to_string();
        stale.awaiting_account_since = Some(stale_seen);
        write_fixture(
            &path,
            vec![fixture_rec("held", "open", now - 60_000, None, None), stale],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        store.mark_awaiting_account("held", now, &NONE_LIVE);
        let wal = wal_path_for(&path);
        let wal_len = || std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        let before = wal_len();
        store.mark_awaiting_account("held", now, &NONE_LIVE);
        store.mark_awaiting_account("stale", now, &NONE_LIVE);
        assert_eq!(wal_len(), before, "no delta appended");
        let stale = store.get("stale").unwrap();
        assert_eq!(stale.awaiting_account_since, Some(stale_seen));
        assert_eq!(
            stale.terminal_id, "term-stale",
            "an expired hold detaches nothing"
        );
    }

    // --- withheld boot restore (plan 2026-10-01-drain-deferred-restore-is-swept-as-orphans)

    /// Drive the lifecycle poll's no-match path for `ticks` ticks exactly as
    /// `main.rs` does for records that match NO live terminal (every prior-boot
    /// record after a crash): `classify` → `hold_for_withheld_boot_restore` →
    /// the same counter bookkeeping and `record_close(.., "no-terminal")`.
    fn simulate_no_terminal_poll_ticks(
        store: &SessionLifecycleStore,
        ticks: u32,
        boot_at_ms: Option<i64>,
        phase: BootRestorePhase,
        drain_defers_boot_resume: bool,
    ) {
        simulate_no_terminal_poll_ticks_with_census(
            store,
            ticks,
            boot_at_ms,
            phase,
            drain_defers_boot_resume,
            None,
        );
    }

    /// [`simulate_no_terminal_poll_ticks`] with the boot census latched, as
    /// `main.rs` reads it each tick ([`crate::session::restore_census::latched`]).
    fn simulate_no_terminal_poll_ticks_with_census(
        store: &SessionLifecycleStore,
        ticks: u32,
        boot_at_ms: Option<i64>,
        phase: BootRestorePhase,
        drain_defers_boot_resume: bool,
        census: Option<&crate::session::restore_census::BootCensus>,
    ) {
        let mut consecutive_no_match: HashMap<String, u32> = HashMap::new();
        for _ in 0..ticks {
            for rec in store.open_records() {
                let prior_no_match = consecutive_no_match
                    .get(&rec.claude_session_id)
                    .copied()
                    .unwrap_or(0);
                let held = boot_restore_hold(
                    rec.last_seen_at,
                    boot_at_ms,
                    phase,
                    drain_defers_boot_resume,
                    census.is_some_and(|c| c.awaits_restore(&rec)),
                )
                .hold;
                let action = hold_for_withheld_boot_restore(
                    classify(
                        None,
                        false,
                        0,
                        prior_no_match,
                        true,
                        rec.restore_pending_at.is_some(),
                        rec.confirmed_at.is_some(),
                        WorkerPlane::NotWorker,
                    ),
                    held,
                );
                if held && action == PollAction::Skip {
                    consecutive_no_match.remove(&rec.claude_session_id);
                }
                match action {
                    PollAction::NoMatchWait => {
                        consecutive_no_match
                            .insert(rec.claude_session_id.clone(), prior_no_match + 1);
                    }
                    PollAction::CloseNoTerminal => {
                        store.record_close(&rec.claude_session_id, "no-terminal");
                        consecutive_no_match.remove(&rec.claude_session_id);
                    }
                    PollAction::Skip => {}
                    other => panic!("no-match path produced {other:?}"),
                }
            }
        }
    }

    /// The 2026-10-01 registry shape: a confirmed crash cohort last seen at the
    /// crash, an old ghost, and (optionally) a session this boot has kept alive
    /// for hours — which is what drags the unpartitioned anchor forward.
    fn crash_cohort_store(
        dir: &Path,
        crash: i64,
        this_boot_live_seen_at: Option<i64>,
    ) -> SessionLifecycleStore {
        let path = dir.join("terminal-sessions.json");
        let confirmed = |mut r: TerminalSessionRecord| {
            r.confirmed_at = Some(r.opened_at);
            r
        };
        let mut recs = vec![
            confirmed(fixture_rec("victim-a", "open", crash, None, None)),
            confirmed(fixture_rec("victim-b", "open", crash - 40_000, None, None)),
            confirmed(fixture_rec(
                "ghost",
                "open",
                crash - 72 * 3_600_000,
                None,
                None,
            )),
        ];
        if let Some(seen) = this_boot_live_seen_at {
            recs.push(confirmed(fixture_rec(
                "this-boot-live",
                "open",
                seen,
                None,
                None,
            )));
        }
        write_fixture(&path, recs);
        SessionLifecycleStore::open(&path).unwrap()
    }

    /// `boot_at_ms: None` models the unpartitioned rule: every row reads as
    /// the prior life (the test-default boot line, `i64::MAX`), so the prior
    /// anchor is the max over every row.
    fn sorted_restorable(store: &SessionLifecycleStore, boot_at_ms: Option<i64>) -> Vec<String> {
        store.set_boot_ms_for_test(boot_at_ms.unwrap_or(i64::MAX));
        // A crash boot: the crashed process's marker never feeds the anchor.
        let mut ids: Vec<String> = store
            .restorable_records(None, false)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        ids.sort();
        ids
    }

    /// (a) Drained boot: the crash cohort survives far more than
    /// `NO_TERMINAL_ORPHAN_TICKS` poll ticks still `open` and still restorable
    /// — both before the frontend first asks (`NotYetRun` + gate deferring) and
    /// after the restore path recorded the deferral (`Withheld`).
    #[test]
    fn drained_boot_holds_crash_cohort_open_and_restorable() {
        for phase in [BootRestorePhase::NotYetRun, BootRestorePhase::Withheld] {
            let dir = tempdir().unwrap();
            let crash = 1_700_000_000_000_i64;
            let boot = crash + 30_000;
            let store = crash_cohort_store(dir.path(), crash, None);

            simulate_no_terminal_poll_ticks(
                &store,
                NO_TERMINAL_ORPHAN_TICKS * 10,
                Some(boot),
                phase,
                true,
            );

            for id in ["victim-a", "victim-b", "ghost"] {
                assert_eq!(
                    store.get(id).unwrap().state,
                    "open",
                    "{phase:?}: {id} must not be closed while its restore is withheld"
                );
            }
            assert_eq!(
                sorted_restorable(&store, Some(boot)),
                vec!["victim-a".to_string(), "victim-b".to_string()],
                "{phase:?}: the crash cohort is still restorable (the ghost never was)"
            );
        }
    }

    /// The pre-fix behaviour this replaces, pinned so the test above is not a
    /// coincidence: with no hold the same ticks close every victim
    /// `no-terminal`, and the restore set comes back empty.
    #[test]
    fn without_the_hold_a_drained_boot_strands_the_cohort() {
        let dir = tempdir().unwrap();
        let crash = 1_700_000_000_000_i64;
        let boot = crash + 30_000;
        let store = crash_cohort_store(dir.path(), crash, None);
        // `Ran` disables the hold; nothing restored them, so they are swept.
        simulate_no_terminal_poll_ticks(
            &store,
            NO_TERMINAL_ORPHAN_TICKS + 1,
            Some(boot),
            BootRestorePhase::Ran,
            true,
        );
        let victim = store.get("victim-a").unwrap();
        assert_eq!(victim.state, "closed");
        assert_eq!(victim.close_reason.as_deref(), Some("no-terminal"));
        assert!(sorted_restorable(&store, Some(boot)).is_empty());
    }

    /// (b) The drain lifts hours later, after this boot has kept a session
    /// alive the whole time: the restore set still contains the crash cohort
    /// (the boot-partitioned anchor), and once the restore marks them pending
    /// the resumed poll (`Ran`) leaves them alone while still retiring the
    /// genuine orphan it did not restore.
    #[test]
    fn after_the_drain_lifts_the_restore_set_contains_the_crash_cohort() {
        let dir = tempdir().unwrap();
        let crash = 1_700_000_000_000_i64;
        let boot = crash + 30_000;
        let lift = boot + 4 * 3_600_000; // a four-hour drain
        let store = crash_cohort_store(dir.path(), crash, None);

        // Hours of drained ticks.
        simulate_no_terminal_poll_ticks(&store, 300, Some(boot), BootRestorePhase::Withheld, true);

        // Meanwhile this boot kept a session alive the whole time. It is added
        // AFTER the simulated ticks because the simulator models every record
        // as matching no terminal — a live this-boot row would be (correctly,
        // see (c)) closed `no-terminal` by it, which is not this scenario.
        let path = dir.path().join("terminal-sessions.json");
        age_persisted_records(&store, &path, |m| {
            let mut live = fixture_rec("this-boot-live", "open", lift - 20_000, None, None);
            live.confirmed_at = Some(live.opened_at);
            m.insert(live.claude_session_id.clone(), live);
        });
        let store = SessionLifecycleStore::open(&path).unwrap();

        let restore_set = sorted_restorable(&store, Some(boot));
        assert_eq!(
            restore_set,
            vec![
                "this-boot-live".to_string(),
                "victim-a".to_string(),
                "victim-b".to_string(),
            ],
            "the crash cohort is judged against the PRIOR boot's anchor"
        );
        // Unpartitioned, the hours-later live row drags the anchor past the
        // cohort — the latent second strand this fix also closes.
        assert_eq!(
            sorted_restorable(&store, None),
            vec!["this-boot-live".to_string()],
        );

        // The frontend restores what it was handed.
        store.mark_restore_pending("victim-a", true);
        store.mark_restore_pending("victim-b", true);
        simulate_no_terminal_poll_ticks(
            &store,
            NO_TERMINAL_ORPHAN_TICKS + 2,
            Some(boot),
            BootRestorePhase::Ran,
            false,
        );
        assert_eq!(store.get("victim-a").unwrap().state, "open");
        assert_eq!(store.get("victim-b").unwrap().state, "open");
        let ghost = store.get("ghost").unwrap();
        assert_eq!(ghost.state, "closed", "normal orphan handling resumed");
        assert_eq!(ghost.close_reason.as_deref(), Some("no-terminal"));
    }

    /// (c) Genuine orphans still close when the restore is not being withheld:
    /// an undrained boot that has not run its restore yet, and a this-boot
    /// record even while the boot restore IS withheld.
    #[test]
    fn genuine_orphans_still_close_when_not_withheld() {
        let crash = 1_700_000_000_000_i64;
        let boot = crash + 30_000;

        // Not drained, restore not yet run: unchanged behaviour.
        let dir = tempdir().unwrap();
        let store = crash_cohort_store(dir.path(), crash, None);
        simulate_no_terminal_poll_ticks(
            &store,
            NO_TERMINAL_ORPHAN_TICKS + 1,
            Some(boot),
            BootRestorePhase::NotYetRun,
            false,
        );
        assert_eq!(store.get("ghost").unwrap().state, "closed");
        assert_eq!(store.get("victim-a").unwrap().state, "closed");

        // Withheld, but the record lived in THIS boot: judged normally.
        let dir = tempdir().unwrap();
        let store = crash_cohort_store(dir.path(), crash, Some(boot + 60_000));
        simulate_no_terminal_poll_ticks(
            &store,
            NO_TERMINAL_ORPHAN_TICKS + 1,
            Some(boot),
            BootRestorePhase::Withheld,
            true,
        );
        let live = store.get("this-boot-live").unwrap();
        assert_eq!(live.state, "closed");
        assert_eq!(live.close_reason.as_deref(), Some("no-terminal"));
        assert_eq!(store.get("victim-a").unwrap().state, "open");
    }

    #[test]
    fn withheld_boot_restore_candidate_truth_table() {
        let boot = Some(1_000);
        use BootRestorePhase::*;
        // Prior-boot record outside the boot-latched restorable set.
        assert!(withheld_boot_restore_candidate(
            999, boot, Withheld, false, false
        ));
        assert!(withheld_boot_restore_candidate(
            999, boot, Withheld, true, false
        ));
        assert!(withheld_boot_restore_candidate(
            999, boot, NotYetRun, true, false
        ));
        assert!(!withheld_boot_restore_candidate(
            999, boot, NotYetRun, false, false
        ));
        assert!(!withheld_boot_restore_candidate(
            999, boot, Ran, true, false
        ));
        // Plan 2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-
        // restore-set, Phase 4: a prior-boot row still awaiting the boot
        // restore that latched it is held in EVERY phase. The `Ran` row is the
        // unopened page: the restore ran for the page on screen, not for this
        // row's.
        assert!(withheld_boot_restore_candidate(999, boot, Ran, false, true));
        assert!(withheld_boot_restore_candidate(
            999, boot, NotYetRun, false, true
        ));
        // This-boot record: never held, awaiting or not.
        assert!(!withheld_boot_restore_candidate(
            1_000, boot, Withheld, true, false
        ));
        assert!(!withheld_boot_restore_candidate(
            1_000, boot, Ran, false, true
        ));
        // No boot instant: nothing is provably prior-boot.
        assert!(!withheld_boot_restore_candidate(
            999, None, Withheld, true, false
        ));
        assert!(!withheld_boot_restore_candidate(
            999, None, Ran, false, true
        ));
    }

    /// Plan 2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-
    /// restore-set, Phase 4: the boot-census arm widens the HOLD, never the
    /// MATCH. After the restore ran, a latched row whose own terminal id is
    /// stale still finds its live tab through the `(page_id, title,
    /// working_dir)` fallback, as it did before the hold existed. The
    /// drain/phase hold still narrows the match to the id.
    #[test]
    fn the_census_hold_never_narrows_the_live_terminal_match() {
        use BootRestorePhase::*;
        let boot = Some(1_000);

        let waiting = boot_restore_hold(999, boot, Ran, false, true);
        assert!(waiting.hold, "a latched prior-boot row is held after Ran");
        assert!(
            !waiting.id_match_only,
            "the census arm must not disable the triple fallback"
        );

        let withheld = boot_restore_hold(999, boot, Withheld, false, false);
        assert!(withheld.hold && withheld.id_match_only);

        let neither = boot_restore_hold(999, boot, Ran, false, false);
        assert!(!neither.hold && !neither.id_match_only);

        let triple = ("page-1", "claude", "D:/work");
        let live_tab = "live-tab";
        let by_id: HashMap<&str, &str> = HashMap::new();
        let by_triple: HashMap<(&str, &str, &str), &str> = HashMap::from([(triple, live_tab)]);
        assert_eq!(
            match_live_terminal(
                "stale-term",
                Some(triple),
                &by_id,
                &by_triple,
                waiting.id_match_only
            ),
            Some(live_tab),
            "a waiting row keeps its live tab"
        );
        assert_eq!(
            match_live_terminal(
                "stale-term",
                Some(triple),
                &by_id,
                &by_triple,
                withheld.id_match_only
            ),
            None,
            "a withheld row matches its own id only"
        );
    }

    /// Plan 2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-
    /// restore-set, Phase 4: the boot restore has RUN (for the page on
    /// screen), and the boot-latched cohort sits on a page never opened, so it
    /// matches no terminal. The poll must hold it `open` past the orphan
    /// debounce, while the ghost the latch left out (a genuine orphan) still
    /// closes `no-terminal`. Finishing a held row releases the hold.
    #[test]
    fn a_latched_row_on_an_unopened_page_is_not_swept_as_an_orphan() {
        let dir = tempdir().unwrap();
        let crash = 1_700_000_000_000_i64;
        let boot = crash + 30_000;
        let store = crash_cohort_store(dir.path(), crash, None);
        store.set_boot_ms_for_test(boot);
        // The census latches the restorable set, exactly as main.rs does at
        // boot (a crash boot: the crashed process's marker never anchors).
        #[derive(Debug)]
        struct NoTranscripts;
        impl TranscriptProbe for NoTranscripts {
            fn transcript_exists(&self, _id: &str, _wd: Option<&str>) -> bool {
                false
            }
        }
        let census = crate::session::restore_census::BootCensus {
            boot_at_ms: boot,
            expected: crate::session::restore_census::expected_rows(
                store.restorable_records(None, false),
                &NoTranscripts,
            ),
        };
        let latched: Vec<&str> = census
            .expected
            .iter()
            .map(|e| e.claude_session_id.as_str())
            .collect();
        assert_eq!(
            latched,
            vec!["victim-a", "victim-b"],
            "the ghost is not latched"
        );

        simulate_no_terminal_poll_ticks_with_census(
            &store,
            NO_TERMINAL_ORPHAN_TICKS + 2,
            Some(boot),
            BootRestorePhase::Ran,
            false,
            Some(&census),
        );
        assert_eq!(store.get("victim-a").unwrap().state, "open");
        assert_eq!(store.get("victim-b").unwrap().state, "open");
        let ghost = store.get("ghost").unwrap();
        assert_eq!(ghost.state, "closed", "a genuine orphan still closes");
        assert_eq!(ghost.close_reason.as_deref(), Some("no-terminal"));
        assert_eq!(
            sorted_restorable(&store, Some(boot)),
            vec!["victim-a".to_string(), "victim-b".to_string()],
            "the held cohort is still restorable when its page opens"
        );

        // The operator finishes one: it no longer awaits a restore, so the
        // ordinary orphan handling retires it.
        store
            .set_finished("victim-b", true, None)
            .expect("a known session");
        simulate_no_terminal_poll_ticks_with_census(
            &store,
            NO_TERMINAL_ORPHAN_TICKS + 2,
            Some(boot),
            BootRestorePhase::Ran,
            false,
            Some(&census),
        );
        assert_eq!(store.get("victim-a").unwrap().state, "open");
        assert_eq!(store.get("victim-b").unwrap().state, "closed");
    }

    /// Same plan, Phase 4: the hold survives a SECOND restart before the page
    /// opens. Process A held `held` unjudged on its last successful tick and
    /// served another session that died at A's end, so A's epoch and every
    /// anchor sit hours past `held`'s stamp. Boot B admits `held` by the
    /// carried hold, while an open row A did not hold, with the same old
    /// stamp, stays excluded. (Stamps are relative to now: the hold expires at
    /// the open-row prune age, measured against wall-clock now.)
    #[test]
    fn a_held_row_survives_a_second_restart_before_its_page_opens() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let hour = 3_600_000_i64;
        let now = Utc::now().timestamp_millis();
        let (stamp, boot_a, a_end, boot_b) =
            (now - 10 * hour, now - 9 * hour, now - 2 * hour, now - hour);
        write_fixture(
            &path,
            vec![
                fixture_rec("held", "open", stamp, None, None),
                fixture_rec("not-held", "open", stamp, None, None),
                fixture_rec("served", "closed", a_end, Some(a_end), Some("poll-dead")),
            ],
        );
        let epoch_path = dir
            .path()
            .join(crate::session::observation_epoch::EPOCH_FILE_NAME);
        assert!(ObservationEpoch::open(&epoch_path, boot_a).record_tick(
            true,
            a_end,
            &["held".to_string()]
        ));

        let store = SessionLifecycleStore::open(&path).unwrap();
        store.set_boot_ms_for_test(boot_b);
        store.attach_prior_teardown_complete(false);
        store.attach_observation_epoch(Arc::new(ObservationEpoch::open(&epoch_path, boot_b)));

        assert_eq!(
            restorable_ids(&store, None, false),
            vec!["held".to_string(), "served".to_string()],
            "the carried hold admits `held`; the unheld row of the same age stays out"
        );
    }

    /// Same plan, Phase 4: each release condition of the carried hold, alone.
    #[test]
    fn awaiting_prior_boot_restore_truth_table() {
        let hour = 3_600_000_i64;
        let (boot, now) = (100 * hour, 101 * hour);
        let held: HashSet<&str> = HashSet::from(["r"]);
        let row =
            |state: &str, last_seen_at: i64| fixture_rec("r", state, last_seen_at, None, None);

        assert!(awaiting_prior_boot_restore(
            &row("open", boot - hour),
            &held,
            boot,
            now
        ));
        // Not in the carried set.
        assert!(!awaiting_prior_boot_restore(
            &row("open", boot - hour),
            &HashSet::new(),
            boot,
            now
        ));
        // Re-stamped at or after this boot (a restore re-asserted it): judged
        // by recency again.
        assert!(!awaiting_prior_boot_restore(
            &row("open", boot),
            &held,
            boot,
            now
        ));
        // Exactly at the open-row prune age: still held; past it: not.
        assert!(awaiting_prior_boot_restore(
            &row("open", now - OPEN_STALE_MS),
            &held,
            boot,
            now
        ));
        assert!(!awaiting_prior_boot_restore(
            &row("open", now - OPEN_STALE_MS - 1),
            &held,
            boot,
            now
        ));
        // Closed or finished rows are never held.
        assert!(!awaiting_prior_boot_restore(
            &row("closed", boot - hour),
            &held,
            boot,
            now
        ));
        let mut finished = row("open", boot - hour);
        finished.finished_at = Some(boot - hour);
        assert!(!awaiting_prior_boot_restore(&finished, &held, boot, now));
    }

    /// Same plan, Phase 4 (pre-PR review rounds 3-4): the poll carries a held
    /// census row while its restore has not been attempted in this process,
    /// or was attempted at most `RESTORE_PENDING_TTL_MS` ago (a resume may
    /// still be verifying on a loaded box). Past the TTL (e.g. a failed resume
    /// whose tab the operator closed) it is not re-offered on every restart.
    #[test]
    fn carries_boot_restore_hold_only_until_this_boots_attempt_expires() {
        let boot = Some(1_000);
        let ttl = RESTORE_PENDING_TTL_MS;
        let now = 1_000 + 10 * ttl;
        let mut r = fixture_rec("r", "open", 999, None, None);
        assert!(carries_boot_restore_hold(&r, boot, true, now));
        assert!(
            !carries_boot_restore_hold(&r, boot, false, now),
            "not a census row"
        );
        r.restore_pending_at = Some(500);
        assert!(
            carries_boot_restore_hold(&r, boot, true, now),
            "a pending marker left by an earlier process still awaits THIS boot's restore"
        );
        r.restore_pending_at = Some(1_000);
        assert!(
            !carries_boot_restore_hold(&r, boot, true, now),
            "attempted this boot, past the TTL: a resume that did not verify"
        );
        assert!(
            carries_boot_restore_hold(&r, boot, true, 1_000 + ttl),
            "attempted this boot, still inside the TTL: may still be verifying"
        );
        assert!(
            !carries_boot_restore_hold(&r, boot, true, 1_000 + ttl + 1),
            "one millisecond past the TTL"
        );
        assert!(
            carries_boot_restore_hold(&r, None, true, now),
            "no boot instant: no attempt is provably this boot's"
        );
    }

    #[test]
    fn hold_rewrites_only_the_no_match_arms() {
        use PollAction::*;
        assert_eq!(hold_for_withheld_boot_restore(NoMatchWait, true), Skip);
        assert_eq!(hold_for_withheld_boot_restore(CloseNoTerminal, true), Skip);
        for a in [KeepAlive, NeedsConfirm, Close, CloseNeverStarted, Skip] {
            assert_eq!(hold_for_withheld_boot_restore(a, true), a);
        }
        for a in [NoMatchWait, CloseNoTerminal, KeepAlive, Close] {
            assert_eq!(hold_for_withheld_boot_restore(a, false), a);
        }
    }

    /// The latch is monotonic: a repeated deferral is idempotent, `Ran` is
    /// terminal, and a deferral after the restore ran does not re-arm the hold.
    /// The only test that touches the process-global latch.
    #[test]
    fn boot_restore_phase_latch_is_monotonic() {
        reset_boot_restore_phase_for_test();
        assert_eq!(boot_restore_phase(), BootRestorePhase::NotYetRun);
        note_boot_restore_withheld();
        note_boot_restore_withheld();
        assert_eq!(boot_restore_phase(), BootRestorePhase::Withheld);
        note_boot_restore_ran();
        assert_eq!(boot_restore_phase(), BootRestorePhase::Ran);
        note_boot_restore_withheld();
        assert_eq!(boot_restore_phase(), BootRestorePhase::Ran);
        reset_boot_restore_phase_for_test();
    }

    /// Clean boot: the shutdown marker (written before this boot) joins the
    /// PRIOR-boot anchor, so the cohort stays admitted however long this boot
    /// has kept another session alive; unpartitioned, that session drags the
    /// anchor past the cohort.
    #[test]
    fn clean_boot_partition_counts_the_marker_in_the_prior_anchor() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let shutdown = 1_700_000_000_000_i64;
        let boot = shutdown + 30_000;
        let later = boot + 3 * 3_600_000;
        let confirmed = |mut r: TerminalSessionRecord| {
            r.confirmed_at = Some(r.opened_at);
            r
        };
        write_fixture(
            &path,
            vec![
                confirmed(fixture_rec("prior", "open", shutdown - 120_000, None, None)),
                // 11 min before the marker: excluded ONLY because the marker
                // counts. Without it the prior anchor is `prior`'s own stamp
                // (9 min away) and this row would be admitted.
                confirmed(fixture_rec(
                    "stale-prior",
                    "open",
                    shutdown - 660_000,
                    None,
                    None,
                )),
                confirmed(fixture_rec("this-boot", "open", later, None, None)),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        let ids = |boot_at: Option<i64>| {
            store.set_boot_ms_for_test(boot_at.unwrap_or(i64::MAX));
            let mut v: Vec<String> = store
                .restorable_records(Some(shutdown), true)
                .into_iter()
                .map(|r| r.claude_session_id)
                .collect();
            v.sort();
            v
        };
        assert_eq!(
            ids(Some(boot)),
            vec!["prior".to_string(), "this-boot".to_string()]
        );
        assert_eq!(ids(None), vec!["this-boot".to_string()]);
    }

    /// Vet correction 1: only the boot restore's own read moves the latch, in
    /// either direction. A tree-reset report, worker-adoption probe or page
    /// reconcile read — deferred or not — leaves it untouched, so none of them
    /// can release the poll's hold before anything was restored.
    #[test]
    fn only_the_boot_restore_read_moves_the_latch() {
        for deferred in [true, false] {
            assert_eq!(
                boot_restore_latch_event(false, deferred),
                BootRestoreLatchEvent::Untouched,
                "a non-restore read (deferred={deferred}) must not move the latch"
            );
        }
        assert_eq!(
            boot_restore_latch_event(true, true),
            BootRestoreLatchEvent::Withheld
        );
        assert_eq!(
            boot_restore_latch_event(true, false),
            BootRestoreLatchEvent::Ran
        );
    }

    /// The hold's `drain_defers_boot_resume` input is `!drain_gate(BootResume)
    /// .allows()`. Pin that BOTH a drain and an UNKNOWN drain state defer the
    /// boot restore (so they hold), and that a clear/expired drain does not.
    #[test]
    fn boot_resume_gate_defers_on_drained_and_unknown_drain_state() {
        use crate::coord_drain_state::{gate_for_at, CoordDrainState, SpawnOrigin};
        let now = Utc::now();
        let defers = |st: CoordDrainState| !gate_for_at(&st, SpawnOrigin::BootResume, now).allows();
        assert!(defers(CoordDrainState::Drained {
            until: Some(now + chrono::Duration::hours(3)),
            reason: None,
        }));
        assert!(defers(CoordDrainState::Unknown {
            since: now,
            cause: "unreadable".to_string(),
        }));
        assert!(!defers(CoordDrainState::Clear));
        assert!(!defers(CoordDrainState::Drained {
            until: Some(now - chrono::Duration::minutes(1)),
            reason: None,
        }));
    }

    /// A held record gets the id match only: a this-boot terminal that merely
    /// shares its page/title/working dir must not be taken for it.
    #[test]
    fn held_record_ignores_the_triple_fallback_match() {
        let live = "live-terminal";
        let mut by_id: HashMap<&str, &str> = HashMap::new();
        by_id.insert("term-now", live);
        let mut by_triple: HashMap<(&str, &str, &str), &str> = HashMap::new();
        by_triple.insert(("default", "Claude 1", "/repo"), live);
        let triple = Some(("default", "Claude 1", "/repo"));

        assert_eq!(
            match_live_terminal("term-dead", triple, &by_id, &by_triple, false),
            Some("live-terminal"),
            "unheld: the fallback still applies"
        );
        assert_eq!(
            match_live_terminal("term-dead", triple, &by_id, &by_triple, true),
            None,
            "held: no fallback"
        );
        assert_eq!(
            match_live_terminal("term-now", triple, &by_id, &by_triple, true),
            Some("live-terminal"),
            "held: an exact id match still counts"
        );
    }

    /// A gone worker record's `CloseNoTerminal` is the same variant, so the hold
    /// keeps a prior-boot worker row open through the drain too — parity with
    /// an undrained boot, where the restore runs before the first poll tick.
    #[test]
    fn hold_covers_a_gone_prior_boot_worker_row() {
        let action = classify(None, false, 0, 0, true, false, true, WorkerPlane::Gone);
        assert_eq!(action, PollAction::CloseNoTerminal);
        assert_eq!(
            hold_for_withheld_boot_restore(action, true),
            PollAction::Skip
        );
    }

    /// This-boot CLOSES (the boot repair stamps `closed_at = now`, and any
    /// session that ends during the drain) do not move the prior-boot anchor.
    #[test]
    fn this_boot_closes_do_not_move_the_prior_boot_anchor() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let crash = 1_700_000_000_000_i64;
        let boot = crash + 30_000;
        let mut victim = fixture_rec("victim", "open", crash, None, None);
        victim.confirmed_at = Some(victim.opened_at);
        write_fixture(
            &path,
            vec![
                victim,
                fixture_rec(
                    "repaired",
                    "closed",
                    crash - 600_000,
                    Some(boot + 1_000),
                    Some("superseded-terminal-reuse"),
                ),
                fixture_rec(
                    "ended-during-drain",
                    "closed",
                    boot + 2 * 3_600_000,
                    Some(boot + 2 * 3_600_000),
                    Some("user-close"),
                ),
            ],
        );
        let store = SessionLifecycleStore::open(&path).unwrap();
        let later = boot + 3 * 3_600_000;
        assert_eq!(
            sorted_restorable(&store, Some(boot)),
            vec!["victim".to_string()]
        );
        assert!(sorted_restorable(&store, None).is_empty());
    }
}

/// Plan `2026-10-03-a-runner-crash-leaves-its-continuations-spawned-forever-…`
/// Phase 1 tests (a)–(e), (g) and the store half of (f).
#[cfg(test)]
mod gate_continuation_tests {
    use super::*;
    use tempfile::tempdir;

    const GATE: &str = "7252781b-c49c-4a83-bdc2-4fec9c3dcd91";
    const DEVICE: &str = "eb2155ed-1111-4222-8333-444455556666";

    /// A row exactly as a build predating the gate fields wrote it.
    const OLD_ROW: &str = r#"{
        "claudeSessionId": "44108327-98b7-4642-8f57-72e38fe8d723",
        "configDir": null,
        "workingDir": "/repo",
        "pageId": "default",
        "zoneIndex": 0,
        "title": "Continuation",
        "terminalId": "3f08601c-8fc8-4b1d-835d-c65bab42b85c",
        "openedAt": 1000,
        "lastSeenAt": 61000,
        "state": "open",
        "closedAt": null,
        "closeReason": null
    }"#;

    fn old_row() -> TerminalSessionRecord {
        serde_json::from_str(OLD_ROW).expect("old row deserializes")
    }

    fn gate_row(boot: i64) -> TerminalSessionRecord {
        TerminalSessionRecord {
            gate_id: Some(GATE.to_string()),
            gate_consuming_device_id: Some(DEVICE.to_string()),
            gate_bound_boot_ms: Some(boot),
            gate_dispatched_at: None,
            ..old_row()
        }
    }

    fn closed(mut rec: TerminalSessionRecord, reason: &str) -> TerminalSessionRecord {
        rec.state = "closed".to_string();
        rec.closed_at = Some(rec.last_seen_at);
        rec.close_reason = Some(reason.to_string());
        rec
    }

    fn store() -> (tempfile::TempDir, SessionLifecycleStore) {
        let dir = tempdir().unwrap();
        let s = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        (dir, s)
    }

    // (a)
    #[test]
    fn old_row_without_gate_fields_deserializes_to_none() {
        let rec = old_row();
        assert_eq!(rec.gate_id, None);
        assert_eq!(rec.gate_consuming_device_id, None);
        assert_eq!(rec.gate_bound_boot_ms, None);
        // And an absent field is not serialized, so the on-disk shape of a
        // non-gate record is unchanged.
        let json = serde_json::to_string(&rec).unwrap();
        assert!(!json.contains("gateId"), "{json}");
    }

    // (b)
    #[test]
    fn gate_fields_round_trip_and_survive_a_gateless_re_record() {
        let (dir, s) = store();
        s.record_open(gate_row(5_000));
        // The session-open hook / restore re-record: same csid, no gate.
        let mut again = old_row();
        again.terminal_id = "new-terminal".to_string();
        s.record_open(again);
        let got = s.get(&old_row().claude_session_id).unwrap();
        assert_eq!(got.gate_id.as_deref(), Some(GATE));
        assert_eq!(got.gate_consuming_device_id.as_deref(), Some(DEVICE));
        assert_eq!(got.gate_bound_boot_ms, Some(5_000));
        assert_eq!(got.terminal_id, "new-terminal");

        // Durable: a reopened store (a restart) still has all three.
        drop(s);
        let reopened =
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let got = reopened.get(&old_row().claude_session_id).unwrap();
        assert_eq!(got.gate_id.as_deref(), Some(GATE));
        assert_eq!(got.gate_consuming_device_id.as_deref(), Some(DEVICE));
        assert_eq!(got.gate_bound_boot_ms, Some(5_000));
    }

    /// The dispatch episode travels with the gate binding: it survives a
    /// gate-less re-record and a restart, a REBIND of the gate replaces it
    /// (even with `None`), and the runner-restart report carries it so coord's
    /// stale-episode guard can refuse a late report (post-merge follow-up to
    /// qontinui-runner#3548).
    #[test]
    fn gate_episode_is_sticky_with_the_binding_and_rides_the_restart_report() {
        const EPISODE: &str = "2026-12-01T10:00:00.123456Z";
        let (dir, s) = store();
        let csid = old_row().claude_session_id;
        s.record_open(TerminalSessionRecord {
            gate_dispatched_at: Some(EPISODE.to_string()),
            ..gate_row(5_000)
        });
        // Gate-less re-record (session-open hook / restore): kept.
        s.record_open(old_row());
        assert_eq!(
            s.get(&csid).unwrap().gate_dispatched_at.as_deref(),
            Some(EPISODE)
        );
        // Durable across a restart.
        drop(s);
        let s = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let got = s.get(&csid).unwrap();
        assert_eq!(got.gate_dispatched_at.as_deref(), Some(EPISODE));

        // The runner-restart report names it.
        let report = runner_restart_unreported_report(&closed(got, "no-terminal"), 10_000)
            .expect("must report");
        assert_eq!(report.dispatched_at.as_deref(), Some(EPISODE));

        // A rebind of the gate that knows no episode must NOT inherit the old
        // binding's: a stale episode would get a real report refused.
        s.record_open(gate_row(6_000));
        assert_eq!(s.get(&csid).unwrap().gate_dispatched_at, None);
    }

    /// A released gate identity takes its episode with it.
    #[test]
    fn release_gate_identity_drops_the_episode() {
        let (_dir, s) = store();
        let csid = old_row().claude_session_id;
        let boot = 10_000;
        s.record_open(TerminalSessionRecord {
            gate_dispatched_at: Some("e1".to_string()),
            ..gate_row(boot)
        });
        s.record_close(&csid, "no-terminal");
        assert!(s.release_gate_identity(&csid, boot));
        let got = s.get(&csid).unwrap();
        assert_eq!(got.gate_id, None);
        assert_eq!(got.gate_dispatched_at, None);
    }

    // (c)
    #[test]
    fn prior_generation_no_terminal_close_with_a_gate_reports_once() {
        let boot = 10_000;
        let rec = closed(gate_row(boot - 1), "no-terminal");
        let report = runner_restart_unreported_report(&rec, boot).expect("must report");
        assert_eq!(report.gate_id.to_string(), GATE);
        assert_eq!(report.consuming_device_id.to_string(), DEVICE);

        // Exactly once: the close observer fires only on a real open→closed
        // transition, so a second close of the same record never reaches it.
        // Wired the way main.rs wires it: a Weak to the store, read back by csid
        // after the close is persisted.
        let (_dir, s) = store();
        let fired = Arc::new(Mutex::new(Vec::<RunnerRestartUnreported>::new()));
        let s = Arc::new(s);
        {
            let fired = fired.clone();
            let weak = Arc::downgrade(&s);
            // The SAME function main.rs's close observer calls.
            s.attach_close_observer(move |csid| {
                if let Some(r) = runner_restart_report_on_close(&weak, csid, boot) {
                    fired.lock().unwrap().push(r);
                }
            });
        }
        s.record_open(gate_row(boot - 1));
        let csid = old_row().claude_session_id;
        s.record_close(&csid, "no-terminal");
        s.record_close(&csid, "no-terminal");
        assert_eq!(fired.lock().unwrap().len(), 1, "posted exactly once");
    }

    // (d)
    #[test]
    fn decision_refuses_every_wrong_arm() {
        let boot = 10_000;
        // This generation bound the gate (a fresh spawn, or a restore that
        // re-stamped it) — the in-process producers own its death.
        assert_eq!(
            runner_restart_unreported_report(&closed(gate_row(boot), "no-terminal"), boot),
            None
        );
        // A record restored THIS generation keeps its preserved `opened_at`
        // from before the crash; only the re-stamped boot instant says it is
        // ours, and the decision must key on that.
        let mut restored = gate_row(boot);
        restored.opened_at = 1;
        assert_eq!(
            runner_restart_unreported_report(&closed(restored, "no-terminal"), boot),
            None
        );
        // A restorable close.
        assert_eq!(
            runner_restart_unreported_report(&closed(gate_row(boot - 1), "poll-dead"), boot),
            None
        );
        // No gate at all.
        assert_eq!(
            runner_restart_unreported_report(&closed(old_row(), "no-terminal"), boot),
            None
        );
        // A work-unit DAG dispatch: `reportable_gate_id` is `None`, so the
        // spawn hint carries no gate identity and nothing is recorded.
        let mut unit = gate_row(boot - 1);
        unit.gate_id = None;
        unit.gate_consuming_device_id = None;
        assert_eq!(
            runner_restart_unreported_report(&closed(unit, "no-terminal"), boot),
            None
        );
        // Half an identity, or no generation stamp: UNKNOWN, never a post.
        let mut half = gate_row(boot - 1);
        half.gate_consuming_device_id = None;
        assert_eq!(
            runner_restart_unreported_report(&closed(half, "no-terminal"), boot),
            None
        );
        let mut unstamped = gate_row(boot - 1);
        unstamped.gate_bound_boot_ms = None;
        assert_eq!(
            runner_restart_unreported_report(&closed(unstamped, "no-terminal"), boot),
            None
        );
        // Still open.
        assert_eq!(
            runner_restart_unreported_report(&gate_row(boot - 1), boot),
            None
        );
    }

    // (e)
    #[test]
    fn detail_is_class_first_in_the_1902_grammar() {
        let rec = closed(gate_row(1), "never-started");
        let detail = runner_restart_unreported_report(&rec, 2).unwrap().detail;
        assert!(detail.starts_with("exit=crashed "), "{detail}");
        let keys: Vec<&str> = detail
            .split(' ')
            .map(|tok| tok.split_once('=').expect("every token is key=value").0)
            .collect();
        assert_eq!(
            keys,
            ["exit", "code", "after", "terminal", "reason", "close"],
            "{detail}"
        );
        assert_eq!(
            detail,
            "exit=crashed code=none after=60s terminal=3f08601c-8fc8-4b1d-835d-c65bab42b85c \
             reason=runner_restart close=never-started"
        );
    }

    // (f), store half: a restored record is re-stamped to this generation.
    #[test]
    fn adopt_restored_gate_restamps_once_and_only_for_a_prior_generation() {
        let (_dir, s) = store();
        let csid = old_row().claude_session_id;
        s.record_open(gate_row(100));
        // Not restored by this boot yet → not adopted.
        assert_eq!(s.adopt_restored_gate(&csid, 200), None);
        assert_eq!(s.get(&csid).unwrap().gate_bound_boot_ms, Some(100));
        // This boot's restore pass marks it.
        s.mark_restore_pending(&csid, true);
        let adopted = s
            .adopt_restored_gate(&csid, 200)
            .expect("prior generation adopts");
        assert_eq!(adopted.0, old_row().terminal_id);
        assert_eq!(adopted.1.to_string(), GATE);
        assert_eq!(adopted.2.map(|d| d.to_string()).as_deref(), Some(DEVICE));
        assert_eq!(s.get(&csid).unwrap().gate_bound_boot_ms, Some(200));
        // Idempotent: already this generation's.
        assert_eq!(s.adopt_restored_gate(&csid, 200), None);
        // No gate → nothing.
        let mut plain = old_row();
        plain.claude_session_id = "plain".to_string();
        s.record_open(plain);
        s.mark_restore_pending("plain", true);
        assert_eq!(s.adopt_restored_gate("plain", 200), None);
        // Closed → nothing.
        s.record_close(&csid, "no-terminal");
        assert_eq!(s.adopt_restored_gate(&csid, 300), None);
    }

    /// The resume door's reopen is not a continuation. `release_gate_identity`
    /// strips a closed record's gate only when its outcome is already owned.
    /// A reported prior-generation gate is dropped, so a gate-less reopen is
    /// not reported twice. An unreported one (`poll-dead`) is kept and is
    /// still reported by D2. An open record is never touched.
    #[test]
    fn release_gate_identity_drops_only_an_owned_gate() {
        let (_dir, s) = store();
        let csid = old_row().claude_session_id;
        // A prior-generation gate (bound at boot 100; this boot is 200).
        s.record_open(gate_row(100));
        s.mark_restore_pending(&csid, true);
        // Open: a live continuation keeps its gate.
        assert!(!s.release_gate_identity(&csid, 200));
        // Closed non-restorably: D2 reported it, so it is released.
        s.record_close(&csid, "no-terminal");
        assert!(runner_restart_unreported_report(&s.get(&csid).unwrap(), 200).is_some());
        assert!(s.release_gate_identity(&csid, 200));
        let after = s.get(&csid).unwrap();
        assert_eq!(after.gate_id, None);
        assert_eq!(after.gate_consuming_device_id, None);
        assert_eq!(after.gate_bound_boot_ms, None);
        assert!(!s.release_gate_identity(&csid, 200));
        assert!(!s.release_gate_identity("absent", 200));
        // The door's gate-less reopen. It sets no new restore marker, and
        // production's follow-on adoption step is skipped here because the
        // row's demoted `terminal-only` tier refuses it anyway. The sticky
        // merge no longer carries the gate in.
        s.record_open(old_row());
        assert_eq!(s.get(&csid).unwrap().state, "open");
        assert_eq!(s.get(&csid).unwrap().gate_id, None);
        // And its next non-restorable close reports nothing a second time.
        s.record_close(&csid, "no-terminal");
        assert!(runner_restart_unreported_report(&s.get(&csid).unwrap(), 200).is_none());

        // A prior-generation `poll-dead` gate is UNREPORTED: kept.
        let mut pd = gate_row(100);
        pd.claude_session_id = "pd".to_string();
        s.record_open(pd);
        s.record_close("pd", "poll-dead");
        assert!(!s.release_gate_identity("pd", 200));
        assert_eq!(s.get("pd").unwrap().gate_id.as_deref(), Some(GATE));
        // ...and after the door's gate-less reopen, D2 still reports it on the
        // next non-restorable close.
        let mut reopen = old_row();
        reopen.claude_session_id = "pd".to_string();
        s.record_open(reopen);
        assert_eq!(s.get("pd").unwrap().gate_id.as_deref(), Some(GATE));
        s.record_close("pd", "no-terminal");
        assert!(runner_restart_unreported_report(&s.get("pd").unwrap(), 200).is_some());

        // A gate bound by THIS process is owned by its exit hook: released
        // whatever the close reason.
        let mut own = gate_row(200);
        own.claude_session_id = "own".to_string();
        s.record_open(own);
        s.record_close("own", "poll-dead");
        assert!(s.release_gate_identity("own", 200));
        assert_eq!(s.get("own").unwrap().gate_id, None);

        // A missing boot stamp is UNKNOWN: kept.
        let mut unstamped = gate_row(100);
        unstamped.claude_session_id = "unstamped".to_string();
        unstamped.gate_bound_boot_ms = None;
        s.record_open(unstamped);
        s.record_close("unstamped", "no-terminal");
        assert!(!s.release_gate_identity("unstamped", 200));
    }

    /// Review of the rebase, item 2: a terminal-only restore of a gate record
    /// (stamped the way `terminal_session_rebind_terminal` stamps it) is never
    /// adopted, so its later `terminal-only-idle` close still reports through
    /// D2 as the prior generation's.
    #[test]
    fn a_terminal_only_restore_is_not_adopted_and_still_reports() {
        let (_dir, s) = store();
        let csid = old_row().claude_session_id;
        s.record_open(gate_row(100));
        s.mark_restored_from_boot(&csid, RESTORE_TIER_TERMINAL_ONLY);
        assert_eq!(s.adopt_restored_gate(&csid, 200), None);
        assert_eq!(s.get(&csid).unwrap().gate_bound_boot_ms, Some(100));
        s.record_close(&csid, "terminal-only-idle");
        let rec = s.get(&csid).unwrap();
        assert!(runner_restart_unreported_report(&rec, 200).is_some());
    }

    /// The real resume sequence: `mark_restore_pending` stamps `failed` before
    /// the resume is typed, and the adoption doors fire before any verified
    /// handshake promotes it — so `failed` must still adopt.
    #[test]
    fn a_pending_resume_tier_failed_still_adopts() {
        let (_dir, s) = store();
        let csid = old_row().claude_session_id;
        s.record_open(gate_row(100));
        s.mark_restore_pending(&csid, true);
        assert_eq!(
            s.get(&csid).unwrap().restore_tier.as_deref(),
            Some(RESTORE_TIER_FAILED)
        );
        assert!(s.adopt_restored_gate(&csid, 200).is_some());
    }

    // (g)
    #[test]
    fn non_restorable_close_reasons_exclude_poll_dead() {
        assert_eq!(
            NON_RESTORABLE_CLOSE_REASONS,
            &["no-terminal", "never-started", "terminal-only-idle"]
        );
        // Every reason the dead-shell mapping can produce that the restore
        // pass will NOT pick up must be reportable, or a prior-generation
        // continuation closed under it stays `spawned` forever.
        assert!(
            NON_RESTORABLE_CLOSE_REASONS.contains(&close_reason_for_dead_shell(Some(
                RESTORE_TIER_TERMINAL_ONLY
            )))
        );
        assert!(!NON_RESTORABLE_CLOSE_REASONS.contains(&"poll-dead"));
        assert!(!NON_RESTORABLE_CLOSE_REASONS.contains(&"pty-exit"));
    }
}

#[cfg(test)]
#[path = "session_lifecycle_store_sync_zone_tests.rs"]
mod sync_zone_tests;

#[cfg(test)]
mod claude_chosen_name_source_tests {
    use super::is_claude_chosen_name_source;

    /// Claude's own naming is `derived` (cwd) or `auto` (AI title); a `/rename`
    /// (`user`, or the old CLI's absent key) and anything unrecognized is not.
    #[test]
    fn derived_and_auto_are_claude_chosen_and_nothing_else_is() {
        for (raw, claude) in [
            (Some("derived"), true),
            (Some("auto"), true),
            (Some(" auto "), true),
            (Some("user"), false),
            (Some("operator"), false),
            (Some("something-new"), false),
            (Some(""), false),
            (None, false),
        ] {
            assert_eq!(is_claude_chosen_name_source(raw), claude, "{raw:?}");
        }
    }
}
