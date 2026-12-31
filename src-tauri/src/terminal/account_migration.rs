//! Automatic cross-account migration of token-exhausted Claude terminal
//! sessions.
//!
//! ## Problem
//!
//! A long-running interactive Claude session pins the account it was launched
//! under (`CLAUDE_CONFIG_DIR`). When that account runs out of tokens the CLI
//! prints a usage-limit message and the session is stranded — the operator
//! has to manually re-open it under another account (the `/resume-foreign`
//! slash-command flow) even when a sibling account still has capacity —
//! capacity that expires at that account's own reset if nothing spends it.
//!
//! ## Flow
//!
//! 1. **Hint** — the usage-limit grid scan ([`super::usage_limit`]) sees one
//!    of the session's profile phrases on the rendered screen and reports a
//!    `quota_exhausted` hint to `session::failure_recovery`, whose recovery
//!    table routes that kind's `migrate_account` policy here, to
//!    [`handle_usage_limit_hint`] (debounced per terminal). The returned
//!    [`HintOutcome`] is what turns the failure's `Hint` into `Confirmed`, or
//!    clears it.
//! 2. **Confirm** — re-probe every configured account
//!    (`refresh_account_usage_snapshot`) and require the *probe* to agree the
//!    session's account is exhausted. Conversation text that merely quotes a
//!    limit message never migrates anything.
//!
//!    The session's transcript is read too ([`super::limit_stop`]): a session
//!    that STOPPED at a limit whose account has since reset is continued in
//!    place rather than skipped as echoed text, and a stop that can neither
//!    continue nor migrate yet is parked until its reset
//!    ([`super::limit_reset::decide`], plan 2026-11-05 Phase 2). Only the
//!    migration below is gated by `auto_migrate_on_token_exhaustion` and the
//!    two-account check; the continue has its own switch,
//!    `claude_cli.auto_continue_after_limit_reset`.
//! 3. **Pick target** — a non-exhausted, credential-valid, non-cooled account,
//!    chosen by the selection mode's handoff strategy (`pick_migration_target`;
//!    `WeightedRandom`, the default, and `AlternatingHandoff` are described in
//!    `ai_provider::account_usage`). Every other mode, and the fallback when no
//!    account is under pace, takes the account whose spare weekly capacity is
//!    closest to expiring (the same `ai_provider::config::cmp_rank` key
//!    the spawn-time picker uses: `exhausted` dominates, then the pace tier,
//!    then, among accounts under their projected pace, the HIGHEST
//!    `expected_utilization` — the window furthest along — because unused
//!    weekly capacity expires at the reset and does not roll over. A roster
//!    with no under-pace account falls back to the RATIO
//!    `utilization / expected_utilization` ascending, not the difference,
//!    which is not comparable across accounts at different points in their
//!    windows).
//! 4. **Migrate** — copy the session transcript
//!    (`<src>/projects/<slug>/<sid>.jsonl` → same slug under the target dir;
//!    the source file is never touched; a target copy that diverged from it is
//!    renamed aside to `<sid>.jsonl.diverged-<unix_ms>`, never deleted, so the
//!    live conversation is what resumes) and, best-effort, its sibling
//!    directory `<sid>/` (subagent transcripts — without it no subagent spawned
//!    before the migration can be resumed; a diverged one is renamed aside the
//!    same way), respawn
//!    `claude --permission-mode bypassPermissions --resume <sid>` in a fresh
//!    PTY pinned to the target account, on the same grid page/zone, PROVE the
//!    resumed CLI alive ([`super::respawn_liveness`]: running and painting),
//!    and only THEN close the old pane. The respawn re-keys the session's
//!    lifecycle row onto the new PTY; the old pane's exit is answered as
//!    `TerminalSuperseded` and closes nothing. A failed respawn leaves the
//!    old pane in place; a respawn that dies is retried and then rolled back
//!    onto the old pane; one that runs but never paints is rolled back onto
//!    the old pane while that pane still runs, unless its subtree is READ to
//!    hold no CLI (a bare shell) — then the new pane keeps the row.
//!
//! Guards: per-session migration cap (no ping-pong when every account is
//! dry), one mover per session ([`begin_migration`], which claims the
//! session in the ONE shared in-flight registry,
//! [`crate::session::in_flight`] — so a resume-door call or a respawn
//! receiver for the same session is refused too, and the lifecycle poll holds
//! its row — and also refuses a session that already moved or is closed),
//! settings kill-switch
//! (`claude_cli.auto_migrate_on_token_exhaustion`), and no migration with fewer
//! than two configured accounts. A refusal by [`begin_migration`] is not a
//! failure: the automatic path logs it, reports nothing to the UI and gives
//! back the cap slot it took ([`settle_hint_migration`]). The manual Tauri
//! command (`terminal_migrate_session_account`) reuses step 4 directly — an
//! operator click is its own confirmation.
//!
//! The in-flight guard covers the migration itself — carry, trust, respawn,
//! the liveness proof and its retries or rollback, close — and, when
//! `auto_continue_after_migration` is on, the detached follow-up that types
//! the continue nudge and the transcript catch-up ([`followup`]), to which a
//! proven migration hands it: anything typing into the resumed pane meanwhile
//! would put a second prompt in it. It does NOT cover the detached step-4b
//! delta sync ([`crate::terminal::session_carry::spawn_delta_sync_after_exit`])
//! as such: the follow-up waits for the sync only up to `NUDGE_SYNC_WAIT`,
//! and with auto-continue off nothing holds the guard past the close. A fast
//! second hop is legitimate (the target account can run dry too); it waits
//! for the follow-up, whose catch-up is skipped after a stalled nudge so that
//! wait stays short. Nor does the sync need the guard for safety: it writes
//! only a destination file still
//! exactly as its own carry left it, so it backs off anything the resumed
//! pane has touched. (A second hop's carry never writes the first sync's
//! destination — it reads it as its own source.)
//!
//! What the sync does NOT give is convergence across a fast second hop.
//! Nothing orders the first hop's sync (A→B) against the second hop's carry
//! and sync (B→C). The first sync's late writes reach C only if they land in
//! B before the second hop's carry or sync walks B; otherwise they stay on B —
//! not lost, just not forwarded — and a later migration or respawn picks them
//! up from there.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use serde_json::json;
use tauri::Emitter;
use tracing::{info, warn};

use crate::session::session_lifecycle_store::TerminalSessionRecord;
use crate::terminal::graceful_exit::ProcIdentity;
use crate::terminal::migration_identity::{
    migration_verdict, resolve_migration_identity, roster_spelling, same_config_dir,
    MigrationTrigger, MigrationVerdict,
};
use crate::terminal::session_carry::{
    copy_transcript, CarriedSubagent, DeltaSyncOutcome, TranscriptCopy,
};

mod followup;

/// Max migrations per Claude session within [`MIGRATION_CAP_WINDOW_MS`].
/// A second hop is legitimate (the target can run dry too); an unbounded
/// chain means every account is exhausted and migrating is pure churn.
pub(crate) const MIGRATION_CAP: usize = 3;
const MIGRATION_CAP_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

// Cooldown stamped on the exhausted source account so spawn-time selection
// (`pick_best_account` / `rotate_account_on_rate_limit`) stays off it, when
// the probe names no reset. The ONE shared floor, owned by `ai_provider`.
use crate::ai_provider::limit_hit::EXHAUSTED_ACCOUNT_COOLDOWN;

/// Per-session migration timestamps (unix millis), for the cap.
static MIGRATION_HISTORY: Mutex<Option<HashMap<String, Vec<i64>>>> = Mutex::new(None);

/// Record-and-check the migration cap for a session. Returns `false` when
/// the cap is exhausted (caller must not migrate).
pub(crate) fn migration_cap_permits(claude_session_id: &str, now_ms: i64) -> bool {
    let Ok(mut hist) = MIGRATION_HISTORY.lock() else {
        return false;
    };
    let map = hist.get_or_insert_with(HashMap::new);
    let entry = map.entry(claude_session_id.to_string()).or_default();
    entry.retain(|t| now_ms - *t <= MIGRATION_CAP_WINDOW_MS);
    if entry.len() >= MIGRATION_CAP {
        return false;
    }
    entry.push(now_ms);
    true
}

/// How many more migrations the cap admits for `claude_session_id` at
/// `now_ms`, without taking one.
pub(crate) fn migration_cap_left(claude_session_id: &str, now_ms: i64) -> usize {
    let hist = MIGRATION_HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let used = hist
        .as_ref()
        .and_then(|m| m.get(claude_session_id))
        .map_or(0, |e| {
            e.iter()
                .filter(|t| now_ms - **t <= MIGRATION_CAP_WINDOW_MS)
                .count()
        });
    MIGRATION_CAP.saturating_sub(used)
}

/// Why a cap slot is given back ([`refund_migration_cap`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapRefund {
    /// No respawn ran to a verdict: [`begin_migration`] (or a later re-check)
    /// refused it, the old pane closed before anything was spawned, a hint
    /// found no target, or a [`CapSlot`] was dropped before its respawn. Also
    /// the user closing the OLD pane once a pane HAD been spawned
    /// (`OldPaneClosed { attempts >= 1 }`, settled as a refusal): that close
    /// ends the session, so nothing is left to re-trigger a hint and the
    /// refund cannot feed a loop. Always refunded, unbounded.
    NeverStarted,
    /// A respawn ran but its CLI never launched (plan
    /// `2026-11-10-migration-holds-for-missing-claude-cli` D4): the CLI hold
    /// ran out, or every attempt was a launch failure. Bounded: at most
    /// [`MIGRATION_CAP`] such refunds per session per window, so a refund can
    /// never feed an unbounded respawn loop, whatever re-triggers the hint.
    NeverLaunched,
}

/// Per-session stamps of the [`CapRefund::NeverLaunched`] refunds given, for
/// their bound.
static LAUNCH_REFUND_HISTORY: Mutex<Option<HashMap<String, Vec<i64>>>> = Mutex::new(None);

/// Give back one cap slot [`migration_cap_permits`] took at `stamp` — the ONE
/// refund helper for every taker of the cap (the automatic migration, the
/// resume door, the respawn receiver). Removes exactly one entry with that
/// stamp under the history lock, so two hints that took slots in the same
/// millisecond still leave the count right; a stamp already aged out of the
/// window is a no-op. A [`CapRefund::NeverLaunched`] refund is refused once
/// the session has had [`MIGRATION_CAP`] of them within a window of `stamp`.
/// Returns whether a slot was given back.
pub(crate) fn refund_migration_cap(claude_session_id: &str, stamp: i64, why: CapRefund) -> bool {
    if why == CapRefund::NeverStarted {
        return remove_cap_stamp(claude_session_id, stamp);
    }
    let mut refunds = LAUNCH_REFUND_HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let map = refunds.get_or_insert_with(HashMap::new);
    // Prune every session's refunds older than the window before this one,
    // and drop the keys left empty, so the map stays bounded. Only OLDER
    // entries go: a stamp is when its slot was TAKEN (not when it is refunded,
    // which can be up to a migration's length later), so stamps arrive only
    // roughly in order, and a refund stamped later than this one (another
    // taker's) is never pruned by it.
    map.retain(|_, given| {
        given.retain(|t| *t >= stamp - MIGRATION_CAP_WINDOW_MS);
        !given.is_empty()
    });
    let given_so_far = map.get(claude_session_id).map_or(0, Vec::len);
    if given_so_far >= MIGRATION_CAP {
        warn!(
            session = %claude_session_id,
            refunds = given_so_far,
            "migration cap: launch-failure refund bound reached — this slot stays consumed"
        );
        return false;
    }
    let removed = remove_cap_stamp(claude_session_id, stamp);
    if removed {
        map.entry(claude_session_id.to_string())
            .or_default()
            .push(stamp);
    }
    removed
}

/// Remove exactly one `stamp` from the session's cap history. `true` when one
/// was there.
fn remove_cap_stamp(claude_session_id: &str, stamp: i64) -> bool {
    let mut hist = MIGRATION_HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    hist.as_mut()
        .and_then(|m| m.get_mut(claude_session_id))
        .and_then(|entry| {
            let i = entry.iter().position(|t| *t == stamp)?;
            entry.remove(i);
            Some(())
        })
        .is_some()
}

/// A cap slot taken at `stamp` that has not yet reached its respawn. Dropped
/// before [`Self::launch`] — an early return between taking the slot and the
/// respawn (no target, no app handle, …) — it gives the slot back
/// ([`CapRefund::NeverStarted`]): no respawn ran. Every taker calls
/// [`Self::launch`] BEFORE it awaits the respawn, so a respawn cancelled or
/// panicking after a CLI may have launched never refunds an unbounded slot;
/// from then on the respawn's own settle decides
/// ([`refund_cap_if_never_launched`], or the automatic path's
/// [`CapRefund::NeverLaunched`] arm).
#[must_use = "a cap slot not launched is refunded on drop"]
pub(crate) struct CapSlot {
    claude_session_id: String,
    stamp: i64,
    armed: bool,
}

impl CapSlot {
    pub(crate) fn new(claude_session_id: &str, stamp: i64) -> Self {
        Self {
            claude_session_id: claude_session_id.to_string(),
            stamp,
            armed: true,
        }
    }

    /// The respawn is about to run: the slot is no longer refunded on drop.
    pub(crate) fn launch(mut self) -> i64 {
        self.armed = false;
        self.stamp
    }
}

impl Drop for CapSlot {
    fn drop(&mut self) {
        if self.armed {
            info!(
                session = %self.claude_session_id,
                "migration cap: the respawn never started — the slot is given back"
            );
            refund_migration_cap(&self.claude_session_id, self.stamp, CapRefund::NeverStarted);
        }
    }
}

/// The resume door's and the respawn receiver's refund: the slot they took at
/// `stamp` goes back when the respawn never launched a CLI
/// ([`super::respawn_launch::outcome_never_launched`]). Returns whether it did.
pub(crate) fn refund_cap_if_never_launched(
    claude_session_id: &str,
    stamp: i64,
    outcome: &super::respawn_liveness::RespawnOutcome,
) -> bool {
    super::respawn_launch::outcome_never_launched(outcome)
        && refund_migration_cap(claude_session_id, stamp, CapRefund::NeverLaunched)
}

/// Why [`migrate_session_off_runtime`] did not migrate.
#[derive(Debug)]
pub(crate) enum MigrateError {
    /// [`begin_migration`] refused before anything was read or written: the
    /// session is already migrating, has already moved, is closed, or is gone. Nothing
    /// failed and nothing changed. Also the re-check just before the respawn
    /// ([`still_migratable`]): the session closed or moved while the carry
    /// ran, so nothing was respawned and the old pane was not touched; the
    /// carried files stay at the destination, which a carry never makes worse.
    /// And the old pane closed or gone once the respawn has begun
    /// ([`super::respawn_liveness::RespawnOutcome::OldPaneClosed`]): before the
    /// first spawn nothing was spawned; closed by the user mid-proof, the pane
    /// under proof was closed with the session, as the user asked.
    Refused(MigrationRefusal),
    /// The migration ran and did not move the session: a step before the
    /// respawn failed — the old pane is untouched, still at its usage-limit
    /// prompt (a failed FIRST spawn is [`Self::SpawnFailed`]).
    Failed(String),
    /// The user closed the resumed pane while it was being proven: nothing was
    /// retried, and the session is back on the old pane when that still runs,
    /// else the close ended it. Its stop is not parked: a re-entry would open
    /// the pane the user just closed again.
    ClosedByUser,
    /// The FIRST spawn failed with the CLI judged launchable (on the look
    /// before the spawn, and on the look after it unless the spawn cap was
    /// reached): nothing was
    /// spawned, the old pane is untouched. No CLI launched, so the cap slot is
    /// given back (bounded, [`CapRefund::NeverLaunched`]).
    SpawnFailed(String),
    /// The CLI hold ran to its ceiling with no stably launchable `claude`
    /// ([`super::cli_availability`]): nothing was spawned, and the session
    /// stays on the old pane.
    CliUnavailable {
        waited: std::time::Duration,
        kind: super::cli_availability::LastSeen,
    },
    /// Every respawn attempt exited before painting. With the old pane still
    /// running, rolled back: the row, its account and the continuation are on
    /// the old pane again, and the old pane is open. With the old pane gone
    /// mid-proof, the session ended with its last pane.
    RespawnDied {
        exit_code: Option<i32>,
        attempts: usize,
        /// The last retry's spawn error, when a retry could not even spawn.
        retry_spawn_error: Option<String>,
        /// Every attempt was a launch failure ([`super::respawn_launch`]).
        all_launch_failures: bool,
    },
    /// The resumed child runs but never painted by the deadline. With the old
    /// pane still running (its CLI seen, or its subtree unreadable) the
    /// migration was ROLLED BACK onto it (the unproven pane closed); with the
    /// old pane gone, or read to be a shell whose CLI exited, the new pane
    /// keeps the row.
    Unconfirmed {
        new_terminal_id: String,
        rolled_back: bool,
    },
}

/// What [`MigrateError::ClosedByUser`] says.
const CLOSED_BY_USER_DETAIL: &str = "closed_by_user: the user closed the resumed pane mid-migration — nothing retried; the session is back on the old pane if that pane still runs, otherwise the close ended it";

impl MigrateError {
    /// Whether the session ended up on the destination account in spite of the
    /// error: only an unconfirmed migration whose old pane was gone (or read to
    /// host no CLI), where the new pane keeps the row. Every other arm leaves
    /// the session on the source account.
    pub(crate) fn reached_destination(&self) -> bool {
        matches!(
            self,
            Self::Unconfirmed {
                rolled_back: false,
                ..
            }
        )
    }

    /// Whether the migration already emitted its own
    /// `session-account-migration-skipped`: the died / unconfirmed arms
    /// changed panes and report themselves, so a caller must not report them
    /// a second time.
    pub(crate) fn reported_itself(&self) -> bool {
        matches!(self, Self::RespawnDied { .. } | Self::Unconfirmed { .. })
    }

    /// Whether this failure gives the cap slot back as
    /// [`CapRefund::NeverLaunched`]: the CLI never launched — the hold ran out,
    /// or every respawn attempt was a launch failure. (A refusal refunds as
    /// [`CapRefund::NeverStarted`].)
    pub(crate) fn returns_cap_slot(&self) -> bool {
        matches!(
            self,
            Self::CliUnavailable { .. }
                | Self::SpawnFailed(_)
                | Self::RespawnDied {
                    all_launch_failures: true,
                    ..
                }
        )
    }

    /// `claude_cli_unavailable:<kind> after <n>s — the session stays on the
    /// old pane`.
    fn cli_unavailable_detail(
        waited: std::time::Duration,
        kind: super::cli_availability::LastSeen,
    ) -> String {
        format!(
            "{} — the session stays on the old pane",
            super::cli_availability::CliUnavailable {
                waited,
                last_seen: kind,
            }
        )
    }

    /// The `session-account-migration-skipped` reason for this outcome.
    pub(crate) fn skip_reason(&self) -> String {
        match self {
            Self::Refused(refusal) => refusal.to_string(),
            Self::Failed(e) | Self::SpawnFailed(e) => format!("migration-failed: {e}"),
            Self::ClosedByUser => format!("migration-failed: {CLOSED_BY_USER_DETAIL}"),
            Self::CliUnavailable { waited, kind } => {
                format!(
                    "migration-failed: {}",
                    Self::cli_unavailable_detail(*waited, *kind)
                )
            }
            Self::RespawnDied {
                exit_code,
                attempts,
                retry_spawn_error,
                ..
            } => super::respawn_liveness::RespawnOutcome::died_detail(
                *exit_code,
                *attempts,
                retry_spawn_error.as_deref(),
            ),
            Self::Unconfirmed { .. } => "migration-unconfirmed".to_string(),
        }
    }
}

impl From<String> for MigrateError {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

impl From<&str> for MigrateError {
    fn from(e: &str) -> Self {
        Self::Failed(e.to_string())
    }
}

impl std::fmt::Display for MigrateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Failed(e) | Self::SpawnFailed(e) => f.write_str(e),
            Self::ClosedByUser => f.write_str(CLOSED_BY_USER_DETAIL),
            Self::CliUnavailable { waited, kind } => {
                f.write_str(&Self::cli_unavailable_detail(*waited, *kind))
            }
            Self::RespawnDied {
                exit_code,
                attempts,
                retry_spawn_error,
                ..
            } => f.write_str(&super::respawn_liveness::RespawnOutcome::died_detail(
                *exit_code,
                *attempts,
                retry_spawn_error.as_deref(),
            )),
            Self::Unconfirmed {
                new_terminal_id,
                rolled_back: true,
            } => write!(
                f,
                "migration-unconfirmed: the resumed pane {new_terminal_id} never painted its \
                 prompt — rolled back onto the old pane, which still runs"
            ),
            Self::Unconfirmed {
                new_terminal_id,
                rolled_back: false,
            } => write!(
                f,
                "migration-unconfirmed: the resumed pane {new_terminal_id} is running but never \
                 painted its prompt — kept, the old pane no longer hosting a CLI"
            ),
        }
    }
}

/// The label this module claims a session under in the shared in-flight
/// registry ([`crate::session::in_flight`]).
const IN_FLIGHT_HOLDER: &str = "account-migration";

/// Why [`begin_migration`] refused to start a migration. `Display` is the
/// error string the manual Tauri command returns to the UI; the automatic
/// path only logs it ([`settle_hint_migration`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MigrationRefusal {
    /// Another mover of the same session is still running: another migration,
    /// the resume door or the respawn receiver (`holder` names which).
    InFlight {
        session: String,
        holder: &'static str,
    },
    /// The session no longer runs where the caller saw it: its record now
    /// names another account (`to` = that config dir) or another terminal.
    AlreadyMoved { to: String },
    /// The session's lifecycle record is gone.
    Unknown { session: String },
    /// The session's lifecycle record is closed: there is no pane to migrate.
    Closed { session: String },
    /// The pane's `claude` is not the one the identity proof saw: re-read
    /// under the guard, its anchor names another process (`was` → `now`,
    /// pids) — a `claude` relaunched in the pane between the proof and the
    /// guard. Its session is unproven, and the delta sync would wait on a pid
    /// that is already gone ([`settle_old_writer`]).
    WriterChanged { session: String, was: u32, now: u32 },
}

impl std::fmt::Display for MigrationRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InFlight { session, holder } => {
                write!(
                    f,
                    "migration already in flight for {session} (held by {holder})"
                )
            }
            Self::AlreadyMoved { to } => write!(f, "session already moved to {to}"),
            Self::Unknown { session } => {
                write!(f, "session {session} is no longer in the lifecycle store")
            }
            Self::Closed { session } => {
                write!(
                    f,
                    "session {session} is closed — there is no pane to migrate"
                )
            }
            Self::WriterChanged { session, was, now } => write!(
                f,
                "session {session}'s pane runs another claude (pid {was} → {now}) than the one \
                 its identity was proven for — not migrated; retry to re-resolve it"
            ),
        }
    }
}

/// Holds one session's slot in the shared in-flight registry
/// ([`crate::session::in_flight::SessionInFlight`]); dropping it — on return,
/// on `?`, while unwinding from a panic, or with a cancelled future — releases
/// the slot.
#[derive(Debug)]
pub(crate) struct MigrationInFlight {
    _claim: crate::session::in_flight::SessionInFlight,
}

/// Take `claude_session_id`'s in-flight slot, or refuse when another mover of
/// the same session (a migration, the resume door, the respawn receiver)
/// holds it.
fn claim_migration_slot(claude_session_id: &str) -> Result<MigrationInFlight, MigrationRefusal> {
    crate::session::in_flight::SessionInFlight::claim(claude_session_id, IN_FLIGHT_HOLDER)
        .map(|claim| MigrationInFlight { _claim: claim })
        .map_err(|holder| MigrationRefusal::InFlight {
            session: claude_session_id.to_string(),
            holder,
        })
}

/// Serialise migrations per session, then re-check the caller's view.
///
/// Nothing else orders two migrations of one session: the usage-limit hint is
/// debounced per terminal only, the manual Tauri command has no debounce at
/// all, and [`migration_cap_permits`] allows [`MIGRATION_CAP`]. Run
/// concurrently, the second one's carry could find the live transcript the
/// first one's resumed pane is writing, read it as a diverged fork, move it
/// aside and copy a stale source over it. So: take the session's in-flight
/// slot (a second concurrent request is refused with
/// [`MigrationRefusal::InFlight`]), and, under it, re-read the session's
/// record (`current_record`) and refuse unless it is still open
/// ([`MigrationRefusal::Closed`] — `current_record` answers closed rows too,
/// and a closed session has no pane to migrate) and still runs under the
/// account the caller started from, in the caller's terminal
/// ([`MigrationRefusal::AlreadyMoved`]) — a migration that finished while this
/// one waited to be scheduled has already moved it.
///
/// "The account the caller started from" is EITHER the caller's own snapshot
/// of the record (`caller_record.config_dir`) OR `src`: `src` is resolved from
/// the provider's live registry ([`resolve_migration_subject`]), and may spell
/// the same account differently from the record or name the account the
/// process really runs under while the record is stale — neither is a move;
/// and a record corrected to `src` between the two checks (the binder's
/// identity repair) is not one either. Only a record naming a THIRD account —
/// one a concurrent migration moved it to — is. All sides are compared as
/// paths ([`same_config_dir`]). An unpinned snapshot (no `config_dir`) has
/// never been migrated — a migration always pins its destination — so for it
/// `src` alone stands.
///
/// The returned guard must be held until the migration has finished.
pub(crate) fn begin_migration(
    caller_record: &TerminalSessionRecord,
    src_config_dir: &str,
    current_record: impl FnOnce() -> Option<TerminalSessionRecord>,
) -> Result<MigrationInFlight, MigrationRefusal> {
    let guard = claim_migration_slot(&caller_record.claude_session_id)?;
    still_migratable(caller_record, src_config_dir, current_record())?;
    Ok(guard)
}

/// The caller's view of the session against `current` (the session's record
/// as read NOW): it must still exist ([`MigrationRefusal::Unknown`]), be open
/// ([`MigrationRefusal::Closed`]), and run under the account the caller
/// started from in the caller's terminal ([`MigrationRefusal::AlreadyMoved`]).
/// "Started from" is the caller's snapshot (`caller_record.config_dir`) or
/// `src_config_dir`, either one accepted, compared as paths
/// ([`same_config_dir`]). See [`begin_migration`].
///
/// Run twice per migration, both times under the session's in-flight guard:
/// by [`begin_migration`] as it takes the guard, and by [`prepare_migration`]
/// again just before the respawn, because the async prepare and the carry in
/// between take real time and the operator may close the pane meanwhile. A
/// closed pane must not be respawned: the second check aborts with the
/// refusal, leaving the carried files in place (a carry never destroys data)
/// and spawning nothing.
fn still_migratable(
    caller_record: &TerminalSessionRecord,
    src_config_dir: &str,
    current: Option<TerminalSessionRecord>,
) -> Result<(), MigrationRefusal> {
    let sid = &caller_record.claude_session_id;
    let Some(current) = current else {
        return Err(MigrationRefusal::Unknown {
            session: sid.clone(),
        });
    };
    if current.state != "open" {
        return Err(MigrationRefusal::Closed {
            session: sid.clone(),
        });
    }
    // Either spelling of "where the caller started" is not a move: the
    // caller's snapshot of the record, or the resolved `src`. The latter
    // matters when the record is corrected to the provider's account between
    // the two checks (`session::reconcile::identity_repair` writing the
    // resolved `src` into a record that named another account): that is the
    // session's own account, not a migration that finished meanwhile, and
    // refusing it would refuse AFTER the carry ran.
    let started_from = caller_record.config_dir.as_deref();
    match current.config_dir.as_deref() {
        Some(dir)
            if !same_config_dir(dir, src_config_dir)
                && !started_from.is_some_and(|from| same_config_dir(dir, from)) =>
        {
            return Err(MigrationRefusal::AlreadyMoved {
                to: dir.to_string(),
            })
        }
        _ => {}
    }
    if current.terminal_id != caller_record.terminal_id {
        return Err(MigrationRefusal::AlreadyMoved {
            to: format!("terminal {}", current.terminal_id),
        });
    }
    Ok(())
}

/// Outcome payload emitted on `session-account-migrated`.
#[derive(Debug)]
pub struct MigrationOutcome {
    pub new_terminal_id: String,
    pub from_config_dir: String,
    pub to_config_dir: String,
}

/// What the confirm-then-migrate path concluded about one usage-limit hint.
/// `session::failure_recovery` turns it into evidence on the failure the hint
/// raised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HintOutcome {
    /// The path could not judge the hint (no registered session, unknown
    /// account, auto-migration off, a single account, no app state). The
    /// failure stays as observed.
    NotApplicable(&'static str),
    /// The usage probe found the account NOT exhausted — the phrase was echoed
    /// text or a historical repaint.
    NotConfirmed,
    /// The probe confirmed exhaustion. `migrated_to` is the replacement
    /// terminal when the session was moved; `None` when it could not be (the
    /// cap, no usable target, a failed respawn).
    Confirmed { migrated_to: Option<String> },
    /// The session waits: its stop is parked until the limit resets (or until
    /// an unanswered probe is retried), and [`super::limit_reentry`] hands it
    /// back here then.
    Parked,
    /// The account has reset and the session was prompted to go on in place
    /// (or was found already working).
    Continued,
    /// Something else has this session's stop in hand: another continue or
    /// another hint of the session, a mover that holds it, or the park kept for
    /// a session being moved.
    HandledElsewhere,
}

/// What a hint that [`super::limit_hint::run_hint`] finished itself concluded.
fn hint_end_outcome(end: super::limit_hint::HintEnd) -> HintOutcome {
    use super::limit_hint::HintEnd;
    use super::limit_reset::SkipReason;
    match end {
        HintEnd::Parked => HintOutcome::Parked,
        HintEnd::Continued => HintOutcome::Continued,
        HintEnd::HandledElsewhere => HintOutcome::HandledElsewhere,
        HintEnd::GaveUp => HintOutcome::NotApplicable(
            "the limit has reset, but the prompt to continue did not reach the session",
        ),
        // The account is not exhausted, and nothing says the session waits on it.
        HintEnd::Skipped(SkipReason::Echoed | SkipReason::MigratedSinceStop) => {
            HintOutcome::NotConfirmed
        }
        HintEnd::Skipped(SkipReason::Finished) => {
            HintOutcome::NotApplicable("the session is marked finished")
        }
        HintEnd::Skipped(SkipReason::TranscriptUnreadable) => {
            HintOutcome::NotApplicable("the session's transcript could not be read")
        }
        HintEnd::Skipped(SkipReason::ContinueDisabled) => {
            HintOutcome::NotApplicable("continuing after a limit reset is disabled")
        }
        HintEnd::Skipped(SkipReason::MigrateDisabled) => {
            HintOutcome::NotApplicable("auto-migration disabled")
        }
        HintEnd::Skipped(SkipReason::NoOtherAccount) => {
            HintOutcome::NotApplicable("fewer than two accounts")
        }
        HintEnd::Skipped(SkipReason::Disabled) => {
            HintOutcome::NotApplicable("auto-migration and the reset-continue are disabled")
        }
    }
}

/// Entry point for a PTY usage-limit hint (spawned async by
/// `session::failure_recovery`). Resolves everything it needs from the global
/// app handle, mirrors `agent_runtime`'s state-access pattern.
pub async fn handle_usage_limit_hint(terminal_id: String, matched_pattern: String) -> HintOutcome {
    use tauri::Manager;

    // Migration moves a session between subscription accounts, and those are
    // off while a model gateway is declared (`crate::model_gateway`).
    if crate::model_gateway::gateway_declared() {
        crate::model_gateway::note_subscription_path_off("account_migration");
        return HintOutcome::NotApplicable("a model gateway is declared");
    }

    let Some(app) = crate::tauri_app_handle::current() else {
        return HintOutcome::NotApplicable("no app handle");
    };
    let Some(store) = app.try_state::<std::sync::Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>() else {
        return HintOutcome::NotApplicable("no session lifecycle store");
    };
    let matched_pattern = matched_pattern.as_str();

    // Only sessions the lifecycle registry knows about can migrate — a plain
    // shell pane (or an unregistered session) has no transcript binding.
    let Some(record) = store.find_open_by_terminal(&terminal_id) else {
        // No session to continue or migrate here: a pending park (a
        // re-entry's retry) has nothing to come back for. Except while a
        // mover holds the parked session: a migration re-keys the row onto
        // the pane it is proving, so the old pane owns none for that long, and
        // a respawn that dies puts the row back on it. The park then carries
        // the stop on.
        let being_moved = super::limit_stop::with_parks(|p| {
            p.forget_unless(&terminal_id, crate::session::in_flight::is_in_flight)
        });
        if being_moved {
            info!(
                terminal_id,
                matched_pattern,
                "usage-limit hint on the old pane of a session being moved — its park is kept"
            );
            return HintOutcome::HandledElsewhere;
        }
        info!(
            terminal_id,
            matched_pattern,
            "usage-limit hint on a terminal with no registered Claude session — ignoring"
        );
        return HintOutcome::NotApplicable("no registered session");
    };

    // Another mover holds this session (a migration proving its new pane
    // alive — whose `--resume` repaint can re-render the old limit banner —
    // the resume door, the respawn receiver, a reset-continue typing into
    // the pane, or a migration's follow-up still typing its continue nudge or
    // transcript catch-up — [`followup`]). Stand down before the
    // usage probe below marks an account rate-limited and the cap charges a
    // slot. This read is the cheap early exit only; the race-free decision is
    // the claim inside [`begin_migration`], whose refusal gives the slot back
    // ([`settle_hint_migration`]). A hint dropped here is not lost for the
    // follow-up's hold: it ends its catch-up early on a limit screen and,
    // once its claim is released, makes the pane due for a rescan
    // ([`followup`], [`super::usage_limit::mark_due`]), which re-fires it.
    if crate::session::in_flight::is_in_flight(&record.claude_session_id) {
        info!(
            terminal_id,
            session = %record.claude_session_id,
            "usage-limit hint on a session another mover (a respawn, a reset-continue or a migration follow-up) holds — ignoring"
        );
        return HintOutcome::HandledElsewhere;
    }

    // One hint of a session at a time ([`super::limit_hint::RunningHint`]).
    // The one already running decides this stop; a pending park stays.
    let Some(_running_hint) = super::limit_hint::RunningHint::begin(&record.claude_session_id)
    else {
        info!(
            terminal_id,
            session = %record.claude_session_id,
            matched_pattern,
            "usage-limit hint on a session whose earlier hint is still being handled — ignoring"
        );
        return HintOutcome::HandledElsewhere;
    };

    // IDENTITY, before the exhaustion probe: which session does this pane
    // PROVABLY run, and under which account? The lifecycle record is the
    // binder's guess; on 2026-10-21 a mis-bound one made this path close a
    // pane running something else and resume a session still live in another
    // pane — a fork. The provider's own `sessions/<pid>.json` decides, and an
    // unresolved or elsewhere-held identity does not migrate (plan
    // `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`
    // Phase 3). Nothing is written yet: a `Rebound` correction reaches the
    // store only once the hint is confirmed and a migration runs.
    let subject =
        resolve_migration_subject(&app, &store, &record, MigrationTrigger::UsageLimitHint).await;
    // Source account: the registry row's on a resolved identity; on a refusal
    // the record's, else the runner's currently-resolved global dir
    // (pre-existing sessions registered before config_dir capture) — both in
    // the roster's spelling ([`record_source_account`]), which the usage
    // snapshot, the cooldown map and the target picker key on.
    let src = match &subject {
        Ok(subject) => subject.src_config_dir.clone(),
        Err(_) => match record_source_account(&record) {
            Some(src) => src,
            None => {
                warn!(
                    terminal_id,
                    session = %record.claude_session_id,
                    "usage-limit hint but the session's account is unknown — cannot migrate"
                );
                return HintOutcome::NotApplicable("session account unknown");
            }
        },
    };
    // The session the hint path reads the transcript of and parks or
    // continues: the one the pane provably runs (on `Rebound`, the uncommitted
    // correction) when the identity resolved, else the runner's record.
    let hint_record = match &subject {
        Ok(subject) => subject.record.clone(),
        Err(_) => record.clone(),
    };

    // Transcript, probe, decision: skip, park or continue here; a migration
    // comes back to run below (plan 2026-11-05 Phase 2). The probe CONFIRMS
    // the hint: a usage-limit *message* is only a hint (conversation text can
    // quote one; a resume repaint can re-render a historical one, including a
    // migration-respawned pane's replayed banner once its suppression lifts).
    let env = ProdHintEnv {
        app: &app,
        store: &store,
        record: &hint_record,
        src: &src,
        matched_pattern,
    };
    let (park_fallback, stop_uuid, usage) = match super::limit_hint::run_hint(&env, &src).await {
        super::limit_hint::HintFlow::Done(end) => return hint_end_outcome(end),
        super::limit_hint::HintFlow::Migrate {
            park_fallback,
            stop_uuid,
            usage,
        } => (park_fallback, stop_uuid, usage),
    };

    // A migration closes this pane and resumes the session elsewhere, so it
    // runs only on a proven identity. A refusal is REPORTED only when the
    // probe confirmed the account exhausted ([`identity_refusal_report`]);
    // otherwise it ends silently, like any unconfirmed hint.
    let subject = match subject {
        Ok(subject) => subject,
        Err(reason) => {
            // A stop is parked like a cap or no-target refusal: the pane's
            // identity can resolve on a later look, and dropping the stop here
            // would leave the session waiting for a hint that may never come.
            if let super::limit_reset::RefusalReport::Park {
                due_at_ms,
                reason: park_reason,
            } = super::limit_reset::migration_refused(
                park_fallback,
                super::limit_reset::ParkReason::IdentityRefused,
                chrono::Utc::now().timestamp_millis(),
            ) {
                info!(
                    terminal_id,
                    session = %record.claude_session_id,
                    account = %src,
                    matched_pattern,
                    reason = %reason,
                    "usage-limit migration not started — the session's identity was refused; its stop is parked"
                );
                park_stop(&app, &record, &src, &stop_uuid, due_at_ms, park_reason);
                return HintOutcome::Parked;
            }
            let exhausted = crate::ai_provider::account_known_exhausted(&src);
            return match identity_refusal_report(&reason, exhausted) {
                Some(reason) => {
                    emit_skipped(&app, &record, &src, reason);
                    HintOutcome::Confirmed { migrated_to: None }
                }
                None => {
                    info!(
                    terminal_id,
                    session = %record.claude_session_id,
                    account = %src,
                    matched_pattern,
                    reason = %reason,
                    "usage-limit migration NOT confirmed by probe, and the identity was refused — nothing to report (likely echoed text)"
                    );
                    HintOutcome::NotConfirmed
                }
            };
        }
    };
    // Confirmed: only now does a `Rebound` correction reach the store — before
    // the migration, since `begin_migration` re-reads the record by its id.
    subject.commit_correction(&store);
    let (record, src, old_writer) = (subject.record, subject.src_config_dir, subject.old_writer);

    // Keep spawn-time selection off the dead account, and repoint the global
    // resolved dir so unrelated new sessions stop landing on it. When the
    // usage stats carry the 5-hour window's actual reset time, cool down
    // until then (clamped) instead of the blanket hour — the account comes
    // back into rotation the moment its session window rolls over.
    let cooldown = source_cooldown(&usage, &src, chrono::Utc::now().timestamp());
    crate::ai_provider::mark_account_rate_limited_with_duration(&src, cooldown);
    crate::ai_provider::pick_best_account();

    let cap_stamp = chrono::Utc::now().timestamp_millis();
    let (cap_stamp, dst) = match admit_hint(&record.claude_session_id, cap_stamp, || {
        crate::ai_provider::pick_migration_target(&src)
    }) {
        Ok(admitted) => admitted,
        Err(HINT_CAP_REACHED) => {
            warn!(
                session = %record.claude_session_id,
                cap = MIGRATION_CAP,
                "migration cap reached for this session — not migrating again"
            );
            return report_migration_refused(
                &app,
                &record,
                &src,
                &stop_uuid,
                park_fallback,
                super::limit_reset::ParkReason::MigrationCapReached,
            );
        }
        Err(_) => {
            // No migration ran, so `admit_hint` already gave the cap slot
            // back: the parked stop re-enters within the hour, and three
            // re-entries must not fill the cap for a session that never moved.
            warn!(
                session = %record.claude_session_id,
                from = %src,
                "no usable migration target (every other account exhausted/cooled/unauthenticated) — the cap slot is given back"
            );
            return report_migration_refused(
                &app,
                &record,
                &src,
                &stop_uuid,
                park_fallback,
                super::limit_reset::ParkReason::NoUsableTarget,
            );
        }
    };

    info!(
        session = %record.claude_session_id,
        from = %src,
        to = %dst,
        matched_pattern,
        "token exhaustion confirmed — migrating session to a fresh account"
    );

    // The migration decides workspace trust for the destination through the
    // trust gate's SYNC door (it is a blocking function); warm the dial here,
    // on the async side, so that decision is the tenant's rather than a cold
    // cache's.
    crate::claude_session::trust_gate::warm_dial().await;

    let result = migrate_session_off_runtime(
        &app,
        &record,
        &src,
        &dst,
        crate::coord_drain_state::SpawnOrigin::Respawn,
        old_writer,
    )
    .await;
    settle_hint_migration(
        &record.claude_session_id,
        cap_stamp,
        chrono::Utc::now().timestamp_millis(),
        result,
        || crate::ai_provider::unrecord_handoff(&dst),
        |reason| emit_skipped(&app, &record, &src, reason),
        || {
            if !still_on_its_pane(&store, &record) {
                return false;
            }
            match super::limit_reset::migration_refused(
                park_fallback,
                super::limit_reset::ParkReason::MigrationFailed,
                chrono::Utc::now().timestamp_millis(),
            ) {
                super::limit_reset::RefusalReport::Park { due_at_ms, reason } => {
                    park_stop(&app, &record, &src, &stop_uuid, due_at_ms, reason);
                    true
                }
                super::limit_reset::RefusalReport::Skipped(_) => false,
            }
        },
    )
}

/// Whether `record`'s session is still, or again, the open one on the pane the
/// hint came from. A failed respawn whose old pane had gone ended the session
/// with it, and a park there would promise a continue that nothing can run.
fn still_on_its_pane(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    record: &TerminalSessionRecord,
) -> bool {
    store
        .find_open_by_terminal(&record.terminal_id)
        .is_some_and(|r| r.claude_session_id == record.claude_session_id)
}

/// How long the account a session migrates OFF is cooled: until its 5-hour
/// window's reset when the usage stats carry one (clamped to 5 minutes .. 6
/// hours), else [`EXHAUSTED_ACCOUNT_COOLDOWN`]. `now_secs` is unix seconds.
fn source_cooldown(
    usage: &[crate::commands::ai_settings::AccountUsageInfo],
    src: &str,
    now_secs: i64,
) -> std::time::Duration {
    usage
        .iter()
        .find(|i| i.config_dir == src)
        .and_then(|i| i.session_resets_at)
        .and_then(|reset_ts| {
            let secs = (reset_ts as i64) - now_secs;
            (secs > 0).then(|| std::time::Duration::from_secs((secs as u64).clamp(300, 6 * 3600)))
        })
        .unwrap_or(EXHAUSTED_ACCOUNT_COOLDOWN)
}

/// [`super::limit_hint::HintEnv`] over the runner's real settings, probes,
/// transcript, park list and idle watcher, for one session.
struct ProdHintEnv<'a> {
    app: &'a tauri::AppHandle,
    store: &'a crate::session::session_lifecycle_store::SessionLifecycleStore,
    record: &'a TerminalSessionRecord,
    src: &'a str,
    matched_pattern: &'a str,
}

impl super::limit_hint::HintEnv for ProdHintEnv<'_> {
    fn switches(&self) -> super::limit_hint::HintSwitches {
        super::limit_hint::hint_switches(&crate::settings::get_ai_settings().claude_cli)
    }

    fn finished(&self) -> bool {
        self.record.finished_at.is_some()
    }

    fn config_dir_count(&self) -> usize {
        crate::settings::get_claude_config_dirs().len()
    }

    async fn read_stop(&self) -> super::limit_stop::LimitStopRead {
        read_limit_stop(self.record, self.src).await
    }

    async fn roster_probe(&self) -> Vec<crate::commands::ai_settings::AccountUsageInfo> {
        crate::commands::ai_settings::refresh_account_usage_snapshot().await
    }

    async fn own_probe(&self) -> crate::commands::ai_settings::AccountUsageInfo {
        // Confirming the limit this session just hit is the reason to probe.
        crate::commands::ai_settings::probe_account_usage(
            self.src.to_string(),
            crate::commands::ai_settings::USAGE_PROBE_CONFIRM_MAX_AGE,
        )
        .await
    }

    fn known_exhausted(&self) -> bool {
        crate::ai_provider::account_known_exhausted(self.src)
    }

    fn row_exhausted(&self, row: &crate::commands::ai_settings::AccountUsageInfo) -> bool {
        crate::commands::ai_settings::probe_result_exhausted(row)
    }

    fn migrated_at(&self) -> Option<i64> {
        // Read now, by id: `record` may be a rebind correction, which carries
        // no stamp, or older than a migration that has just ended.
        self.store
            .get(&self.record.claude_session_id)
            .and_then(|r| r.migrated_at)
    }

    fn note_unknown_park(&self, entry_uuid: &str) -> u32 {
        super::limit_reset::with_ledger(&super::limit_reset::LEDGER, |l| {
            l.note_unknown_park(&self.record.claude_session_id, entry_uuid)
        })
    }

    fn clear_unknown_parks(&self, entry_uuid: &str) {
        super::limit_reset::with_ledger(&super::limit_reset::LEDGER, |l| {
            l.clear_unknown_parks(&self.record.claude_session_id, entry_uuid)
        });
    }

    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn skip(&self, why: super::limit_reset::SkipReason, read: &super::limit_stop::LimitStopRead) {
        info!(
            terminal_id = %self.record.terminal_id,
            session = %self.record.claude_session_id,
            account = %self.src,
            matched_pattern = self.matched_pattern,
            skip = ?why,
            transcript = ?read,
            "{}",
            skip_message(why)
        );
    }

    fn park(&self, entry_uuid: &str, due_at_ms: i64, reason: super::limit_reset::ParkReason) {
        park_stop(
            self.app,
            self.record,
            self.src,
            entry_uuid,
            due_at_ms,
            reason,
        );
    }

    fn forget_park(&self) {
        super::limit_stop::with_parks(|p| p.forget(&self.record.terminal_id));
    }

    async fn continue_stop(
        &self,
        stop: super::limit_stop::LimitStop,
    ) -> super::limit_hint::HintEnd {
        continue_after_reset(self.app, self.record, self.src, stop).await
    }
}

/// The session's transcript, classified ([`super::limit_stop`]), read off the
/// async workers ([`record_limit_stop`]).
async fn read_limit_stop(
    record: &TerminalSessionRecord,
    src: &str,
) -> super::limit_stop::LimitStopRead {
    let record = record.clone();
    let src = src.to_string();
    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        record_limit_stop(&record, &src)
    })
    .await
    .unwrap_or_else(|e| {
        super::limit_stop::LimitStopRead::Unreadable(format!(
            "transcript read task did not complete: {e}"
        ))
    })
}

/// Blocking: did the session on `record` (account `src`) stop at a usage
/// limit? Its own transcript and its background subagents'
/// ([`super::limit_stop::transcript_limit_stop`]). Every hint reads this, so a
/// pane first sighted before its limit is re-checked when its hint fires; the
/// first-sight check ([`super::limit_reentry`]) reads it too. A record with no
/// working dir cannot be located: UNKNOWN.
pub(crate) fn record_limit_stop(
    record: &TerminalSessionRecord,
    src: &str,
) -> super::limit_stop::LimitStopRead {
    let Some(working_dir) = record.working_dir.as_deref() else {
        return super::limit_stop::LimitStopRead::Unreadable(
            "session record has no working_dir — cannot locate transcript".to_string(),
        );
    };
    let path = super::transcript::session_transcript_path(
        Path::new(src),
        working_dir,
        &record.claude_session_id,
    );
    super::limit_stop::transcript_limit_stop(&path)
}

/// The log line for a hint that does nothing.
fn skip_message(why: super::limit_reset::SkipReason) -> &'static str {
    use super::limit_reset::SkipReason;
    match why {
        SkipReason::Finished => {
            "usage-limit hint on a session marked finished — never continuing it"
        }
        SkipReason::Echoed => {
            "usage-limit message, but the transcript shows no limit stop and the account is not read as exhausted — skipping (likely echoed text)"
        }
        SkipReason::TranscriptUnreadable => {
            "limit stop UNKNOWN — transcript unreadable; account not exhausted, so nothing is typed"
        }
        SkipReason::ContinueDisabled => {
            "limit stop that only a reset-continue could resolve, and auto_continue_after_limit_reset is disabled in settings"
        }
        SkipReason::MigrateDisabled => {
            "usage-limit confirmed-candidate but auto-migration is disabled in settings"
        }
        SkipReason::NoOtherAccount => "usage-limit hint but there is no other account to migrate to",
        SkipReason::Disabled => {
            "usage-limit hint but both auto-migration and the reset-continue are disabled in settings"
        }
        SkipReason::MigratedSinceStop => {
            "limit stop predates this session's latest migration, onto an account that is not exhausted, and auto_continue_after_migration is off — not prompted"
        }
    }
}

/// Park a stopped session (its stop is `entry_uuid`) until `due_at_ms` and
/// report it as a park — never as `session-account-migration-skipped`, whose
/// toast reads "out of tokens … NOT migrated" (false for an account that has
/// already reset).
fn park_stop(
    app: &tauri::AppHandle,
    record: &TerminalSessionRecord,
    src: &str,
    entry_uuid: &str,
    due_at_ms: i64,
    reason: super::limit_reset::ParkReason,
) {
    info!(
        terminal_id = %record.terminal_id,
        session = %record.claude_session_id,
        account = %src,
        due_at_ms,
        reason = reason.as_str(),
        "limit stop parked"
    );
    super::limit_reset::report_park(
        &record.terminal_id,
        &record.claude_session_id,
        src,
        entry_uuid,
        due_at_ms,
        reason,
        super::limit_stop::park,
        |event, payload| {
            if let Err(e) = app.emit(event, payload) {
                warn!(error = %e, "failed to emit {event}");
            }
        },
    );
}

/// The cap or the target pick refused the migration: park a stop, report
/// anything else as before.
fn report_migration_refused(
    app: &tauri::AppHandle,
    record: &TerminalSessionRecord,
    src: &str,
    stop_uuid: &str,
    park_fallback: Option<i64>,
    reason: super::limit_reset::ParkReason,
) -> HintOutcome {
    match super::limit_reset::migration_refused(
        park_fallback,
        reason,
        chrono::Utc::now().timestamp_millis(),
    ) {
        super::limit_reset::RefusalReport::Park { due_at_ms, reason } => {
            park_stop(app, record, src, stop_uuid, due_at_ms, reason);
            HintOutcome::Parked
        }
        super::limit_reset::RefusalReport::Skipped(why) => {
            emit_skipped(app, record, src, why);
            HintOutcome::Confirmed { migrated_to: None }
        }
    }
}

/// Continue a stopped session in place, its account having reset: claim the
/// stop, close the CLI's `/rate-limit-options` menu with its own one `Esc` if
/// it is showing, then submit [`super::limit_reset::LIMIT_RESET_NUDGE`]
/// through the idle watcher. No migration cap slot is spent.
///
/// The whole continue holds the session in the ONE in-flight registry
/// ([`claim_for_continue`]), like every other mover: a migration, the resume
/// door or the respawn receiver cannot start on this session while a prompt
/// may still be typed into its pane, and a continue does not start while one
/// of them is moving it (the stop is re-parked instead).
async fn continue_after_reset(
    app: &tauri::AppHandle,
    record: &TerminalSessionRecord,
    src: &str,
    stop: super::limit_stop::LimitStop,
) -> super::limit_hint::HintEnd {
    use super::limit_hint::HintEnd;
    use super::limit_reset::{ContinueRun, ParkReason, Settled};
    let terminal_id = record.terminal_id.clone();
    let _in_flight = match claim_for_continue(&record.claude_session_id) {
        Ok(claim) => claim,
        Err(holder) => {
            if !continue_refusal_reparks(holder) {
                info!(
                    terminal_id,
                    session = %record.claude_session_id,
                    "limit-reset-continue not started — another continue of this session is running and settles its stop"
                );
                return HintEnd::HandledElsewhere;
            }
            info!(
                terminal_id,
                session = %record.claude_session_id,
                holder,
                "limit-reset-continue not started — another mover holds this session; re-parked"
            );
            let due_at_ms =
                chrono::Utc::now().timestamp_millis() + super::limit_reset::LIMIT_RESET_MARGIN_MS;
            park_stop(
                app,
                record,
                src,
                &stop.entry_uuid,
                due_at_ms,
                ParkReason::ContinueRetry,
            );
            return HintEnd::Parked;
        }
    };
    let run = super::limit_reset::run_continue(
        &super::limit_reset::LEDGER,
        &record.claude_session_id,
        &stop.entry_uuid,
        || close_rate_limit_menu(&terminal_id),
        || {
            prompt_when_idle_outcome(
                &terminal_id,
                super::limit_reset::LIMIT_RESET_NUDGE,
                "limit-reset-continue",
            )
        },
    )
    .await;
    match run {
        ContinueRun::NotClaimed(claim) => {
            // The stop is answered (`Done`) or out of attempts. (`InFlight`
            // cannot reach here: a run holds the session's in-flight claim
            // for as long as it holds the ledger claim, so a second run is
            // refused at the session claim first.) Nothing for a re-entry's
            // retry park to do.
            super::limit_stop::with_parks(|p| p.forget(&terminal_id));
            info!(
                terminal_id,
                session = %record.claude_session_id,
                entry_uuid = %stop.entry_uuid,
                ?claim,
                "limit-reset-continue not started — this stop's continue is in flight, done, or out of attempts"
            );
            match claim {
                super::limit_reset::Claim::OutOfAttempts => HintEnd::GaveUp,
                _ => HintEnd::Continued,
            }
        }
        ContinueRun::Ran {
            outcome: IdlePromptOutcome::Submitted,
            ..
        } => {
            super::limit_stop::with_parks(|p| p.forget(&terminal_id));
            info!(
                terminal_id,
                session = %record.claude_session_id,
                entry_uuid = %stop.entry_uuid,
                rate_limit_type = ?stop.rate_limit_type,
                "limit-reset-continue submitted"
            );
            let (event, payload) = super::limit_reset::continued_event(
                &record.claude_session_id,
                src,
                &terminal_id,
                &stop.entry_uuid,
            );
            if let Err(e) = app.emit(event, payload) {
                warn!(error = %e, "failed to emit {event}");
            }
            HintEnd::Continued
        }
        ContinueRun::Ran {
            settled: Settled::Kept,
            ..
        } => {
            super::limit_stop::with_parks(|p| p.forget(&terminal_id));
            info!(
            terminal_id,
            session = %record.claude_session_id,
            entry_uuid = %stop.entry_uuid,
            "limit-reset-continue: the session was already working — nothing typed"
            );
            HintEnd::Continued
        }
        ContinueRun::Ran {
            outcome,
            settled: Settled::Released { attempts, retry },
        } => {
            warn!(
                terminal_id,
                session = %record.claude_session_id,
                entry_uuid = %stop.entry_uuid,
                ?outcome,
                attempts,
                retry,
                "limit-reset-continue did not reach the pane"
            );
            if retry {
                let due_at_ms = chrono::Utc::now().timestamp_millis()
                    + super::limit_reset::LIMIT_RESET_MARGIN_MS;
                park_stop(
                    app,
                    record,
                    src,
                    &stop.entry_uuid,
                    due_at_ms,
                    ParkReason::ContinueRetry,
                );
                HintEnd::Parked
            } else {
                // Out of attempts: told, and not tried again.
                super::limit_stop::with_parks(|p| p.forget(&terminal_id));
                let (event, payload) = super::limit_reset::gave_up_event(
                    &record.claude_session_id,
                    src,
                    &terminal_id,
                    attempts,
                );
                if let Err(e) = app.emit(event, payload) {
                    warn!(error = %e, "failed to emit {event}");
                }
                HintEnd::GaveUp
            }
        }
    }
}

/// The in-flight registry holder a reset-continue claims under.
const CONTINUE_IN_FLIGHT_HOLDER: &str = "limit-reset-continue";

/// Claim `claude_session_id` in the session in-flight registry for a
/// reset-continue; `Err(current holder)` when another mover holds it.
fn claim_for_continue(
    claude_session_id: &str,
) -> Result<crate::session::in_flight::SessionInFlight, &'static str> {
    crate::session::in_flight::SessionInFlight::claim(claude_session_id, CONTINUE_IN_FLIGHT_HOLDER)
}

/// Whether a continue refused the session claim re-parks its stop. Not when
/// the holder is another reset-continue of the same session (a screen hint and
/// a re-entry arriving together): that run settles the stop itself, and a park
/// here would report "parked" for a session being continued right now.
fn continue_refusal_reparks(holder: &str) -> bool {
    holder != CONTINUE_IN_FLIGHT_HOLDER
}

/// Send ONE `Esc` when the pane shows the `/rate-limit-options` menu
/// ([`super::limit_reset::shows_rate_limit_menu`]). Best-effort: a pane that
/// is gone or a write that fails is left to the idle watcher, which then
/// gives up and the attempt is counted.
fn close_rate_limit_menu(terminal_id: &str) {
    use tauri::Manager;
    let Some(app) = crate::tauri_app_handle::current() else {
        return;
    };
    let Some(tm) = app.try_state::<std::sync::Arc<crate::terminal::TerminalManager>>() else {
        return;
    };
    let Some(session) = tm.get(terminal_id) else {
        return;
    };
    if !super::limit_reset::shows_rate_limit_menu(&session.grid_screen()) {
        return;
    }
    match session.write(
        b"\x1b",
        crate::terminal::session::PtyWriteCaller::AccountMigration,
    ) {
        Ok(()) => info!(
            terminal_id,
            "limit-reset-continue: closed the /rate-limit-options menu with one Esc"
        ),
        Err(e) => {
            warn!(terminal_id, error = %e, "limit-reset-continue: the Esc could not be written")
        }
    }
}

/// [`admit_hint`]'s refusal when the session's cap is spent.
const HINT_CAP_REACHED: &str = "migration-cap-reached";
/// [`admit_hint`]'s refusal when no account can take the session.
const HINT_NO_TARGET: &str = "no-usable-target";

/// Take the hint's cap slot, then pick a target. The slot is held in a
/// [`CapSlot`] until a target is found, so a hint with no usable target gives
/// it back; with a target it is launched (disarmed) here, BEFORE the migration
/// is awaited, and the settle decides any refund. `Ok` is the slot's stamp and
/// the target; `Err` is the skipped reason.
fn admit_hint(
    claude_session_id: &str,
    cap_stamp: i64,
    pick_target: impl FnOnce() -> Option<String>,
) -> Result<(i64, String), &'static str> {
    if !migration_cap_permits(claude_session_id, cap_stamp) {
        return Err(HINT_CAP_REACHED);
    }
    let slot = CapSlot::new(claude_session_id, cap_stamp);
    let dst = pick_target().ok_or(HINT_NO_TARGET)?;
    Ok((slot.launch(), dst))
}

/// The automatic path's answer to the migration's result. Every arm logs the
/// session's remaining cap slots (`cap_left`) after the refund decision.
///
/// - Migrated: logged. The slot stays consumed: a hop.
/// - [`MigrateError::Refused`]: another migration of this session holds its
///   slot, or already moved it (or its record is gone, or closed — no pane
///   is left to migrate, including an old pane the user closed while the CLI
///   hold waited). Nothing failed, so it is logged at info and NOT reported
///   as `session-account-migration-skipped` — the UI would otherwise toast a
///   "migration failed" for a session that is migrating or has migrated. The
///   cap slot this hint took at `cap_stamp` is given back
///   ([`CapRefund::NeverStarted`]) since no migration ran; the refund, not a
///   pre-check, because only the guard inside [`begin_migration`] decides a
///   refusal race-free.
/// - [`MigrateError::CliUnavailable`]: the CLI hold ran out. Reported
///   `migration-failed: claude_cli_unavailable:<kind> after <n>s — …`, and
///   the slot is given back ([`CapRefund::NeverLaunched`]): no CLI launched,
///   which is no evidence of an exhaustion chain. The report then says
///   `(cap slot returned)`.
/// - [`MigrateError::SpawnFailed`]: the FIRST spawn failed with the CLI judged
///   launchable — no CLI launched. Reported `migration-failed: <error>`, the
///   slot given back ([`CapRefund::NeverLaunched`]), and the report says
///   `(cap slot returned)`.
/// - [`MigrateError::RespawnDied`]: the migration already reported itself (it
///   changed panes), so nothing is emitted here. The slot is given back
///   ([`CapRefund::NeverLaunched`]) only when every attempt was a launch
///   failure; a CLI that launched and then died is a hop, and keeps it.
/// - [`MigrateError::Unconfirmed`]: reported by the migration; the slot stays
///   consumed (a CLI runs, or ran).
/// - [`MigrateError::Failed`]: warned and reported `migration-failed: …`; the
///   slot stays consumed.
///
/// Every arm but an unconfirmed migration that kept the new pane
/// ([`MigrateError::reached_destination`]) `unrecord_handoff`s: the session
/// never reached the target this hint picked, so it must not count as a
/// handoff to it.
///
/// A migration that FAILED without reaching its destination also runs
/// `park_stop`, which parks the stop it was for and says so (`false`, and
/// nothing, when the read was not a stop, or when the session ended with its
/// old pane): the session is back on, or never left, its exhausted account, and
/// a screen hint fires only once for a frozen screen, so without a park nothing
/// would come back to it. A user close of the resumed pane parks nothing
/// ([`MigrateError::ClosedByUser`]), and neither does a refusal: the session is
/// with another mover, has moved or is closed, or a different `claude` now runs
/// in the pane, whose own screen is scanned.
///
/// The exhaustion was confirmed before this runs. A parked failure answers
/// [`HintOutcome::Parked`]. A refusal by a mover still running answers
/// [`HintOutcome::HandledElsewhere`], so the operator is not told that no
/// account could take a session that is being moved. Every other arm answers
/// [`HintOutcome::Confirmed`], and only a migration that reached its
/// destination names its new pane.
fn settle_hint_migration(
    claude_session_id: &str,
    cap_stamp: i64,
    now_ms: i64,
    result: Result<MigrationOutcome, MigrateError>,
    unrecord_handoff: impl FnOnce(),
    emit_skipped: impl FnOnce(&str),
    park_stop: impl FnOnce() -> bool,
) -> HintOutcome {
    let outcome = match result {
        Ok(outcome) => {
            info!(
                session = %claude_session_id,
                new_terminal = %outcome.new_terminal_id,
                from = %outcome.from_config_dir,
                to = %outcome.to_config_dir,
                "session migrated"
            );
            HintOutcome::Confirmed {
                migrated_to: Some(outcome.new_terminal_id),
            }
        }
        Err(MigrateError::Refused(refusal)) => {
            info!(
                session = %claude_session_id,
                %refusal,
                "usage-limit migration not started — the session is already migrating, has moved, is closed, or its pane's claude changed since the identity proof; nothing to report"
            );
            unrecord_handoff();
            refund_migration_cap(claude_session_id, cap_stamp, CapRefund::NeverStarted);
            match refusal {
                MigrationRefusal::InFlight { .. } => HintOutcome::HandledElsewhere,
                MigrationRefusal::AlreadyMoved { .. }
                | MigrationRefusal::Unknown { .. }
                | MigrationRefusal::Closed { .. }
                | MigrationRefusal::WriterChanged { .. } => {
                    HintOutcome::Confirmed { migrated_to: None }
                }
            }
        }
        Err(e) => {
            warn!(
                session = %claude_session_id,
                error = %e,
                "session migration failed"
            );
            let migrated_to = match &e {
                MigrateError::Unconfirmed {
                    new_terminal_id, ..
                } if e.reached_destination() => Some(new_terminal_id.clone()),
                _ => None,
            };
            let mut parked = false;
            if !e.reached_destination() {
                unrecord_handoff();
                parked = !matches!(e, MigrateError::ClosedByUser) && park_stop();
            }
            let refunded = e.returns_cap_slot()
                && refund_migration_cap(claude_session_id, cap_stamp, CapRefund::NeverLaunched);
            if !e.reported_itself() {
                let reason = e.skip_reason();
                if refunded
                    && matches!(
                        e,
                        MigrateError::CliUnavailable { .. } | MigrateError::SpawnFailed(_)
                    )
                {
                    emit_skipped(&format!("{reason} (cap slot returned)"));
                } else {
                    emit_skipped(&reason);
                }
            }
            if parked {
                HintOutcome::Parked
            } else {
                HintOutcome::Confirmed { migrated_to }
            }
        }
    };
    let cap_left = migration_cap_left(claude_session_id, now_ms);
    info!(session = %claude_session_id, cap_left, "migration cap: settled");
    outcome
}

/// The model the session was last actually running on, from the transcript's
/// most recent assistant turn (`.message.model`). `None` when the transcript
/// is unreadable or records no real model (synthetic error turns are
/// skipped) — the respawn then omits `--model` and the CLI default applies.
pub(crate) fn transcript_last_model(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    for line in content.lines().rev() {
        // Cheap pre-filter before parsing multi-KB JSONL lines.
        if !line.contains("\"assistant\"") || !line.contains("\"model\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("type").and_then(|t| t.as_str()) != Some("assistant") {
            continue;
        }
        if let Some(m) = v
            .get("message")
            .and_then(|m| m.get("model"))
            .and_then(|m| m.as_str())
        {
            if m.starts_with("claude-") {
                return Some(m.to_string());
            }
        }
    }
    None
}

/// Text typed into the migrated session once the resumed CLI is idle.
const CONTINUE_NUDGE: &str = "This session was automatically migrated to a fresh Claude account \
after the previous account hit a usage limit. Continue the task you were working on from where \
it left off; if you were idle awaiting operator input, say so and wait. Subagents interrupted by \
the limit should still have their transcripts on this account: resume each one with SendMessage \
to its agent id instead of spawning a replacement (cancel any resume gate you booked for it \
first), and only if SendMessage reports \"No transcript found\" fall back to its checkpoint or \
worktree.";

/// Painted while Claude is mid-turn, in the spinner row just above the input
/// box. Shared with `terminal::graceful_exit`'s busy arm.
pub(crate) const BUSY_MARKER: &str = "esc to interrupt";

/// What one grid read tells the idle watcher.
///
/// How the watcher decides the resumed CLI is ready for input:
/// [`crate::terminal::graceful_exit::input_prompt_ready`], the predicate the
/// session message poller already pastes through (`❯` on the cursor row, an
/// idle screen, an empty input line, no dialog), read on two consecutive
/// identical screens ([`ReadyDebounce`]).
///
/// It used to be the Ink footer hint `? for shortcuts`, which Claude Code
/// paints only in the DEFAULT permission mode. The sessions this watcher
/// serves are resumed with `--permission-mode bypassPermissions` unless a
/// launch template overrides it, and in that mode the footer slot reads
/// `⏵⏵ bypass permissions on (shift+tab to cycle)` instead. The runner logs on
/// merytshost read 24 `never painted its idle prompt` give-ups and zero
/// submissions over 2026-09-23..2026-10-02, so neither the migration nudge nor
/// coord's respawn `initial_prompt` was delivered. The hint is not kept as a
/// fallback: it was matched against the whole screen, transcript included, so
/// it would have overridden every refusal (a draft, a dialog) the shared
/// predicate makes, and a default-mode v2 pane draws `❯` as well.
///
/// A pane mid-turn (the spinner's [`BUSY_MARKER`] in its bottom rows,
/// [`super::usage_limit::screen_shows_turn`]) already picked itself up (or the
/// operator beat us to it), so no nudge is needed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IdlePromptProbe {
    /// Claude is mid-turn: the session picked itself up, no prompt is needed.
    Busy,
    /// The input box is idle and empty: submit now.
    Ready,
    /// Neither yet (still repainting, a dialog, a draft): read again. Carries
    /// why the shared predicate refused, for the give-up log line.
    NotYet(String),
}

/// Classify one rendered screen. Busy wins over ready, as before: a pane
/// showing `esc to interrupt` IN ITS BOTTOM ROWS never receives the prompt.
/// The marker merely quoted higher up the conversation is not a turn
/// (2026-10-23 review fix 6) — the same rule the usage-limit watcher's
/// [`super::usage_limit::screen_shows_turn`] applies. Such a screen still
/// never reads `Ready`: the shared predicate refuses a busy marker anywhere
/// on screen, so it reads `NotYet`.
pub(crate) fn probe_idle_prompt(
    screen: &crate::terminal::graceful_exit::ScreenText,
) -> IdlePromptProbe {
    if super::usage_limit::screen_shows_turn(&screen.lines.join("\n")) {
        return IdlePromptProbe::Busy;
    }
    match crate::terminal::graceful_exit::input_prompt_ready(screen) {
        Ok(()) => IdlePromptProbe::Ready,
        Err(why) => IdlePromptProbe::NotYet(why),
    }
}

/// Holds a `Ready` read until the NEXT read shows the identical screen. A
/// resuming v2 pane can paint an idle `❯` for a moment while its start-up
/// hooks and MCP servers are still loading; one read would submit into a pane
/// that is still settling. The session message poller debounces the same way
/// (`looks_idle_quiescent`).
#[derive(Default)]
pub(crate) struct ReadyDebounce {
    last_ready: Option<crate::terminal::graceful_exit::ScreenText>,
}

impl ReadyDebounce {
    /// `true` when `screen` read `Ready` and is identical to the previous
    /// read, which also read `Ready`.
    pub(crate) fn settled(&mut self, screen: crate::terminal::graceful_exit::ScreenText) -> bool {
        let settled = self.last_ready.as_ref() == Some(&screen);
        self.last_ready = Some(screen);
        settled
    }

    /// A read that was not `Ready` restarts the debounce.
    pub(crate) fn reset(&mut self) {
        self.last_ready = None;
    }
}

// The continue nudge ([`continue_nudge`]) is delivered by the migration's
// detached follow-up ([`followup`]) through [`prompt_when_idle`]: bounded
// (~3 min), one submission max, standing down when the session is already
// busy or the terminal goes away. Deliberately NOT standing down on a visible
// usage-limit message: a `--resume` repaint can re-render the OLD account's
// historical banner (see the `usage_limit` module doc). When it gives up, the
// follow-up decides between one `Esc` + retry and a reported stall (Phase 2b).
//
// The follow-up starts only once the step-4b delta sync has reported, bounded
// by [`NUDGE_SYNC_WAIT`] — see [`run_after_delta_sync`] — so the resumed
// session is not told to `SendMessage` a subagent whose last lines are still
// being topped up, and the tail is read only after the old writer is proven
// gone. One ordering: delta sync, tail rescue, nudge, catch-up. The sync
// starts no later than [`crate::terminal::session_carry::DELTA_SYNC_EXIT_WAIT`]
// after it was spawned (its writer-exit wait counts no look that completes
// after that) and this wait starts after the sync was spawned, so the
// follow-up normally goes after the sync. The bounded exception: a sync whose
// copy itself outlasts [`DELTA_SYNC_REPORT_MARGIN`] (a slow disk, a saturated
// blocking pool) — the follow-up then goes without it (the tail is not read;
// the nudge still goes), and the log says the sync had not reported.
//
// The subagents the nudge names are recomputed once that gate is over
// ([`nudge_text_after_sync`] over
// [`crate::terminal::session_carry::resumable_subagents_now`]), so one the
// sync first copied is named and one still missing is not; the carry-time list
// is the fallback when that recompute fails.

/// Time the delta sync gets to finish its copy and report after its
/// writer-exit wait ([`crate::terminal::session_carry::DELTA_SYNC_EXIT_WAIT`])
/// has ended, before the migration's follow-up stops waiting for it.
const DELTA_SYNC_REPORT_MARGIN: std::time::Duration = std::time::Duration::from_secs(15);

/// How long the migration's follow-up (tail rescue, continue nudge, catch-up)
/// waits for the delta sync to report: the sync's writer-exit wait plus
/// [`DELTA_SYNC_REPORT_MARGIN`].
const NUDGE_SYNC_WAIT: std::time::Duration =
    crate::terminal::session_carry::DELTA_SYNC_EXIT_WAIT.saturating_add(DELTA_SYNC_REPORT_MARGIN);

/// What the migration's follow-up heard from the delta sync before it started.
#[derive(Debug, PartialEq, Eq)]
enum SyncGate {
    /// No sync was started (no writer identity to wait on).
    NoSync,
    /// The sync finished, or gave up, with this outcome.
    Reported(DeltaSyncOutcome),
    /// The sync task ended without reporting.
    Dropped,
    /// Nothing within the deadline.
    TimedOut,
}

impl SyncGate {
    /// Whether the old pane's `claude` is PROVEN gone. The sync runs — and so
    /// can report `Synced` or `Failed` — only after its writer-exit wait
    /// succeeded. Every other gate leaves the writer possibly live (no
    /// identity to watch, still alive at the deadline, a task that died, no
    /// report in time), so nothing may read the source transcript's tail.
    fn writer_proven_gone(&self) -> bool {
        matches!(
            self,
            Self::Reported(DeltaSyncOutcome::Synced(_) | DeltaSyncOutcome::Failed(_))
        )
    }
}

/// Wait up to `deadline` for the delta sync's outcome.
async fn await_delta_sync(
    sync_done: Option<tokio::sync::oneshot::Receiver<DeltaSyncOutcome>>,
    deadline: std::time::Duration,
) -> SyncGate {
    let Some(rx) = sync_done else {
        return SyncGate::NoSync;
    };
    match tokio::time::timeout(deadline, rx).await {
        Ok(Ok(outcome)) => SyncGate::Reported(outcome),
        Ok(Err(_)) => SyncGate::Dropped,
        Err(_) => SyncGate::TimedOut,
    }
}

/// The follow-up's gate: wait for the delta sync (bounded by `deadline`), log
/// what it heard, then run `then` with it. A sync that times out, fails or
/// never reports holds the follow-up no longer than `deadline`; the nudge
/// still goes, and the log says why.
async fn run_after_delta_sync<D, DF>(
    terminal_id: String,
    sync_done: Option<tokio::sync::oneshot::Receiver<DeltaSyncOutcome>>,
    deadline: std::time::Duration,
    then: D,
) where
    D: FnOnce(SyncGate) -> DF,
    DF: std::future::Future<Output = ()>,
{
    let gate = await_delta_sync(sync_done, deadline).await;
    match &gate {
        SyncGate::NoSync | SyncGate::Reported(DeltaSyncOutcome::Synced(_)) => {}
        SyncGate::Reported(other) => info!(
            terminal_id,
            outcome = ?other,
            "migration follow-up: the delta sync did not complete — nudging anyway"
        ),
        SyncGate::Dropped => warn!(
            terminal_id,
            "migration follow-up: the delta sync ended without reporting — nudging anyway"
        ),
        SyncGate::TimedOut => warn!(
            terminal_id,
            wait_s = deadline.as_secs(),
            "migration follow-up: the delta sync did not report within its deadline — nudging anyway"
        ),
    }
    then(gate).await;
}

/// The continue nudge's text once the follow-up's gate is over:
/// [`continue_nudge`] naming the subagents `recompute` finds resumable at the
/// destination NOW — after the delta sync — rather than the carry's list. A
/// failed recompute falls back to `carry_time_subagents`, the list the carry
/// produced.
async fn nudge_text_after_sync<R, RF>(
    terminal_id: &str,
    carry_time_subagents: Vec<CarriedSubagent>,
    recompute: R,
) -> String
where
    R: FnOnce() -> RF,
    RF: std::future::Future<Output = Result<Vec<CarriedSubagent>, String>>,
{
    let subagents = match recompute().await {
        Ok(now) => now,
        Err(e) => {
            warn!(
                terminal_id,
                error = %e,
                "continue-nudge: could not recompute the resumable subagents — naming the carry-time list"
            );
            carry_time_subagents
        }
    };
    continue_nudge(&subagents)
}

/// The production `recompute` for [`nudge_text_after_sync`]: the subagents
/// resumable at the destination now
/// ([`crate::terminal::session_carry::resumable_subagents_now`]). A directory
/// listing plus a few stats: still disk I/O, so off the async workers.
async fn resumable_subagents_after_sync(
    carried: TranscriptCopy,
) -> Result<Vec<CarriedSubagent>, String> {
    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        crate::terminal::session_carry::resumable_subagents_now(&carried).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("subagent recompute task did not complete: {e}"))?
}

/// How many carried subagents [`continue_nudge`] names before summarising the
/// rest as a count, so a large fan-out cannot make the typed prompt unbounded.
const NUDGE_MAX_LISTED_SUBAGENTS: usize = 12;

/// Character bound on one subagent description in [`continue_nudge`].
const NUDGE_MAX_DESCRIPTION_CHARS: usize = 60;

/// The text typed into the migrated session: [`CONTINUE_NUDGE`] verbatim when
/// the carry found no subagent; otherwise it plus ONE more sentence naming the
/// carried agent ids (with their `.meta.json` descriptions) as resumable with
/// `SendMessage`. Kept on one line — the text is typed into a PTY, where a
/// newline would submit early — so a description's control characters are
/// replaced with spaces and its length is bounded.
fn continue_nudge(subagents: &[CarriedSubagent]) -> String {
    if subagents.is_empty() {
        return CONTINUE_NUDGE.to_string();
    }
    let listed: Vec<String> = subagents
        .iter()
        .take(NUDGE_MAX_LISTED_SUBAGENTS)
        .map(|agent| match agent.description.as_deref() {
            Some(description) => {
                let one_line: String = description
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                let one_line = one_line.split_whitespace().collect::<Vec<_>>().join(" ");
                let mut bounded: String =
                    one_line.chars().take(NUDGE_MAX_DESCRIPTION_CHARS).collect();
                if one_line.chars().count() > NUDGE_MAX_DESCRIPTION_CHARS {
                    bounded.push('…');
                }
                format!("{} (\"{bounded}\")", agent.agent_id)
            }
            None => agent.agent_id.clone(),
        })
        .collect();
    let more = subagents.len().saturating_sub(NUDGE_MAX_LISTED_SUBAGENTS);
    let tail = if more > 0 {
        format!(", and {more} more under this session's subagents/ folder")
    } else {
        String::new()
    };
    format!(
        "{CONTINUE_NUDGE} The migration carried {} subagent transcript(s) to this account, \
         resumable with SendMessage to their agent id: {}{tail}.",
        subagents.len(),
        listed.join(", ")
    )
}

/// How one [`prompt_when_idle`] run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IdlePromptOutcome {
    /// The prompt was typed and submitted.
    Submitted,
    /// The session was already mid-turn ([`IdleWait::stand_down_on_busy`]):
    /// it picked itself up, nothing was typed.
    AlreadyBusy,
    /// The terminal (or the app) went away, its child exited before it
    /// painted a prompt, or no `claude` reads it any more (it exited to the
    /// pane's shell): nothing will ever be typed there.
    TerminalGone,
    /// The PTY write failed.
    SubmitFailed(String),
    /// The deadline passed with no submission; `last_refusal` is why the last
    /// read was not ready.
    GaveUp { last_refusal: String },
}

/// How long, and how patiently, [`prompt_when_idle`] waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdleWait {
    pub deadline: std::time::Duration,
    /// `true`: a mid-turn read ends the wait (the session picked itself up,
    /// so a nudge is moot). `false`: wait THROUGH the turn for the next idle
    /// prompt — for a message that must arrive regardless (the Phase 2b
    /// transcript-tail catch-up).
    pub stand_down_on_busy: bool,
    /// `true`: a read showing the CLI's usage-limit screen — the
    /// `/rate-limit-options` menu ([`super::limit_reset::shows_rate_limit_menu`])
    /// or the limit-wait banner over the idle box
    /// ([`followup::screen_shows_limit_wait`]) — ends the wait at once
    /// ([`screen_shows_limit_stop`]). For a wait that holds the session's
    /// in-flight claim through turns (the catch-up): the usage-limit hint is
    /// refused while it is held and fires once for a frozen screen, so waiting
    /// out the deadline against a limit would strand the session on an
    /// exhausted account (round-20 review A1).
    pub stand_down_on_limit: bool,
}

impl IdleWait {
    /// The continue nudge, the usage-limit reset-continue and coord's respawn
    /// `initial_prompt`: ~3 min, standing down on a busy session.
    pub(crate) const NUDGE: Self = Self {
        deadline: IDLE_WATCH_DEADLINE,
        stand_down_on_busy: true,
        stand_down_on_limit: false,
    };
}

/// Pure: the pane shows a usage-limit stop the CLI will not leave by itself
/// while anyone waits for an idle prompt — the `/rate-limit-options` menu, or
/// the limit-wait banner over the idle box. [`IdleWait::stand_down_on_limit`]
/// reads it.
///
/// The menu is read in BOTH of the forms the usage-limit scanner fires on:
/// the full "Stop and wait for limit to reset" option, and the bare `1. Stop`
/// option a usage-billed account or a `credits_required` rejection draws.
/// [`super::limit_reset::shows_rate_limit_menu`] reads both, and also decides
/// when the reset-continue sends its one `Esc`. Missing the bare form would
/// leave the catch-up waiting out its deadline against a menu whose hint the
/// scanner already fired and the claim refused (round-21 review R1). The bare
/// form is read once more here ([`super::usage_limit::limit_menu_stop`], over
/// the normalized [`super::usage_limit::bottom_rows_text`]) because
/// `shows_rate_limit_menu` refuses a screen that shows a busy marker anywhere,
/// and a marker quoted higher up the conversation must not hide the menu from
/// this wait.
pub(crate) fn screen_shows_limit_stop(screen: &crate::terminal::graceful_exit::ScreenText) -> bool {
    super::limit_reset::shows_rate_limit_menu(screen)
        || followup::screen_shows_limit_wait(screen)
        || super::usage_limit::limit_menu_stop(&super::output_scan::normalize(
            &super::usage_limit::bottom_rows_text(&screen.lines.join("\n")),
        ))
        .is_some()
}

/// What one grid read tells the watcher loop to do.
#[derive(Debug, PartialEq, Eq)]
enum IdleStep {
    Submit,
    StandDown,
    /// The pane shows a usage-limit stop and the wait stands down on one
    /// ([`IdleWait::stand_down_on_limit`]).
    LimitShown,
    /// Read again; carries why this read was not ready.
    Wait(String),
}

/// Pure: one rendered screen through [`probe_idle_prompt`] and the
/// [`ReadyDebounce`], under `wait`'s busy and limit policies.
///
/// The limit stop is tested only on a read the probe calls `NotYet`. The
/// measured `/rate-limit-options` menu always reads `NotYet` (numbered
/// options, its `Esc to cancel` hint, a `✻` row). The limit-wait banner as
/// modelled here (`… · esc to cancel`) reads `NotYet` too, because that hint
/// is dialog text near the cursor; a banner drawn WITHOUT it is unmeasured,
/// and over the idle box it would read `Ready` and be typed into. A `Ready`
/// screen — idle and submittable — whose output merely QUOTES the banner's
/// "continuing automatically at" is not a stop: ending the catch-up on it
/// would drop the tail (round-21 review R2).
fn idle_step(
    screen: crate::terminal::graceful_exit::ScreenText,
    debounce: &mut ReadyDebounce,
    wait: IdleWait,
) -> IdleStep {
    match probe_idle_prompt(&screen) {
        IdlePromptProbe::Busy if wait.stand_down_on_busy => IdleStep::StandDown,
        IdlePromptProbe::Busy => {
            debounce.reset();
            IdleStep::Wait("the session is mid-turn".to_string())
        }
        IdlePromptProbe::NotYet(why) => {
            debounce.reset();
            if wait.stand_down_on_limit && screen_shows_limit_stop(&screen) {
                return IdleStep::LimitShown;
            }
            IdleStep::Wait(why)
        }
        IdlePromptProbe::Ready if !debounce.settled(screen) => IdleStep::Wait(
            "idle prompt seen once; waiting for an identical second read".to_string(),
        ),
        IdlePromptProbe::Ready => IdleStep::Submit,
    }
}

/// The `last_refusal` of a wait that stood down on a usage-limit stop
/// ([`IdleWatchEnd::LimitShown`]).
pub(crate) const LIMIT_SHOWN_REFUSAL: &str =
    "the pane shows the CLI's usage-limit menu or limit-wait";

/// The idle watcher's read cadence and bound ([`IdleWait::NUDGE`]'s deadline).
const IDLE_WATCH_POLL: std::time::Duration = std::time::Duration::from_secs(3);
const IDLE_WATCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);

/// How one idle watch ([`watch_for_idle_prompt`]) ended.
#[derive(Debug, PartialEq, Eq)]
enum IdleWatchEnd {
    /// The pane is gone.
    Gone,
    /// The pane's child exited before painting its prompt — `Some(code)` when
    /// the exit waiter recorded one. Nothing will ever paint there.
    ChildExited(Option<i32>),
    /// The session is already working and the wait stands down on a busy
    /// session ([`IdleWait::stand_down_on_busy`]): no prompt is needed.
    Busy,
    /// The pane shows a usage-limit stop and the wait stands down on one
    /// ([`IdleWait::stand_down_on_limit`]).
    LimitShown,
    /// An idle prompt is up, but no `claude` reads the pane's terminal: the
    /// CLI exited and the prompt is its shell's
    /// ([`super::claude_live::PaneClaude::NotLive`]).
    ClaudeGone,
    /// The idle prompt is up and settled: submit now.
    Ready,
    /// Nothing submittable by the deadline; the last refusal.
    GaveUp(String),
}

/// The idle watcher's loop over an injected pane reader (`None` = the pane is
/// gone), so its arms are testable without a PTY. Reads every `poll`, the first
/// read one `poll` in, each through [`idle_step`] under `wait`'s busy policy,
/// for at most `wait.deadline`. A child that has EXITED ends the watch at once
/// with its exit code: on 2026-10-20 a resumed pane that exited 127 at 11:51:43
/// was read for the full bound and logged `never painted its idle prompt` at
/// 11:54:33, hiding the exit behind a give-up (plan
/// `2026-10-20-account-migration-respawn-dies-during-cli-reinstall-churn`).
async fn watch_for_idle_prompt<R>(
    mut read: R,
    poll: std::time::Duration,
    wait: IdleWait,
) -> IdleWatchEnd
where
    R: FnMut() -> Option<super::respawn_liveness::PaneReading>,
{
    let until = tokio::time::Instant::now() + wait.deadline;
    let mut debounce = ReadyDebounce::default();
    loop {
        tokio::time::sleep(poll).await;
        let Some(reading) = read() else {
            return IdleWatchEnd::Gone;
        };
        if let Some(code) = reading.exited {
            return IdleWatchEnd::ChildExited(code);
        }
        let refusal = match idle_step(reading.screen, &mut debounce, wait) {
            IdleStep::StandDown => return IdleWatchEnd::Busy,
            IdleStep::LimitShown => return IdleWatchEnd::LimitShown,
            IdleStep::Submit => return IdleWatchEnd::Ready,
            IdleStep::Wait(why) => why,
        };
        if tokio::time::Instant::now() >= until {
            return IdleWatchEnd::GaveUp(refusal);
        }
    }
}

/// [`watch_for_idle_prompt`], and once the prompt is settled, proof that a
/// `claude` reads it. A shell prompt drawn as `❯` (starship) with the cursor on
/// it passes every screen check, so a pane whose `claude` has just exited would
/// be typed into as a shell (plan
/// `2026-11-22-runner-terminal-pages-follow-ups`, Phase 8 item 4).
///
/// `live` is [`super::claude_live::pane_claude`] in production. It takes time,
/// so the pane is read once more after it, and only a prompt that is still
/// idle ends the watch [`IdleWatchEnd::Ready`]. A process table that could not
/// be read is no answer: the watch goes on until its deadline and then gives
/// up. Where the platform can never answer (macOS), the screen decides alone,
/// as it did before this check.
async fn watch_for_live_idle_prompt<R, L, LF>(
    mut read: R,
    mut live: L,
    poll: std::time::Duration,
    wait: IdleWait,
) -> IdleWatchEnd
where
    R: FnMut() -> Option<super::respawn_liveness::PaneReading>,
    L: FnMut() -> LF,
    LF: std::future::Future<Output = super::claude_live::PaneClaude>,
{
    use super::claude_live::PaneClaude;
    let until = tokio::time::Instant::now() + wait.deadline;
    loop {
        let left = IdleWait {
            deadline: until.saturating_duration_since(tokio::time::Instant::now()),
            ..wait
        };
        match watch_for_idle_prompt(&mut read, poll, left).await {
            IdleWatchEnd::Ready => {}
            end => return end,
        }
        let unread = match live().await {
            PaneClaude::Live | PaneClaude::NoAnswerHere => None,
            PaneClaude::NotLive => return IdleWatchEnd::ClaudeGone,
            PaneClaude::Unreadable(why) => Some(why),
        };
        let refusal = match unread {
            Some(why) => format!("could not tell whether a claude reads the pane: {why}"),
            None => {
                let Some(reading) = read() else {
                    return IdleWatchEnd::Gone;
                };
                if let Some(code) = reading.exited {
                    return IdleWatchEnd::ChildExited(code);
                }
                match probe_idle_prompt(&reading.screen) {
                    IdlePromptProbe::Ready => return IdleWatchEnd::Ready,
                    IdlePromptProbe::Busy if wait.stand_down_on_busy => return IdleWatchEnd::Busy,
                    IdlePromptProbe::Busy => "the session is mid-turn".to_string(),
                    IdlePromptProbe::NotYet(why) => why,
                }
            }
        };
        if tokio::time::Instant::now() >= until {
            return IdleWatchEnd::GaveUp(refusal);
        }
    }
}

/// Pure: what a watch that ended without a prompt to type into reports.
/// `None` for [`IdleWatchEnd::Ready`]: the caller submits, and reports how
/// that went.
fn unsubmitted_outcome(end: &IdleWatchEnd) -> Option<IdlePromptOutcome> {
    match end {
        IdleWatchEnd::Ready => None,
        IdleWatchEnd::Gone | IdleWatchEnd::ChildExited(_) | IdleWatchEnd::ClaudeGone => {
            Some(IdlePromptOutcome::TerminalGone)
        }
        IdleWatchEnd::Busy => Some(IdlePromptOutcome::AlreadyBusy),
        IdleWatchEnd::LimitShown => Some(IdlePromptOutcome::GaveUp {
            last_refusal: LIMIT_SHOWN_REFUSAL.to_string(),
        }),
        IdleWatchEnd::GaveUp(last_refusal) => Some(IdlePromptOutcome::GaveUp {
            last_refusal: last_refusal.clone(),
        }),
    }
}

/// The generalized idle-watcher: wait for the CLI to paint its idle prompt
/// and prove that the CLI is what reads it ([`watch_for_live_idle_prompt`]),
/// then submit `prompt` once, and say how it ended — so a caller can tell
/// submitted from gave-up.
///
/// One watcher for every caller — the migration's continue nudge and
/// transcript-tail catch-up ([`followup`]), the usage-limit reset-continue
/// ([`prompt_when_idle_outcome`], [`super::limit_reset`]) and the respawn
/// receiver's coord `initial_prompt` ([`spawn_prompt_when_idle`]) — so they
/// never drift. `label` only names the caller in the log lines.
pub(crate) async fn prompt_when_idle(
    terminal_id: &str,
    prompt: &str,
    label: &'static str,
    wait: IdleWait,
) -> IdlePromptOutcome {
    use tauri::Manager;
    let session_now = || {
        let app = crate::tauri_app_handle::current()?;
        let tm = app.try_state::<std::sync::Arc<crate::terminal::TerminalManager>>()?;
        tm.get(terminal_id)
    };
    let end = watch_for_live_idle_prompt(
        || {
            let session = session_now()?;
            Some(super::respawn_liveness::PaneReading {
                exited: (!session.is_alive()).then(|| session.exit_code()),
                screen: session.grid_screen(),
            })
        },
        || super::claude_live::pane_claude(session_now().and_then(|s| s.child_pid())),
        IDLE_WATCH_POLL,
        wait,
    )
    .await;
    let Some(outcome) = unsubmitted_outcome(&end) else {
        // Ready: type it.
        let Some(session) = session_now() else {
            info!(
                terminal_id,
                label, "prompt-when-idle: terminal gone — standing down"
            );
            return IdlePromptOutcome::TerminalGone;
        };
        // `submit_prompt` reports the neutralized body (fee48d4c).
        return match session.submit_prompt(
            prompt,
            crate::terminal::session::PtyWriteCaller::AccountMigration,
        ) {
            Ok(_) => {
                info!(terminal_id, label, "prompt-when-idle submitted");
                // Anything the pane renders after a RUNNER submission is
                // the session working, not the transcript replaying: lift
                // a migration's replay guard from the next scan on (no-op
                // for a pane without one).
                crate::terminal::migration_handoff::note_runner_submission(terminal_id);
                IdlePromptOutcome::Submitted
            }
            Err(e) => {
                warn!(terminal_id, label, error = %e, "prompt-when-idle submit failed");
                IdlePromptOutcome::SubmitFailed(e)
            }
        };
    };
    match end {
        IdleWatchEnd::Gone => info!(
            terminal_id,
            label, "prompt-when-idle: terminal gone — standing down"
        ),
        IdleWatchEnd::ChildExited(exit_code) => warn!(
            terminal_id,
            label,
            ?exit_code,
            "prompt-when-idle: the pane's child exited before painting its idle prompt — standing down"
        ),
        IdleWatchEnd::ClaudeGone => warn!(
            terminal_id,
            label,
            "prompt-when-idle: a prompt is up but no claude reads the pane (it exited to its shell) — nothing typed"
        ),
        IdleWatchEnd::Busy => info!(
            terminal_id,
            label, "prompt-when-idle: session already working — no prompt needed"
        ),
        IdleWatchEnd::LimitShown => warn!(
            terminal_id,
            label,
            "prompt-when-idle: the pane shows the CLI's usage-limit menu or limit-wait — not waiting on it"
        ),
        IdleWatchEnd::GaveUp(last_refusal) => warn!(
            terminal_id,
            label,
            wait_s = wait.deadline.as_secs(),
            %last_refusal,
            "prompt-when-idle: no idle prompt with a live claude behind it within the wait — giving up"
        ),
        IdleWatchEnd::Ready => {}
    }
    outcome
}

/// [`prompt_when_idle`] under the [`IdleWait::NUDGE`] policy (~3 min, standing
/// down on a busy session) — the usage-limit reset-continue's door
/// ([`super::limit_reset`]), which dedups on the answer.
pub(crate) async fn prompt_when_idle_outcome(
    terminal_id: &str,
    prompt: &str,
    label: &'static str,
) -> IdlePromptOutcome {
    prompt_when_idle(terminal_id, prompt, label, IdleWait::NUDGE).await
}

/// [`prompt_when_idle`] detached, with the [`IdleWait::NUDGE`] policy — the
/// respawn receiver ([`crate::session::respawn`]) delivers coord's optional
/// `initial_prompt` through it.
///
/// `claim` is the receiver's own in-flight claim on the session, handed over
/// with no gap and held until the watch has ended: released earlier, the
/// first-sight check could start a reset-continue on this pane while the
/// prompt still waits to be typed, and both would submit. Once it is released
/// the pane is made due for a rescan ([`hold_claim_through`]).
pub(crate) fn spawn_prompt_when_idle(
    terminal_id: String,
    prompt: String,
    label: &'static str,
    claim: crate::session::in_flight::SessionInFlight,
) {
    let watched = terminal_id.clone();
    tauri::async_runtime::spawn(hold_claim_through(
        terminal_id,
        claim,
        async move {
            prompt_when_idle(&watched, &prompt, label, IdleWait::NUDGE).await;
        },
        crate::terminal::usage_limit::mark_due,
    ));
}

/// Hold `claim` through `work`, release it, then run `on_release` with the
/// pane's terminal id — production passes
/// [`crate::terminal::usage_limit::mark_due`]. A usage-limit hint that fired
/// while the claim was held was refused and is not re-sent for a frozen
/// screen, so the pane is rescanned; released FIRST, so that rescan's hint is
/// not refused by this claim. The migration's follow-up does the same around
/// its delta-sync gate ([`followup`]).
async fn hold_claim_through(
    terminal_id: String,
    claim: crate::session::in_flight::SessionInFlight,
    work: impl std::future::Future<Output = ()>,
    on_release: impl FnOnce(&str),
) {
    work.await;
    drop(claim);
    on_release(&terminal_id);
}

/// One resumed-Claude PTY spawn, described.
///
/// The parameter block for [`spawn_resumed_pane`], which is the shipped
/// `claude --permission-mode bypassPermissions --resume <sid>` respawn — step 3
/// of [`confirm_migration`], lifted out verbatim so the cross-machine respawn
/// receiver (`crate::session::respawn`) reuses it rather than growing a second,
/// drifting copy of the launch-spec + capture-hint wiring.
pub(crate) struct ResumeSpawn<'a> {
    /// The ABSOLUTE `claude` the PTY child execs — resolved by the caller's
    /// async pre-step (the migration's CLI hold,
    /// [`super::cli_availability::launch_with_hold`]; the resume door's and the
    /// respawn receiver's [`crate::claude_cli_spawn::resolve_resume_claude_bin`]),
    /// which never yields the bare name (a bare name lands on the identity shim, whose
    /// fall-through exits 127 while the CLI is mid-reinstall).
    pub claude_bin: String,
    /// The Claude session id to `--resume`. NEVER synthesized: a caller with
    /// no id must fail rather than invent one.
    pub claude_session_id: &'a str,
    /// The session's working dir — both the PTY cwd and the transcript
    /// resolver's project path.
    pub working_dir: &'a str,
    /// The session's last real model, sniffed by the CALLER off the source
    /// transcript ([`transcript_last_model`] on the blocking pool, or
    /// [`sniff_transcript_model`] from an async worker), so `--resume` does not
    /// silently drop to the target account's default model. `None` (a missing
    /// or unreadable transcript) omits `--model`. Sniffed by the caller, not
    /// here, because this seam runs inline on an async worker and the sniff is
    /// a blocking whole-file read.
    pub model: Option<String>,
    /// `CLAUDE_CONFIG_DIR` for the new PTY — the TARGET account's dir. It also
    /// keeps the durable restore record consistent (the record stores the dir
    /// the session actually launched under).
    pub config_dir: &'a str,
    pub title: String,
    pub page_id: String,
    pub zone_index: i32,
    /// Work unit the resumed session belongs to, carried onto the new coord
    /// session's intent. `None` on the migration path (which keeps the coord
    /// row it already had).
    pub work_unit_slug: Option<String>,
    /// Correlation topic carried onto the new coord session's intent.
    pub correlation_topic: Option<String>,
    /// `intent.repo` for the new coord session. `None` leaves it unset — the
    /// PTY cwd is `working_dir` either way.
    pub intent_repo: Option<String>,
    /// Coord lineage to stamp on the new coord session row, when this respawn
    /// continues a known coord session. `None` = no lineage claim (the
    /// account-migration path, whose coord row is the same session moving).
    pub coord_lineage: Option<crate::commands::terminal::CoordSessionLineage>,
    /// Forwarded to the spawn-time resource gate. See the two call sites — they
    /// answer it differently and each says why.
    pub resource_override: bool,
    /// The gate continuation this respawn is carrying, when the session being
    /// resumed WAS one. Injects `QONTINUI_GATE_ID` /
    /// `QONTINUI_GATE_DEVICE_ID` into the new PTY so the resumed session can
    /// still report its own work outcome.
    ///
    /// `None` on the cross-machine respawn receiver, whose source session's
    /// continuation registration lives on a different device entirely.
    pub gate_identity: Option<crate::commands::terminal::GateIdentity>,
    /// Why this pane is being spawned — decides whether its tab is selected
    /// (`terminal-created` `surface`, [`crate::terminal::focus_coalescer`]).
    pub origin: crate::coord_drain_state::SpawnOrigin,
    /// The tenant whose cached policy body the respawn's system-prompt file
    /// composes: what [`crate::mcp::policy_tenant::new_session_policy_tenant`]
    /// resolved for `working_dir`, awaited by the caller because this function
    /// is synchronous (plan
    /// `2026-11-13-runner-policy-injection-uses-the-device-default-tenant-not-the-sessions`
    /// Design §6). `None` composes no body — never the device default's.
    pub policy_tenant: Option<uuid::Uuid>,
}

/// [`transcript_last_model`] off the async worker. It reads the WHOLE
/// transcript with blocking `std::fs` I/O, which must not stall a tokio worker
/// (a long session's transcript runs to megabytes). Only the read goes to the
/// blocking pool, never the PTY spawn: a read orphaned by a cancelled caller
/// creates nothing, while a spawn orphaned the same way would create a pane the
/// respawn's close hold never learns about. A join failure reads as no model,
/// which omits `--model` exactly as an unreadable transcript does.
pub(crate) async fn sniff_transcript_model(path: std::path::PathBuf) -> Option<String> {
    tokio::task::spawn_blocking(move || transcript_last_model(&path))
        .await
        .ok()
        .flatten()
}

/// Why nothing can be done about a usage limit at all, from settings alone —
/// known synchronously, so a failure can be announced as manual up front
/// instead of after an asynchronous confirm. `Ok` when the hint path may
/// migrate the session, or continue it in place once the limit resets.
pub(crate) fn migration_unavailable() -> Result<(), &'static str> {
    let switches = super::limit_hint::hint_switches(&crate::settings::get_ai_settings().claude_cli);
    migration_precondition(
        switches.auto_migrate,
        switches.auto_continue,
        crate::settings::get_claude_config_dirs().len(),
    )
}

/// [`migration_unavailable`]'s decision. Pure. With the reset-continue on, one
/// account is enough: the session goes on in place when its limit resets.
pub(crate) fn migration_precondition(
    auto_migrate: bool,
    auto_continue: bool,
    accounts: usize,
) -> Result<(), &'static str> {
    if auto_continue {
        return Ok(());
    }
    if !auto_migrate {
        return Err("auto-migration disabled");
    }
    if accounts < 2 {
        return Err("fewer than two accounts"); // nothing to migrate to
    }
    Ok(())
}

/// Spawn `claude --permission-mode bypassPermissions [--model m] --resume <sid>`
/// in a fresh PTY pinned to `spec.config_dir`, tracked in the lifecycle store
/// and mirrored into coord. Returns the new pane with its launch evidence
/// ([`super::respawn_launch::SpawnedPane`]: its `created_at`, and whether the
/// argv carried the `--settings` hook carrier).
///
/// Same resume form the boot-restore path uses (post-#547): bypassPermissions
/// so the resumed session doesn't wedge on its first tool-approval prompt with
/// nobody watching.
///
/// The account pin is threaded through `capture_hint.config_dir`, which is BOTH
/// the `CLAUDE_CONFIG_DIR` handed to the PTY and the dir recorded on the durable
/// restore record — deliberately one value, so a restore cannot resurrect the
/// session under a different account than it ran on. It is never a
/// `switch_claude_account` mutation, which would leak this one spawn's account
/// choice into every later spawn on the box.
pub(crate) fn spawn_resumed_pane(
    app: &tauri::AppHandle,
    terminal_manager: &std::sync::Arc<crate::terminal::TerminalManager>,
    session_registry: &std::sync::Arc<crate::session::SessionRegistry>,
    spec: ResumeSpawn<'_>,
) -> Result<super::respawn_launch::SpawnedPane, String> {
    let model = spec.model;
    // Compose the respawn argv through the shared launch seam so the operator's
    // global + per-account (destination) launch flags layer onto the required
    // resume flags. `permission = BypassPermissions` preserves today's emitted
    // `--permission-mode bypassPermissions`. The #782 transcript-sniffed model is
    // fed as `spec.model`, so it wins over any template `--model` and the session
    // keeps its actual model across the hop. `resume_id` names the exact session
    // id. With no operator config the argv is the historical hand-built
    // `claude --permission-mode bypassPermissions [--model m] --resume <id>`
    // plus the `--settings <hook file>` pair below.
    let launch_cfg =
        crate::session::launch_spec::LaunchConfig::from_settings(Some(spec.config_dir));
    let prompt_carrier =
        crate::session::spawn_prompt::resolve_system_prompt_carrier(None, spec.policy_tenant);
    // A migrated GATE continuation keeps its Stop-armed carrier.
    let hook_args = crate::session::claude_hook::spawn_settings_args(spec.gate_identity.is_some());
    let (command, carried_settings) = resume_command_with_evidence(hook_args, |hook_args| {
        resume_respawn_argv(
            // The ABSOLUTE binary — see `resume_respawn_argv` for why the bare
            // `claude_bin_path()` cannot be the PTY child's program on Windows.
            // The caller resolves it (the migration through its CLI hold, the
            // resume door and respawn receiver through `resolve_resume_claude_bin`)
            // rather than this sync seam.
            &spec.claude_bin,
            spec.claude_session_id,
            model,
            &launch_cfg,
            // The hook carrier, spelled out because this respawn execs the
            // resolved binary DIRECTLY — the identity shim,
            // which is what appends `--settings` for a PATH-resolved `claude`,
            // is not in this chain. Without it the migrated session runs with no
            // `SessionStart` hook, and `SessionStart` on a `--resume` is exactly
            // when the policy injection matters most: the session carries its
            // old context but not the policies as they now stand
            // ([`crate::mcp::policy_context`]). Empty on a materialize failure
            // ⇒ no flag, which is the pre-existing behaviour.
            //
            // Plus the policy body at spawn (plan
            // `2026-09-15-runner-policy-injection-off-sessionstart-hook-channel`):
            // this respawn has no briefing, so it carries a BODY-ONLY composed
            // file when `spec.policy_tenant`'s cache exists, and nothing otherwise.
            resume_respawn_extra_required(hook_args, prompt_carrier.as_ref()),
        )
    });
    let capture_hint = crate::commands::terminal::SessionCaptureHint {
        config_dir: Some(spec.config_dir.to_string()),
        working_dir: spec.working_dir.to_string(),
        title: spec.title.clone(),
        // `--resume` does not re-pass `--name`; the name persists via the transcript.
        spawn_name: None,
        page_id: Some(spec.page_id.clone()),
        // `--resume <id>` names the exact session id → synchronous pinned
        // record (same row, new terminal/account/zone) + verification arm.
        claude_session_id: Some(spec.claude_session_id.to_string()),
        zone_index: Some(spec.zone_index),
        // The caller's `origin` (`spawn_origin` below) decides whether the
        // resumed pane reads operator or autonomous — the webview's command
        // passes OperatorTerminal, a proxied migration Unknown, the automatic
        // one Respawn. Don't force the agent identity onto an unknown session.
        inject_agent_git_identity: false,
        // Carried, not re-claimed: an account migration moves the SAME session
        // to a new PTY, so the gate it was spawned for is still the gate it
        // must answer. Dropping it here would leave the resumed session unable
        // to report `work_completed` for work it goes on to finish.
        gate_identity: spec.gate_identity,
        spawn_origin: spec.origin,
        coord_lineage: spec.coord_lineage,
        // From the SAME carrier the argv above was built from — withheld when
        // an operator template put a replacement prompt in that argv.
        policy_delivery: crate::session::spawn_prompt::delivery_unless_replacement(
            prompt_carrier.as_ref().and_then(|c| c.policy_delivery()),
            &command,
        ),
    };
    let (terminal_id, _coord_session_id) =
        crate::commands::terminal::create_tracked_terminal_session_backend(
            terminal_manager,
            session_registry,
            app.clone(),
            spec.title,
            spec.working_dir.to_string(),
            spec.work_unit_slug,
            spec.correlation_topic,
            spec.intent_repo,
            Some(command),
            None,
            capture_hint,
            Some(spec.page_id),
            spec.resource_override,
        )
        .map_err(String::from)?;
    // Every caller (the account migration, the resume door, the respawn
    // receiver) re-opens an EXISTING session on a pane it creates, which the
    // ordinary open leaves unmarked. The pane was spawned for this session, so
    // the session's own spawn facts stand as the pane's donor facts (review
    // r11 A9, r12 A1). Belt and braces (review r13 A3): the spawn seam has
    // already marked it, because this argv names the id with `--resume`
    // (`pinned_from_argv`); repeating the mark here keeps the three respawn
    // paths' donor independent of the seam's argv parse, and is a no-op that
    // returns true when the seam's mark stands.
    {
        use tauri::Manager;
        if let Some(store) = app
            .try_state::<std::sync::Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
        {
            crate::commands::terminal::mark_spawned_pane_native(
                store.inner(),
                spec.claude_session_id,
                &terminal_id,
                "spawn_resumed_pane",
            );
        }
    }
    let created_at_ms = terminal_manager
        .get(&terminal_id)
        .and_then(|session| i64::try_from(session.info().created_at).ok());
    Ok(super::respawn_launch::SpawnedPane {
        terminal_id,
        created_at_ms,
        carried_settings,
    })
}

/// The full PTY-child argv of the `--resume` respawn. With no operator launch
/// template it is `[<claude_bin>, --permission-mode bypassPermissions,
/// [--model m], --resume <sid>, <extra_required…>]`; template flags land
/// between `--resume` and the tail (`compose_flags` step 4). Pure — the head
/// is whatever the caller passes — so the argv is assertable without a PTY
/// and without reading process-global env.
///
/// `claude_bin` MUST be the ABSOLUTE binary
/// ([`crate::agent_runtime::resolve_claude_bin`]), never the bare
/// `claude_bin_path()`. This argv becomes the PTY child's program
/// (`Some([program, args…])` → portable-pty `CommandBuilder::new(program)` →
/// Windows `CreateProcessW`), and a bare `claude` is searched against the
/// CHILD's PATH — where the always-on identity-shim dir is prepended — and
/// lands on the EXTENSIONLESS shim script, which `CreateProcessW` refuses with
/// `%1 is not a valid Win32 application (os error 193)`. Measured 2026-09-18:
/// three usage-limit migrations each closed the source terminal (the
/// pre-reorder `migrate_session` closed BEFORE it respawned) and then failed
/// at the respawn, so the pane vanished with nothing in its place (two more of
/// the same shape the day before). Same resolver the condition-check / gate-continuation PTY spawns
/// use.
///
/// Consequence worth knowing off Windows, where the extensionless shim was
/// launchable and this respawn used to go THROUGH it: the shim's `--resume`
/// branch also appended `--mcp-config $QONTINUI_MCP_CONFIG` and fired its
/// beacon. Execing the absolute binary drops both, exactly as the
/// gate-continuation direct spawn already does; `--settings` is covered by
/// `extra_required`, and a cwd that declares coord-mcp (every allocated
/// worktree) needs no injection.
///
/// `resolve_claude_bin` does blocking filesystem stats, so it is not called
/// here: every caller of [`spawn_resumed_pane`] resolves first, off the async
/// worker — the migration through its CLI hold
/// ([`super::cli_availability::launch_with_hold`]), the resume door and the
/// respawn receiver through [`crate::claude_cli_spawn::resolve_resume_claude_bin`].
fn resume_respawn_argv(
    claude_bin: &str,
    claude_session_id: &str,
    model: Option<String>,
    launch_cfg: &crate::session::launch_spec::LaunchConfig,
    extra_required: Vec<String>,
) -> Vec<String> {
    crate::session::launch_spec::render_argv(
        &crate::session::launch_spec::LaunchSpec {
            permission: crate::session::launch_spec::PermissionMode::BypassPermissions,
            resume_id: Some(claude_session_id.to_string()),
            model,
            extra_required,
            ..Default::default()
        },
        launch_cfg,
        claude_bin,
    )
}

/// The verbatim `extra_required` tail of the `--resume` respawn: the hook
/// carrier's `--settings` pair, then the system-prompt carrier's pair when
/// there is one. Pure, so the argv shape is assertable without a PTY.
fn resume_respawn_extra_required(
    settings_args: Vec<String>,
    carrier: Option<&crate::session::spawn_prompt::SystemPromptCarrier>,
) -> Vec<String> {
    let mut out = settings_args;
    if let Some(carrier) = carrier {
        out.extend(carrier.argv());
    }
    out
}

/// The respawn's argv, built by `build_argv` from the runner's hook carrier
/// args, and the launch evidence plan
/// `2026-11-10-migration-holds-for-missing-claude-cli` D4 reads from the same
/// spawn ([`super::respawn_launch::SpawnedPane::carried_settings`]): whether
/// those hook args were non-empty. Never read off the built argv, where an
/// operator launch template's `--settings` (which carries no runner hook)
/// would pass for one.
fn resume_command_with_evidence(
    hook_args: Vec<String>,
    build_argv: impl FnOnce(Vec<String>) -> Vec<String>,
) -> (Vec<String>, bool) {
    let carried_settings = !hook_args.is_empty();
    (build_argv(hook_args), carried_settings)
}

/// Migrate `record`'s session from `src_config_dir` to `dst_config_dir`: the
/// blocking prefix ([`prepare_migration`] — carry, trust, re-check) on the
/// blocking pool, then the respawn-and-prove half ([`confirm_migration`]) on
/// the async runtime, because proving the resumed CLI alive is minutes of
/// polling, not work.
///
/// The prefix is synchronous file and process work, and since the `<sid>/`
/// carry it can copy a whole session directory, which for a long fan-out can
/// be many files. A usage limit is per account, so every session on that
/// account migrates at about the same moment; run inline, each of those would
/// hold a tokio worker for the length of its copy. Both async callers (the
/// usage-limit hint and the manual Tauri command) go through here.
///
/// The whole migration runs under the session's in-flight guard
/// ([`begin_migration`], a claim in the ONE shared registry,
/// [`crate::session::in_flight`]): a second concurrent mover of the same
/// session, or one whose view of the session is stale, is refused
/// ([`MigrateError::Refused`]) before anything is read or written. The guard
/// moves into the blocking task for the prefix and comes BACK with its output
/// ([`run_migration_guarded`]), then is held across the liveness proof and
/// its retries or rollback — so `poll-dead` cannot close the row mid-proof
/// (the lifecycle poll holds an in-flight session) and no resume door or
/// respawn receiver can move the session concurrently. A future dropped while
/// the prefix runs releases the guard when the prefix ends; one dropped BEFORE
/// the blocking task is spawned drops the guard with it; one dropped during
/// the proof releases it at once, and the lifted continuation registration is
/// re-pinned onto the old terminal ([`super::respawn_liveness::OwedSettle`]).
///
/// With `auto_continue_after_migration` on, a proven migration hands the
/// guard to its detached follow-up ([`followup`]), which holds it until its
/// continue nudge and transcript catch-up have ended — a reset-continue or a
/// second hop typing into the pane meanwhile would put two prompts in it. So
/// there a second hop waits for the follow-up; a nudge reported stalled skips
/// the catch-up's long wait, which keeps that short for a destination that
/// ran dry too. With it off, the guard is released when [`confirm_migration`]
/// returns, while the detached step-4b delta sync may still be waiting for
/// the old writer to exit. The sync needs no guard for safety — it only
/// writes a destination still exactly as its carry left it. It does not make
/// a fast second hop converge: its late writes
/// reach the next account only if they land before that hop's carry or sync
/// walks its source, and otherwise stay on the intermediate account until a
/// later migration or respawn picks them up. See the module doc.
pub(crate) async fn migrate_session_off_runtime(
    app: &tauri::AppHandle,
    record: &TerminalSessionRecord,
    src_config_dir: &str,
    dst_config_dir: &str,
    origin: crate::coord_drain_state::SpawnOrigin,
    // The old pane's `claude`, identified BEFORE anything is closed: the
    // detached delta sync waits for exactly this process to leave the table.
    // Taken by [`resolve_migration_subject`] from the same look that
    // resolved the identity, and re-taken under the in-flight guard
    // ([`settle_old_writer`]).
    old_writer: Option<ProcIdentity>,
) -> Result<MigrationOutcome, MigrateError> {
    use tauri::Manager;
    let store = app
        .try_state::<std::sync::Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
        .ok_or_else(|| MigrateError::Failed("SessionLifecycleStore not managed".to_string()))?
        .inner()
        .clone();
    let (app_owned, record_owned) = (app.clone(), record.clone());
    let (src, dst) = (src_config_dir.to_string(), dst_config_dir.to_string());
    let result = async {
        let (in_flight, (prepared, old_writer)) = run_migration_guarded(
            || {
                begin_migration(record, src_config_dir, || {
                    store.get(&record.claude_session_id)
                })
            },
            // Re-take the old pane's `claude` anchor UNDER the guard (as main
            // did before the identity proof moved its first read earlier): a
            // `claude` relaunched in the pane between the identity look and
            // the guard would otherwise leave the delta sync keyed to a pid
            // that is already gone. [`settle_old_writer`] refuses a changed
            // anchor before anything is carried.
            || old_pane_claude_now(app, &record.terminal_id),
            move |now_writer| {
                let old_writer =
                    settle_old_writer(&record_owned.claude_session_id, old_writer, now_writer)
                        .map_err(MigrateError::Refused)?;
                prepare_migration(&app_owned, &record_owned, &src, &dst)
                    .map(|prepared| (prepared, old_writer))
            },
        )
        .await?;
        confirm_migration(
            app,
            record,
            src_config_dir,
            dst_config_dir,
            prepared,
            old_writer,
            in_flight,
            origin,
        )
        .await
    }
    .await;
    result.inspect_err(|e| {
        if let MigrateError::Refused(refusal) = e {
            info!(session = %record.claude_session_id, %refusal, "session migration refused");
        }
    })
}

/// The guard-holding shape of [`migrate_session_off_runtime`]'s prefix, free
/// of the app handle so it is testable: take the in-flight slot (`begin`), run
/// the async `prepare`, then run `work` on the blocking pool with the guard
/// moved into it, and hand the guard BACK with `work`'s output so the caller
/// keeps holding it. The guard is a local of this future until that spawn, so
/// dropping the future at any await before it releases the slot; after it,
/// the blocking task owns the guard until `work` ends — and releases it there
/// when `work` fails, or when nobody is left to take it back.
async fn run_migration_guarded<B, P, PF, W, T, E>(
    begin: B,
    prepare: P,
    work: W,
) -> Result<(MigrationInFlight, T), MigrateError>
where
    B: FnOnce() -> Result<MigrationInFlight, MigrationRefusal>,
    P: FnOnce() -> PF,
    PF: std::future::Future,
    PF::Output: Send + 'static,
    W: FnOnce(PF::Output) -> Result<T, E> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
    MigrateError: From<E>,
{
    let in_flight = begin().map_err(MigrateError::Refused)?;
    let prepared = prepare().await;
    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        work(prepared).map(|out| (in_flight, out))
    })
    .await
    .map_err(|e| MigrateError::Failed(format!("migration task did not complete: {e}")))?
    .map_err(MigrateError::from)
}

/// The old pane's `claude` anchor ([`pane_claude_anchor`]) as a FRESH look
/// reads it now — the re-read [`migrate_session_off_runtime`] takes under the
/// in-flight guard. `None` when the pane, its root pid or its anchor cannot be
/// resolved.
async fn old_pane_claude_now(app: &tauri::AppHandle, terminal_id: &str) -> Option<ProcIdentity> {
    use tauri::Manager;
    let manager = app
        .try_state::<std::sync::Arc<crate::terminal::TerminalManager>>()?
        .inner()
        .clone();
    let root = manager.get(terminal_id)?.pane_root_pid()?;
    let look = crate::terminal::graceful_exit::PaneLook::take_fresh(&[root]).await;
    pane_claude_anchor(&look, root)
}

/// Pure: the writer anchor the migration keys its delta sync to, from the one
/// the identity proof took (`proven`) and the one re-read under the in-flight
/// guard (`now`).
///
/// - Both read and DIFFERENT: a `claude` was relaunched in the pane after the
///   proof. Its session is not the proven one, and `proven` is already gone —
///   refused ([`MigrationRefusal::WriterChanged`]), nothing carried.
///   "Different" is decided as [`crate::terminal::graceful_exit::alive_in`]
///   decides a reuse: different pids, or the same pid with two KNOWN (`> 0`)
///   start times that differ. The same pid with either start unknown (`0`)
///   cannot be ruled the same process or another, so it is not a relaunch
///   and `proven` is kept (round-20 review A2) — as whichever of the two
///   carries a KNOWN start: a `proven` whose start read `0` gives way to a
///   same-pid `now` whose start is known, so a later
///   [`crate::terminal::graceful_exit::alive_in`] can still detect pid reuse
///   (round-21 review R5).
/// - `proven` read, `now` not: kept. An unreadable or undecided re-read is
///   UNKNOWN, not "gone"; and if the process really exited, the sync finds it
///   gone at once, which is correct.
/// - `proven` not read: `now` stands (whatever it is) — the anchor taken under
///   the guard, exactly as main took it.
fn settle_old_writer(
    session: &str,
    proven: Option<ProcIdentity>,
    now: Option<ProcIdentity>,
) -> Result<Option<ProcIdentity>, MigrationRefusal> {
    match (proven, now) {
        (Some(was), Some(now)) if writer_changed(was, now) => {
            Err(MigrationRefusal::WriterChanged {
                session: session.to_string(),
                was: was.pid,
                now: now.pid,
            })
        }
        (Some(was), Some(now)) if was.started_at <= 0 && now.started_at > 0 => Ok(Some(now)),
        (Some(was), _) => Ok(Some(was)),
        (None, now) => Ok(now),
    }
}

/// Pure: `now` is provably another process than `was` — different pids, or
/// the same pid with both start times known (`> 0`) and different. An unknown
/// start time never proves a relaunch ([`settle_old_writer`]).
fn writer_changed(was: ProcIdentity, now: ProcIdentity) -> bool {
    was.pid != now.pid
        || (was.started_at > 0 && now.started_at > 0 && was.started_at != now.started_at)
}

/// The oldest live `claude` under `root` in `look` — an image-proven one, or a
/// pid Claude Code's session registry names whatever its image, so an
/// npm-installed `claude` (`node … cli.js`) is the old writer too. `None` for
/// an unreadable table, for no `claude`, and for an UNDECIDED anchor (a pid
/// the registry could not settle may be the older `claude`): an unresolved
/// anchor names no writer, so the post-exit top-up migrates nothing from it.
/// The migration takes it with the identity
/// ([`crate::terminal::migration_identity::resolve_migration_identity`]) and
/// again under its in-flight guard ([`old_pane_claude_now`],
/// [`settle_old_writer`]).
pub(crate) fn pane_claude_anchor(
    look: &crate::terminal::graceful_exit::PaneLook,
    root: u32,
) -> Option<ProcIdentity> {
    if look.snapshot().is_unknown() {
        return None;
    }
    let (pid, started_at) = look.claude_anchor(root).ok()??;
    Some(ProcIdentity { pid, started_at })
}

/// The session a migration acts on, as the provider's registry proves it.
pub(crate) struct MigrationSubject {
    /// The lifecycle record to migrate — already corrected to the provider's
    /// id on `Rebound`.
    pub record: TerminalSessionRecord,
    /// The account to migrate OUT of: the registry row's (in the roster's
    /// spelling), or the record's on the operator's unresolved fallback.
    pub src_config_dir: String,
    /// The old pane's `claude` anchor, for the post-close delta sync.
    pub old_writer: Option<ProcIdentity>,
    /// How the identity was settled, in words — returned by the operator's
    /// command so a migration of an unverified identity says so.
    pub identity_note: String,
    /// On `Rebound`, the record's (old) id: `record` is the correction, NOT
    /// yet written; see [`Self::commit_correction`].
    pub rebound_from: Option<String>,
}

impl MigrationSubject {
    /// Write a `Rebound` correction to the lifecycle store (no-op otherwise).
    ///
    /// Deferred to the caller rather than done while resolving, so the
    /// automatic path writes it only once the exhaustion probe has confirmed
    /// the hint: an unconfirmed hint (quoted text, a replayed banner) changes
    /// nothing. It must still precede [`migrate_session_off_runtime`], since
    /// `begin_migration` re-reads the record by its (new) id.
    pub(crate) fn commit_correction(
        &self,
        store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    ) {
        let Some(from) = &self.rebound_from else {
            return;
        };
        store.record_open(self.record.clone());
        warn!(
            terminal_id = %self.record.terminal_id,
            record_session = %from,
            provider_session = %self.record.claude_session_id,
            account = %self.src_config_dir,
            "account migration: the pane runs a different session than its record — record corrected from the provider's live registry, migrating the provider's id"
        );
    }
}

/// Resolve which session `record`'s pane provably runs (plan
/// `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`
/// Phase 3) and decide what the migration does with it — the step both async
/// callers of [`migrate_session_off_runtime`] take before its in-flight guard
/// and the continuation GUARD window.
///
/// `Err(reason)` is a refusal; `reason` is the typed skip reason
/// (`session-live-in-another-process(pid N)` / `identity-unresolved(<why>)`).
/// On `Rebound` the returned record is the correction (authoritative origin,
/// the new id's transcript proven to exist), which the caller writes with
/// [`MigrationSubject::commit_correction`] before migrating, so the respawn's
/// re-key lands on the right row. Nothing is written here.
pub(crate) async fn resolve_migration_subject(
    app: &tauri::AppHandle,
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    record: &TerminalSessionRecord,
    trigger: MigrationTrigger,
) -> Result<MigrationSubject, String> {
    use tauri::Manager;
    let pane_root = app
        .try_state::<std::sync::Arc<crate::terminal::TerminalManager>>()
        .and_then(|m| m.inner().get(&record.terminal_id))
        .and_then(|session| session.pane_root_pid());
    let (identity, old_writer) =
        resolve_migration_identity(pane_root, &record.claude_session_id).await;
    match migration_verdict(identity, &record.claude_session_id, trigger) {
        MigrationVerdict::Proceed {
            sid,
            config_dir,
            rebound_from,
        } => {
            let src = roster_spelling(&config_dir, &crate::settings::get_claude_config_dirs());
            let identity_note = match &rebound_from {
                None => format!("confirmed: the pane runs {sid} under {src} (provider registry)"),
                Some(from) => format!(
                    "rebound: the pane runs {sid} under {src}, not the record's {from} (provider registry)"
                ),
            };
            let record = match &rebound_from {
                None => record.clone(),
                Some(_) => {
                    // No transcript for the provider's id under its account:
                    // refuse BEFORE rewriting the record (two open records on
                    // one terminal, and a copy that would fail anyway). A stat
                    // that fails is refused as unreadable, not as absent. The
                    // stat is a disk read: on the blocking pool, never on the
                    // async runtime.
                    let has_transcript = match record.working_dir.as_deref() {
                        None => Ok(false),
                        Some(wd) => {
                            let path = super::transcript::session_transcript_path(
                                Path::new(&src),
                                wd,
                                &sid,
                            );
                            qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(
                                move || path.try_exists(),
                            )
                            .await
                            .unwrap_or_else(|e| {
                                Err(std::io::Error::other(format!(
                                    "the stat task did not complete: {e}"
                                )))
                            })
                        }
                    };
                    crate::terminal::migration_identity::rebound_transcript_gate(
                        &sid,
                        &src,
                        has_transcript,
                    )?;
                    let confirmed_at = Some(chrono::Utc::now().timestamp_millis());
                    rebound_record(record, &sid, &src, confirmed_at)
                }
            };
            Ok(MigrationSubject {
                record,
                src_config_dir: src,
                old_writer,
                identity_note,
                rebound_from,
            })
        }
        MigrationVerdict::ProceedOnRecord { why } => {
            // In the roster's spelling, like the `Proceed` arm: the usage
            // snapshot, the cooldown map and the target picker all key on it.
            let src = record_source_account(record)
                .ok_or("the session's current account is unknown — cannot migrate")?;
            warn!(
                terminal_id = %record.terminal_id,
                session = %record.claude_session_id,
                trigger = ?trigger,
                why = %why,
                "account migration: the pane's identity was NOT established — migrating the runner's record of the session (identity not checked)"
            );
            Ok(MigrationSubject {
                record: record.clone(),
                src_config_dir: src,
                old_writer,
                identity_note: format!(
                    "unresolved — migrated the runner's record of the session: {why}"
                ),
                rebound_from: None,
            })
        }
        MigrationVerdict::Refuse { reason } => {
            warn!(
                terminal_id = %record.terminal_id,
                session = %record.claude_session_id,
                pane_claude_pid = ?old_writer.as_ref().map(|w| w.pid),
                reason = %reason,
                "account migration refused: the pane's session identity is not proven safe to move"
            );
            Err(reason)
        }
    }
}

/// The account a session runs under by the runner's RECORD (not the
/// provider's registry): the record's config dir, else the runner's resolved
/// one, in the roster's spelling ([`roster_spelling`]) — the usage snapshot,
/// the cooldown map and the target picker all key on that spelling, so a
/// record spelled `C:\claude\.claude-x` must probe as the roster's
/// `C:/claude/.claude-x` (round-13 review W1). `None` when neither is known.
fn record_source_account(record: &TerminalSessionRecord) -> Option<String> {
    record_source_account_in(
        record.config_dir.as_deref(),
        crate::ai_provider::get_resolved_config_dir,
        &crate::settings::get_claude_config_dirs(),
    )
}

/// Pure: [`record_source_account`] over an injected resolved dir and roster.
fn record_source_account_in(
    record_config_dir: Option<&str>,
    resolved: impl FnOnce() -> Option<String>,
    roster: &[String],
) -> Option<String> {
    record_config_dir
        .map(str::to_string)
        .or_else(resolved)
        .map(|dir| roster_spelling(Path::new(dir.trim()), roster))
}

/// Pure: what an identity refusal on the AUTOMATIC path reports. The hint
/// that started it is only a hint (`limit reached` turns up in ordinary
/// conversation text), so the refusal is reported (as
/// `session-account-migration-skipped`, naming the identity reason) only when
/// the probe CONFIRMED the account exhausted. Otherwise it ends silently,
/// like any unconfirmed hint: reporting it toasted a false "out of tokens ...
/// NOT migrated" every debounce (round-12 review W1).
fn identity_refusal_report(reason: &str, confirmed_exhausted: bool) -> Option<&str> {
    confirmed_exhausted.then_some(reason)
}

/// Pure: whether the operator's migration target is the session's current
/// account, compared as paths ([`same_config_dir`]) rather than as strings,
/// so a non-roster spelling of the same account is still refused instead of
/// respawning into it.
pub(crate) fn target_is_current_account(dst: &str, src: &str) -> bool {
    same_config_dir(dst, src)
}

/// Pure: a record for the provider's id `sid` under `config_dir` on
/// `record`'s PANE, stamped authoritative (the provider's own pid -> session
/// index is the same evidence grade as a typed `--session-id`).
///
/// Built like the binder's own re-bind
/// ([`TerminalSessionRecord::bound_to_pane`]): only pane-scoped fields carry
/// over (terminal, working dir, placement, title, and the pane's provider and
/// bypass flag). Everything that belongs to the OLD session (its name, coord
/// handle, task run, finish / wind-down / restore stamps, account label) is
/// unset: copying it marked the new id finished when the old one was, which
/// dropped it from restore and let a drained runner wind it down (round-12
/// review W2).
///
/// Nor are the spawn facts copied — `tenant_id` and `spawn_device_default`
/// (review r11 A1). `record` may be a RESUMED session's, whose facts are its
/// own spawn's, not the pane's: copied onto a brand-new provider id they
/// would make it a donor of another session's tenant to the pane's next id,
/// and over an EXISTING provider record they would overwrite its tenant. The
/// correction is opened through `record_open` carrying neither, so a
/// brand-new id fills them from the pane's donors and an existing one keeps
/// what it has.
fn rebound_record(
    record: &TerminalSessionRecord,
    sid: &str,
    config_dir: &str,
    confirmed_at: Option<i64>,
) -> TerminalSessionRecord {
    TerminalSessionRecord {
        bypass_permissions: record.bypass_permissions,
        ..TerminalSessionRecord::bound_to_pane(
            sid,
            config_dir,
            crate::session::session_lifecycle_store::ORIGIN_AUTHORITATIVE,
            confirmed_at,
            crate::session::session_lifecycle_store::PaneBinding {
                terminal_id: record.terminal_id.clone(),
                working_dir: record.working_dir.clone(),
                page_id: record.page_id.clone(),
                zone_index: record.zone_index,
                title: record.title.clone(),
                provider: record.provider.clone(),
            },
        )
    }
}

/// What the blocking prefix ([`prepare_migration`]) hands the async half.
struct PreparedMigration {
    working_dir: String,
    terminal_manager: std::sync::Arc<crate::terminal::TerminalManager>,
    session_registry: std::sync::Arc<crate::session::SessionRegistry>,
    store: std::sync::Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
    carried: TranscriptCopy,
    /// The session's record as re-read under the guard after the carry
    /// (step 1c) — what a rollback restores, so a field that changed after the
    /// caller first read the record (a finish stamp, an account wait) is not
    /// reverted to the caller's older copy.
    current_record: TerminalSessionRecord,
}

/// The blocking prefix of the migration: transcript carry → trust for the
/// destination → re-check the session is still where the caller saw it.
/// Every fallible step before the respawn lives here, so a failure leaves the
/// old pane untouched, still sitting at its usage-limit prompt, and nothing
/// lifted or spawned ([`MigrateError::Failed`] / [`MigrateError::Refused`]).
///
/// Private on purpose: the only caller is [`migrate_session_off_runtime`],
/// which holds the per-session in-flight guard across it, so the compiler —
/// not a comment — keeps it from running unguarded.
fn prepare_migration(
    app: &tauri::AppHandle,
    record: &TerminalSessionRecord,
    src_config_dir: &str,
    dst_config_dir: &str,
) -> Result<PreparedMigration, MigrateError> {
    use tauri::Manager;

    if crate::model_gateway::gateway_declared() {
        return Err(crate::model_gateway::SUBSCRIPTION_OFF_REASON.into());
    }

    let working_dir = record.working_dir.clone().ok_or_else(|| {
        "session record has no working_dir — cannot locate transcript".to_string()
    })?;

    let terminal_manager = app
        .try_state::<std::sync::Arc<crate::terminal::TerminalManager>>()
        .ok_or("TerminalManager not managed")?
        .inner()
        .clone();
    let session_registry = app
        .try_state::<std::sync::Arc<crate::session::SessionRegistry>>()
        .ok_or("SessionRegistry not managed")?
        .inner()
        .clone();
    let store = app
        .try_state::<std::sync::Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
        .ok_or("SessionLifecycleStore not managed")?
        .inner()
        .clone();

    // 1. Transcript first — if this fails the old pane is left untouched.
    // A destination `<sid>.jsonl` that diverged from the live one is moved
    // aside (`<sid>.jsonl.diverged-<ms>`) so the live conversation is what
    // resumes; when it cannot be moved aside, this step fails. The `<sid>/`
    // carry inside it is best-effort; its tally rides the event.
    let carried = copy_transcript(
        src_config_dir,
        dst_config_dir,
        &working_dir,
        &record.claude_session_id,
    )?;

    // 1b. Workspace trust for the DESTINATION account, decided up front. The
    // respawn below reaches `TerminalManager::create` on its pinned arm, which
    // derives trust for `dst` through the trust gate and refuses when it
    // cannot. Since 2026-09-18 the old pane is closed only AFTER the respawn
    // is proven, so a refusal inside the spawn no longer destroys anything —
    // but deciding it here still gives the operator a typed, named refusal
    // (the caller emits `skipped` with it) instead of a generic spawn failure,
    // and a grant means the seam's own check short-circuits on
    // `AlreadyTrusted`. The destination is not pre-trusted by the source's
    // spawn (that spawn mints for its own account only), so this is the usual
    // case, not an edge: trust the session had under `src` is not the same key
    // under `dst`.
    let trust = crate::claude_session::trust_gate::pre_accept_for_account_sync(
        &working_dir,
        Some(dst_config_dir),
        crate::claude_session::trust_gate::SpawnSurface::InteractivePty,
    );
    if let Some(refusal) = trust.decision.refusal() {
        return Err(format!(
            "workspace trust for the destination account could not be derived — the old pane is left in place: {refusal}"
        )
        .into());
    }

    // 1c. Re-read the session's record, still under the in-flight guard, now
    // that the carry is done: the operator may have closed the pane (or the
    // session moved) since `begin_migration` read it, and a closed pane must
    // not come back as a respawn. Abort with the refusal before anything is
    // lifted or spawned; the carried files stay at the destination, which a
    // carry never makes worse. Above the step-2 lift on purpose (see GUARD in
    // `confirm_migration`).
    let current = store.get(&record.claude_session_id);
    still_migratable(record, src_config_dir, current.clone()).map_err(MigrateError::Refused)?;
    // `still_migratable` refuses a missing record, so `current` is `Some` here;
    // the fallback is unreachable and keeps this free of a panic path.
    let current_record = current.unwrap_or_else(|| record.clone());

    Ok(PreparedMigration {
        working_dir,
        terminal_manager,
        session_registry,
        store,
        carried,
        current_record,
    })
}

/// The held event's `trigger`: `operator` for a move the operator asked for
/// (the manual command — its account is not necessarily out of tokens),
/// `usage_limit` for the automatic path.
fn hold_trigger(origin: crate::coord_drain_state::SpawnOrigin) -> &'static str {
    if origin == crate::coord_drain_state::SpawnOrigin::OperatorTerminal {
        "operator"
    } else {
        "usage_limit"
    }
}

/// The migration hold's `abort`, read off the session's close hold:
/// [`super::cli_availability::old_pane_aborts_hold`] over a USER close of the
/// old pane or of any pane in `spawned` (the panes this respawn already
/// spawned: `confirm_respawn`'s close hold passes its own list to
/// `spawn_next`, the same list its user-close check reads), and the old pane
/// being gone (a held close of it, or `old_alive` false). `spawned` empty is
/// the first spawn.
pub(super) fn hold_aborts_for(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    claude_session_id: &str,
    old_terminal_id: &str,
    old_alive: bool,
    spawned: &[String],
) -> bool {
    let held_old = store.peek_held_close(claude_session_id, old_terminal_id);
    let user_closed = held_old.as_ref().is_some_and(|c| c.is_user_close())
        || store
            .peek_held_user_close(claude_session_id, spawned)
            .is_some();
    let gone = held_old.is_some() || !old_alive;
    super::cli_availability::old_pane_aborts_hold(user_closed, gone, spawned.is_empty())
}

/// What each resumed pane of the migration is spawned from: one pane under
/// the DESTINATION account per spawn.
struct MigrationSpawnSpec<'a> {
    app: &'a tauri::AppHandle,
    terminal_manager: std::sync::Arc<crate::terminal::TerminalManager>,
    session_registry: std::sync::Arc<crate::session::SessionRegistry>,
    store: std::sync::Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
    record: &'a TerminalSessionRecord,
    src_config_dir: &'a str,
    dst_config_dir: &'a str,
    working_dir: &'a str,
    title: String,
    gate_identity: Option<crate::commands::terminal::GateIdentity>,
    origin: crate::coord_drain_state::SpawnOrigin,
}

/// The migration's side of [`super::respawn_liveness::RespawnEffects`]: the
/// spawn spec, plus the migration's CLI hold, whose ceiling spans every spawn
/// of the migration ([`super::cli_availability`]), and the resolver probe that
/// hold looks through, kept beside it so a failing resolver warns once per
/// migration rather than once per respawn attempt.
struct MigrationRespawn<'a> {
    spec: MigrationSpawnSpec<'a>,
    cli_hold: super::cli_availability::CliHold,
    resolver_probe: super::cli_availability::ResolverProbe,
}

impl MigrationSpawnSpec<'_> {
    /// The hold's `abort`: [`hold_aborts_for`] with the old pane's liveness
    /// read from the terminal manager.
    fn hold_aborts(&self, spawned: &[String]) -> bool {
        let old = self.record.terminal_id.as_str();
        hold_aborts_for(
            &self.store,
            &self.record.claude_session_id,
            old,
            self.terminal_manager.get(old).is_some_and(|s| s.is_alive()),
            spawned,
        )
    }

    /// The hold's `on_hold`, once per migration: the log line and the
    /// `session-account-migration-held` event the held toast reads.
    fn announce_cli_hold(
        &self,
        seen: super::cli_availability::LastSeen,
        ceiling: std::time::Duration,
    ) {
        let trigger = hold_trigger(self.origin);
        info!(
            session = %self.record.claude_session_id,
            from = %self.src_config_dir,
            to = %self.dst_config_dir,
            ceiling_secs = ceiling.as_secs(),
            trigger,
            "migration: holding for the Claude CLI ({seen})"
        );
        if let Err(e) = self.app.emit(
            "session-account-migration-held",
            json!({
                "claudeSessionId": self.record.claude_session_id,
                "fromConfigDir": self.src_config_dir,
                "toConfigDir": self.dst_config_dir,
                "reason": format!("{}{seen}", crate::claude_cli_spawn::CLI_UNAVAILABLE_HEAD),
                "ceilingSecs": ceiling.as_secs(),
                "trigger": trigger,
            }),
        ) {
            warn!(error = %e, "failed to emit session-account-migration-held");
        }
    }

    /// One resumed pane with `claude_bin`, the binary the hold judged
    /// launchable.
    async fn spawn_with(
        &self,
        claude_bin: String,
    ) -> Result<super::respawn_launch::SpawnedPane, String> {
        // Model is sniffed off the SOURCE transcript: `--resume` alone
        // restores the conversation but the model falls back to the target
        // account's default. The read is blocking I/O, so it goes to the
        // blocking pool; the spawn below stays inline.
        let model = sniff_transcript_model(super::transcript::session_transcript_path(
            Path::new(self.src_config_dir),
            self.working_dir,
            &self.record.claude_session_id,
        ))
        .await;
        // Whose policy body the respawn's system-prompt file carries: the
        // tenant a session in its working dir resolves to, awaited HERE because
        // the spawn seam below is synchronous (plan
        // `2026-11-13-runner-policy-injection-uses-the-device-default-tenant-not-the-sessions`
        // Design §6). Resolved per attempt: a retry spawns afresh.
        let policy_tenant =
            crate::mcp::policy_tenant::new_session_policy_tenant(Path::new(self.working_dir)).await;
        // The seam is synchronous and runs here, on the async worker, NOT on
        // the blocking pool: a spawn handed to `spawn_blocking` keeps running
        // when this future is cancelled (task abort, shutdown), and would
        // create a pane — and re-key the row onto it — that the respawn's close
        // hold never learns about. Inline, a cancel lands before or after the
        // spawn, never inside it. The heavy part of a migration, the carry, is
        // already on the blocking pool (`prepare_migration`).
        let pane = spawn_resumed_pane(
            self.app,
            &self.terminal_manager,
            &self.session_registry,
            ResumeSpawn {
                claude_bin,
                claude_session_id: &self.record.claude_session_id,
                working_dir: self.working_dir,
                model,
                config_dir: self.dst_config_dir,
                title: self.title.clone(),
                page_id: self.record.page_id.clone(),
                zone_index: self.record.zone_index,
                // The migration claims no new work-unit / topic / repo, and no
                // lineage. It does NOT keep the coord row: `spawn_resumed_pane`
                // registers the new pane and mints a fresh row, and the
                // coord-bind observer re-points the registrar at it
                // (`AiCoordRegistrar::on_terminal_coord_bind`).
                work_unit_slug: None,
                correlation_topic: None,
                intent_repo: None,
                coord_lineage: None,
                // OVERRIDE — the one call site that passes `true`, and the only
                // one that should. An account migration is not the creation of
                // a new session: the operator's session already exists, and
                // this respawn moves it. Refusing here would not protect a live
                // session — it would strand one at a usage-limit prompt, which
                // inverts the whole point of the guard (plan §Part D step 5:
                // never touch an already-running session; this gate fires only
                // when something NEW is created). The bound on what it adds:
                // at most ONE extra `claude` at a time — a retry replaces a
                // pane whose child already exited. The `migration-unconfirmed`
                // arm never leaves two CLIs running: with the old pane still
                // running it rolls back and closes the new pane (also when the
                // old pane's subtree cannot be read); it leaves the old pane
                // beside the new one only when a READ showed it a bare shell
                // whose CLI already exited, which consumes nothing. A
                // RESPAWN, by contrast, creates something genuinely new (its
                // source is already closed) and passes `false`.
                resource_override: true,
                gate_identity: self.gate_identity,
                origin: self.origin,
                policy_tenant,
            },
        )?;
        // The moment the pane exists (plan
        // `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`):
        // the usage-limit watcher must not read its replayed `--resume` banner
        // as news until it has produced a turn (Phase 2b), and the
        // duplicate-host detector must not read the old pane still running
        // beside it as a fork (Phase 5). A pane that dies is dropped from
        // both ledgers by their own expiry and retain.
        crate::terminal::migration_handoff::note_respawned_pane(
            &pane.terminal_id,
            std::time::Instant::now(),
        );
        crate::terminal::migration_handoff::note_migration_respawn(
            &pane.terminal_id,
            &self.record.claude_session_id,
            chrono::Utc::now().timestamp_millis(),
        );
        Ok(pane)
    }
}

impl super::respawn_liveness::RespawnEffects for MigrationRespawn<'_> {
    fn claude_session_id(&self) -> &str {
        &self.spec.record.claude_session_id
    }

    /// Wait out a runner-owned CLI install, then HOLD for a stably launchable
    /// `claude` (up to the migration's ceiling) and spawn with it
    /// ([`super::cli_availability::launch_with_hold`]). The same `abort` —
    /// [`hold_aborts_for`] — is polled through both waits.
    async fn spawn_next(
        &mut self,
        spawned: &[String],
    ) -> Result<super::respawn_launch::SpawnedPane, super::respawn_launch::SpawnNextError> {
        let spec = &self.spec;
        let mut abort = || spec.hold_aborts(spawned);
        if super::cli_availability::await_unless_aborted(
            crate::claude_cli_spawn::await_cli_update_quiescent(),
            &mut abort,
            super::cli_availability::MIGRATION_CLI_HOLD_TICK,
        )
        .await
        .is_none()
        {
            return Err(super::respawn_launch::SpawnNextError::HoldAborted);
        }
        let ceiling = self.cli_hold.ceiling();
        super::cli_availability::launch_with_hold(
            &mut self.cli_hold,
            &mut self.resolver_probe,
            &mut |seen| spec.announce_cli_hold(seen, ceiling),
            &mut abort,
            move |bin| spec.spawn_with(bin),
        )
        .await
    }

    async fn await_liveness(
        &mut self,
        terminal_id: &str,
    ) -> super::respawn_liveness::LivenessVerdict {
        super::respawn_liveness::await_resumed_cli(
            &self.spec.terminal_manager,
            terminal_id,
            super::respawn_liveness::RESUME_LIVENESS_DEADLINE,
        )
        .await
    }

    async fn pause_before_retry(&mut self, retry: usize) {
        tokio::time::sleep(super::respawn_liveness::retry_delay(retry)).await;
    }

    fn panes(&self) -> std::sync::Arc<dyn crate::terminal::respawn_liveness::PaneOps> {
        std::sync::Arc::new(crate::terminal::respawn_liveness::ManagerPanes(
            std::sync::Arc::clone(&self.spec.terminal_manager),
        ))
    }
}

/// The async half of the migration: respawn under the target account (which
/// re-keys the lifecycle row onto the new PTY) → PROVE the resumed CLI alive
/// → close the old pane → top up the carry, nudge, emit.
///
/// **The old pane closes only after the resumed CLI is proven alive** —
/// running AND painting ([`super::respawn_liveness`]). A successful PTY spawn
/// is not that: until 2026-10-20 it was treated as one, and one migration in
/// twelve on merytshost then watched its new child exit 127 while the old pane
/// was already gone. Now:
/// - the first spawn HOLDS while no stably launchable `claude` resolves
///   ([`super::cli_availability`]), up to its ceiling, under the old pane;
///   running out is [`MigrateError::CliUnavailable`], the user closing the old
///   pane meanwhile a refusal, and a spawn that still fails
///   [`MigrateError::SpawnFailed`] — each with the old pane untouched (the
///   2026-09-18 ordering; every earlier failure is [`prepare_migration`]'s);
/// - a child that dies before painting is retried (next pane first, then the
///   dead one is superseded and closed), and when every attempt dies the
///   pre-migration record is restored onto the old pane while that still
///   runs (with the old pane gone, the session ends with its last pane)
///   ([`MigrateError::RespawnDied`]);
/// - a child alive but unpainted at the deadline is rolled back onto the old
///   pane while that still runs, else keeps the row
///   ([`MigrateError::Unconfirmed`]).
///
/// `session migrated` (in each caller) and `session-account-migrated` (here)
/// happen only on the proven arm; the died / unconfirmed arms emit their own
/// `session-account-migration-skipped` here, since they changed panes.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
async fn confirm_migration(
    app: &tauri::AppHandle,
    record: &TerminalSessionRecord,
    src_config_dir: &str,
    dst_config_dir: &str,
    prepared: PreparedMigration,
    old_writer: Option<ProcIdentity>,
    in_flight: MigrationInFlight,
    // `OperatorTerminal` for the operator's click (its new tab is selected);
    // `Respawn` for the automatic usage-limit path, which is coalesced.
    origin: crate::coord_drain_state::SpawnOrigin,
) -> Result<MigrationOutcome, MigrateError> {
    // Held until this returns — the liveness proof below is the window the
    // in-flight registry exists to protect — or, when the follow-up will type
    // into the resumed pane, handed to it at step 5 with no gap, so a
    // reset-continue or a second migration cannot type into or retire the
    // pane while its nudge and catch-up wait ([`followup`]).
    let mut in_flight = Some(in_flight);
    // Also held until this returns: the duplicate-host detector and the
    // binder's hand-off exclusion must treat the old pane running beside the
    // resumed one as this migration's hand-off for as long as the respawn
    // holds its closes — the whole liveness proof, up to
    // `RESUME_LIVENESS_DEADLINE` × `MAX_RESPAWN_ATTEMPTS` plus the CLI hold,
    // not a fixed window it can outlast. Its drop (any return, a cancelled
    // future) starts the short tail in which a closed pane's `claude` is
    // still exiting ([`crate::terminal::migration_handoff::hold_handoff`]).
    let _handoff_hold = crate::terminal::migration_handoff::hold_handoff(&record.claude_session_id);
    let PreparedMigration {
        working_dir,
        terminal_manager,
        session_registry,
        store,
        carried,
        current_record,
    } = prepared;

    // 2. Lift any gate-continuation registration off the old terminal
    // BEFORE the respawn: the new PTY is spawned with the carried gate identity.
    // While the respawn is being proven (an `await` of up to minutes, with
    // retries) the registration is in NEITHER half of the registry — so the
    // liveness reaper never sees it on a pane that may die — and its anchor is
    // held by the owned reservation the lift hands back, so a same-anchor
    // continuation dispatched during the hop is deferred by P3 rather than
    // spawned alongside this one. (Coord admits exactly one `spawned → work_*`
    // transition, so a false `work_unreported` would be irreversible.)
    //
    // GUARD: anchor-held window OPENS here and closes at `carried_continuation
    // .settle` below, the ONE settle call, which re-pins onto whichever
    // terminal hosts the session when the respawn has ended. Everything between
    // is infallible: no `?`, no `return`, no `unwrap`/`expect` — every fallible
    // step of the migration is deliberately in `prepare_migration`, above this
    // line. `OwedSettle` turns an early exit or a cancelled future inside the
    // window into a `warn!` and a re-pin onto the old terminal instead of a
    // silent anchor release; the reservation's own RAII drop stays the PANIC
    // backstop.
    let (fallback_store, fallback_sid, fallback_old) = (
        std::sync::Arc::clone(&store),
        record.claude_session_id.clone(),
        record.terminal_id.clone(),
    );
    let carried_continuation = super::respawn_liveness::OwedSettle::new(
        crate::agent_runtime::take_continuation_registration(&record.terminal_id),
        // A cancelled migration (task abort, shutdown) re-pins rather than
        // releasing the anchor — onto the terminal the session's row was LEFT
        // on. The respawn's close hold is dropped first (it lives in the inner
        // future) and settles the row: back onto the old pane when that still
        // runs, or on the new pane when nothing remained to roll back onto. A
        // registration re-pinned onto a dead old pane would read as an exited
        // continuation and could post a false `work_unreported`.
        move |(mut c, reservation)| {
            let host = fallback_store
                .get(&fallback_sid)
                .filter(|r| r.state == "open")
                .map_or_else(|| fallback_old.clone(), |r| r.terminal_id);
            if host != fallback_old {
                c.shell_hosted = false;
            }
            crate::agent_runtime::restore_continuation_registration(host, c, reservation);
        },
    );

    // The spawn spec (title, page, zone) is built from the record as re-read
    // under the guard, so a rename or tile move made during the carry is kept.
    let title = current_record.title.clone().unwrap_or_else(|| {
        format!(
            "Resumed {}",
            &record.claude_session_id[..8.min(record.claude_session_id.len())]
        )
    });
    // The gate the carried continuation answers, paired with the device coord
    // keys the outcome write on: the STORED consuming device when the carry has
    // one (a boot-restored continuation — plan 2026-10-03 D3), else this boot's.
    let gate_identity = carried_continuation.get().and_then(|(c, _reservation)| {
        carried_gate_identity_for(c, crate::agent_runtime::load_local_device_id())
    });

    // 3 + 4. Respawn under the target account through the SHARED resume seam
    // ([`spawn_resumed_pane`], the same code path the respawn receiver and the
    // resume door use), prove it alive, retry or roll back, and — on the proven
    // arm only — supersede and close the old pane. The pinned-id capture hint
    // re-keys the SAME lifecycle row (`--resume <id>`) onto each new terminal
    // synchronously, preserving page/zone.
    let mut effects = MigrationRespawn {
        spec: MigrationSpawnSpec {
            app,
            terminal_manager,
            session_registry,
            store: std::sync::Arc::clone(&store),
            record: &current_record,
            src_config_dir,
            dst_config_dir,
            working_dir: &working_dir,
            title,
            gate_identity,
            origin,
        },
        cli_hold: super::cli_availability::CliHold::for_migration(),
        resolver_probe: super::cli_availability::ResolverProbe::default(),
    };
    // The rollback target is the record as re-read under the guard, not the
    // caller's copy (read before the usage probe and the carry).
    let outcome = super::respawn_liveness::confirm_respawn(
        &mut effects,
        &store,
        Some(&current_record),
        super::respawn_liveness::MAX_RESPAWN_ATTEMPTS,
    )
    .await;

    // GUARD: anchor-held window closes HERE. The registration (and its permit)
    // go to the terminal that now hosts the session: the new pane when it runs
    // (alive, or alive-but-unconfirmed — it owns the row), the OLD pane when
    // nothing moved or every respawn died (the old PTY is alive and owns the
    // row again, so its eventual real exit still reports honestly).
    use super::respawn_liveness::RespawnOutcome;
    let (host, moved) = match &outcome {
        RespawnOutcome::Alive { terminal_id, .. } | RespawnOutcome::Unconfirmed { terminal_id } => {
            (terminal_id.clone(), true)
        }
        RespawnOutcome::NotSpawned(_)
        | RespawnOutcome::Died { .. }
        | RespawnOutcome::ClosedByUser { .. }
        | RespawnOutcome::OldPaneClosed { .. }
        | RespawnOutcome::UnconfirmedRolledBack { .. } => (record.terminal_id.clone(), false),
    };
    carried_continuation.settle(|(mut c, reservation)| {
        if moved {
            // The respawned pane runs `claude --resume` as its direct child,
            // so its exit facts are the agent's even when the old pane was a
            // restored shell.
            c.shell_hosted = false;
        }
        crate::agent_runtime::restore_continuation_registration(host, c, reservation);
    });

    // How many panes had been spawned when the user closed the old pane (0:
    // during the first spawn's CLI hold), for the abandoned toast's wording.
    let closed_after_attempts = match &outcome {
        RespawnOutcome::OldPaneClosed { attempts } => *attempts,
        _ => 0,
    };
    // The ONE closing event this outcome gets ([`closing_event`]): emitted
    // here by `close`, or by the automatic path's settle, or (migrated) below.
    let held = effects.cli_hold.announced();
    let closing = closing_event(held, origin, &outcome);
    let close = |err: MigrateError| {
        match closing {
            ClosingEvent::SkippedHere => {
                emit_skipped(app, record, src_config_dir, &err.skip_reason());
            }
            ClosingEvent::OperatorFailed => {
                emit_operator_move_failed(
                    app,
                    record,
                    src_config_dir,
                    dst_config_dir,
                    &err.to_string(),
                );
            }
            ClosingEvent::Abandoned => emit_held_abandoned(
                app,
                record,
                src_config_dir,
                dst_config_dir,
                held_abandoned_reason(closed_after_attempts),
            ),
            ClosingEvent::Migrated | ClosingEvent::SkippedBySettle | ClosingEvent::Nothing => {}
        }
        err
    };
    // An unconfirmed migration whose new pane keeps the row leaves the
    // session on `dst`: top that copy up with whatever the old writer wrote,
    // as the proven arm does. No nudge — nothing proved the CLI would take one.
    let keeps_new_pane = matches!(outcome, RespawnOutcome::Unconfirmed { .. });
    let new_terminal_id = match outcome_result(outcome, &record.claude_session_id) {
        Ok(terminal_id) => terminal_id,
        Err(err) => {
            if keeps_new_pane {
                let _sync_done = crate::terminal::session_carry::spawn_delta_sync_after_exit(
                    old_writer,
                    record.claude_session_id.clone(),
                    carried,
                );
                // The session moved, so its carried stop is not a fresh one on
                // `dst`: stamp the move, as the proven arm does below. No nudge is
                // sent here, so the hint path waits out the migration-nudge window
                // (`limit_reset::MIGRATION_NUDGE_WINDOW_MS`) before it continues
                // the carried stop itself: a delay, accepted.
                store.note_migrated(
                    &record.claude_session_id,
                    chrono::Utc::now().timestamp_millis(),
                );
            }
            if matches!(err, MigrateError::RespawnDied { .. }) {
                warn!(
                    session = %record.claude_session_id,
                    "{err} — rolled back onto the old pane if it still runs, else the session ended"
                );
            }
            return Err(close(err));
        }
    };
    // The session now runs on `dst_config_dir`, and its carried transcript
    // still ends at the stop that moved it: say when, so the usage-limit hint
    // leaves that old stop to this migration's own continue nudge.
    store.note_migrated(
        &record.claude_session_id,
        chrono::Utc::now().timestamp_millis(),
    );
    // The proven arm has just superseded and closed the old pane
    // ([`super::respawn_liveness::confirm_respawn`]), but its `claude` may
    // still be exiting: note the proven pane, so the old process winding down
    // beside the resumed pane is not read as a fork (plan
    // `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`
    // Phase 5). The hand-off hold taken at the top of this function still
    // covers it, and its drop when this returns starts the tail. Each spawn
    // was noted already ([`MigrationSpawnSpec::spawn_with`]).
    crate::terminal::migration_handoff::note_migration_respawn(
        &new_terminal_id,
        &record.claude_session_id,
        chrono::Utc::now().timestamp_millis(),
    );

    // 4b. Top up `<sid>/` with whatever the old pane wrote between the carry
    // and its exit — detached, because `close` does not wait for the `claude`.
    // It waits (bounded) until `old_writer` is gone from the whole process
    // table and never touches `<sid>.jsonl`; for a side-car file it backs out
    // if the destination changed since the carry — best-effort, see
    // `session_carry::delta_sync`. Runs after a failed close too: the pane was
    // already gone, and the wait still decides.
    let sync_done = crate::terminal::session_carry::spawn_delta_sync_after_exit(
        old_writer,
        record.claude_session_id.clone(),
        carried.clone(),
    );

    // 5. The detached follow-up ([`followup`]), gated on 4b's outcome: once
    // 4b proves the old writer gone, rescue the main transcript's tail beside
    // the session; then (when enabled) nudge the resumed session to pick the
    // task back up once the CLI paints its idle prompt — a bare `--resume`
    // restores context but then sits at the input box with nobody typing —
    // recovering or reporting a nudge that gives up; last, deliver the tail's
    // catch-up.
    let auto_continue = crate::settings::get_ai_settings()
        .claude_cli
        .auto_continue_after_migration;
    // With auto-continue off the follow-up types nothing, so it needs no claim
    // and the session is released when this returns, as before.
    let followup_claim = if auto_continue {
        in_flight.take()
    } else {
        None
    };
    followup::spawn_post_migration(
        followup::PostMigration {
            src_config_dir: src_config_dir.to_string(),
            dst_config_dir: dst_config_dir.to_string(),
            claude_session_id: record.claude_session_id.clone(),
            new_terminal_id: new_terminal_id.clone(),
            // The record AFTER the respawn — it names `new_terminal_id`, so
            // the owner read sees the resumed pane's data plane — falling
            // back to the one re-read under the guard (step 1c), never the
            // caller's older copy. Its owner is read when the stall is
            // reported, off the async runtime.
            owner_record: store
                .get(&record.claude_session_id)
                .unwrap_or_else(|| current_record.clone()),
            carried: carried.clone(),
            auto_continue,
        },
        sync_done,
        followup_claim,
    );

    let outcome = MigrationOutcome {
        new_terminal_id: new_terminal_id.clone(),
        from_config_dir: src_config_dir.to_string(),
        to_config_dir: dst_config_dir.to_string(),
    };
    if let Err(e) = app.emit(
        "session-account-migrated",
        json!({
            "claudeSessionId": record.claude_session_id,
            "fromConfigDir": outcome.from_config_dir,
            "toConfigDir": outcome.to_config_dir,
            "newTerminalId": outcome.new_terminal_id,
            "pageId": record.page_id,
            "zoneIndex": record.zone_index,
            // What happened to the main `<sid>.jsonl`; kept OUT of
            // `sessionDirCarry`, which tallies `<sid>/` only. `.._backup` is
            // set only for `diverged_preserved`.
            "mainTranscript": carried.main.event_name(),
            "mainTranscriptBackup": carried.main.backup().map(|p| p.display().to_string()),
            // `subagentsDivergedPreserved`: `.jsonl` files under `<sid>/` whose
            // diverged destination was moved aside (`<file>.diverged-<ms>`)
            // and replaced by the live one. `subagentsDivergedKept`: diverged
            // ones kept in place instead — a non-migration carry mode only,
            // so 0 here today; reported apart rather than folded into
            // `skippedOther`, which means "not followed".
            "sessionDirCarry": {
                "copied": carried.session_dir.copied,
                "skippedPresent": carried.session_dir.skipped_present,
                "skippedOther": carried.session_dir.skipped_other,
                "subagentsDivergedPreserved": carried.session_dir.diverged_preserved,
                "subagentsDivergedKept": carried.session_dir.diverged_kept,
                "failed": carried.session_dir.failed,
            },
            "subagentsCarried": carried.subagents.len(),
        }),
    ) {
        warn!(error = %e, "failed to emit session-account-migrated");
    }
    Ok(outcome)
}

/// The one closing event a migration's outcome gets, so a held toast is
/// always followed by exactly one (and an unheld move gets what it always got).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClosingEvent {
    /// `session-account-migrated`, emitted on the proven arm.
    Migrated,
    /// `session-account-migration-skipped`, emitted by `confirm_migration`
    /// (the arms that changed panes).
    SkippedHere,
    /// `session-account-migration-skipped`, emitted by the automatic path's
    /// `settle_hint_migration`.
    SkippedBySettle,
    /// `session-account-migration-failed`: a held operator move that failed.
    OperatorFailed,
    /// `session-account-migration-abandoned`: a held move whose old pane
    /// closed or went away.
    Abandoned,
    /// Nothing: an unheld refusal, or an unheld operator move whose error the
    /// Tauri command returns to the UI.
    Nothing,
}

/// What `confirm_migration` makes of a respawn outcome: the new pane's
/// terminal id when it was proven alive, else the [`MigrateError`] the
/// migration fails with. One pure mapping, so the closing-event choice
/// ([`closing_event`]) and the settle's own report
/// ([`MigrateError::reported_itself`]) can be tested against the errors the
/// migration really builds.
fn outcome_result(
    outcome: super::respawn_liveness::RespawnOutcome,
    claude_session_id: &str,
) -> Result<String, MigrateError> {
    use super::respawn_launch::FirstSpawnError;
    use super::respawn_liveness::RespawnOutcome as O;
    match outcome {
        O::Alive { terminal_id, .. } => Ok(terminal_id),
        // The CLI hold ran to its ceiling: nothing was spawned, the session
        // stays on the old pane, and the cap slot goes back
        // (`settle_hint_migration`).
        O::NotSpawned(FirstSpawnError::CliUnavailable(c)) => Err(MigrateError::CliUnavailable {
            waited: c.waited,
            kind: c.last_seen,
        }),
        O::NotSpawned(FirstSpawnError::Spawn(e)) => Err(MigrateError::SpawnFailed(e)),
        // The user closed the new pane while it was being proven: no retry;
        // the session is back on the old pane if that still runs, else the
        // user's close ended it.
        O::ClosedByUser { .. } => Err(MigrateError::ClosedByUser),
        // The old pane closed or went (before the first spawn — including a
        // first-spawn hold that was aborted, which `confirm_respawn` reports
        // here — or closed by the user during the proof): the same fact
        // `still_migratable` refuses up front, met one step later — a refusal,
        // not a failure, so the auto path reports nothing and gives the cap
        // slot back; a held toast is closed as abandoned.
        O::OldPaneClosed { .. } => Err(MigrateError::Refused(MigrationRefusal::Closed {
            session: claude_session_id.to_string(),
        })),
        O::Died {
            exit_code,
            attempts,
            retry_spawn_error,
            all_launch_failures,
        } => Err(MigrateError::RespawnDied {
            exit_code,
            attempts,
            retry_spawn_error,
            all_launch_failures,
        }),
        // The new pane keeps the row (the old pane is gone or a bare shell),
        // so the session now lives on `dst`.
        O::Unconfirmed { terminal_id } => Err(MigrateError::Unconfirmed {
            new_terminal_id: terminal_id,
            rolled_back: false,
        }),
        O::UnconfirmedRolledBack { terminal_id } => Err(MigrateError::Unconfirmed {
            new_terminal_id: terminal_id,
            rolled_back: true,
        }),
    }
}

/// Which [`ClosingEvent`] `outcome` gets. A held OPERATOR move never gets
/// `-skipped`, whose toast claims the account is out of tokens.
fn closing_event(
    held: bool,
    origin: crate::coord_drain_state::SpawnOrigin,
    outcome: &super::respawn_liveness::RespawnOutcome,
) -> ClosingEvent {
    use super::respawn_liveness::RespawnOutcome as O;
    let operator_closes = operator_hold_needs_close(held, origin);
    let automatic = hold_trigger(origin) == "usage_limit";
    match outcome {
        O::Alive { .. } => ClosingEvent::Migrated,
        O::OldPaneClosed { .. } if held => ClosingEvent::Abandoned,
        O::OldPaneClosed { .. } => ClosingEvent::Nothing,
        O::NotSpawned(_) | O::ClosedByUser { .. } if operator_closes => {
            ClosingEvent::OperatorFailed
        }
        O::NotSpawned(_) | O::ClosedByUser { .. } if automatic => ClosingEvent::SkippedBySettle,
        O::NotSpawned(_) | O::ClosedByUser { .. } => ClosingEvent::Nothing,
        O::Died { .. } | O::Unconfirmed { .. } | O::UnconfirmedRolledBack { .. }
            if operator_closes =>
        {
            ClosingEvent::OperatorFailed
        }
        O::Died { .. } | O::Unconfirmed { .. } | O::UnconfirmedRolledBack { .. } => {
            ClosingEvent::SkippedHere
        }
    }
}

/// Whether a failed migration must emit its own closing
/// `session-account-migration-failed`: only an OPERATOR move whose hold was
/// announced. The automatic path's `settle_hint_migration` reports the same
/// arms as `-skipped`, so it must not emit a second time; a move that never
/// held showed no held toast to close.
fn operator_hold_needs_close(held: bool, origin: crate::coord_drain_state::SpawnOrigin) -> bool {
    held && hold_trigger(origin) == "operator"
}

/// The closing event of an operator move that held for the CLI and then
/// failed (the hold ran out, the spawn failed, or the user closed the resumed
/// pane).
fn emit_operator_move_failed(
    app: &tauri::AppHandle,
    record: &TerminalSessionRecord,
    src: &str,
    dst: &str,
    reason: &str,
) {
    if let Err(e) = app.emit(
        "session-account-migration-failed",
        json!({
            "claudeSessionId": record.claude_session_id,
            "fromConfigDir": src,
            "toConfigDir": dst,
            "reason": reason,
            "trigger": "operator",
        }),
    ) {
        warn!(error = %e, "failed to emit session-account-migration-failed");
    }
}

/// Why a migration that had held for the CLI was abandoned: closed DURING the
/// hold (no pane spawned yet) or later, while a spawned pane was being proven.
fn held_abandoned_reason(attempts: usize) -> &'static str {
    if attempts == 0 {
        // A first-spawn hold also ends when the old pane exits on its own.
        "the old pane closed or exited while the migration waited for the Claude CLI"
    } else {
        "the old pane was closed during the migration"
    }
}

/// The held toast's terminal moment when the migration ended because the old
/// pane was closed: it settles as a quiet refusal (no skipped toast), so
/// without this the held toast would be the last word.
fn emit_held_abandoned(
    app: &tauri::AppHandle,
    record: &TerminalSessionRecord,
    src: &str,
    dst: &str,
    reason: &str,
) {
    if let Err(e) = app.emit(
        "session-account-migration-abandoned",
        json!({
            "claudeSessionId": record.claude_session_id,
            "fromConfigDir": src,
            "toConfigDir": dst,
            "reason": reason,
        }),
    ) {
        warn!(error = %e, "failed to emit session-account-migration-abandoned");
    }
}

fn emit_skipped(app: &tauri::AppHandle, record: &TerminalSessionRecord, src: &str, reason: &str) {
    if let Err(e) = app.emit(
        "session-account-migration-skipped",
        json!({
            "claudeSessionId": record.claude_session_id,
            "fromConfigDir": src,
            "reason": reason,
        }),
    ) {
        warn!(error = %e, "failed to emit session-account-migration-skipped");
    }
}

/// The gate identity a migrated continuation is respawned with. The consuming
/// device is the one CARRIED across the hop when present — a boot-restored
/// continuation may have been claimed by a device id other than this boot's,
/// and coord's outcome UPDATE is keyed `AND continuation_consumed_by` — and this
/// boot's local id otherwise. `None` when the session was not a gate
/// continuation, or no device id is known (nothing could report anyway).
fn carried_gate_identity_for(
    c: &crate::agent_runtime::CarriedContinuation,
    local_device_id: Option<uuid::Uuid>,
) -> Option<crate::commands::terminal::GateIdentity> {
    let gate_id = c.gate_id?;
    let consuming_device_id = c.consuming_device_id.or(local_device_id)?;
    Some(crate::commands::terminal::GateIdentity {
        gate_id,
        consuming_device_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The account a session leaves on a 5-hour limit cools until that
    /// window's reset as the header probe parsed it from
    /// `-unified-5h-reset`, not the blanket hour.
    #[test]
    fn a_header_probe_row_cools_the_source_until_its_parsed_five_hour_reset() {
        const NOW: i64 = 1_800_000_000;
        let reset = (NOW + 7200).to_string();
        let row = crate::ai_provider::usage_probe::probe_row_from_headers(
            "/src",
            &[
                ("anthropic-ratelimit-unified-status", "rejected"),
                (
                    "anthropic-ratelimit-unified-representative-claim",
                    "five_hour",
                ),
                ("anthropic-ratelimit-unified-7d-utilization", "0.3"),
                ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
                ("anthropic-ratelimit-unified-5h-reset", reset.as_str()),
            ],
        );
        assert_eq!(
            source_cooldown(&[row], "/src", NOW),
            std::time::Duration::from_secs(7200)
        );
        assert_eq!(
            source_cooldown(&[], "/src", NOW),
            std::time::Duration::from_secs(3600),
            "no row, the blanket hour"
        );
    }

    #[test]
    fn carried_gate_identity_keeps_the_stored_consuming_device() {
        use crate::agent_runtime::CarriedContinuation;
        let gate = uuid::Uuid::new_v4();
        let claimer = uuid::Uuid::new_v4();
        let local = uuid::Uuid::new_v4();
        let carried = CarriedContinuation {
            anchor_key: None,
            work_identity: None,
            gate_id: Some(gate),
            consuming_device_id: Some(claimer),
            shell_hosted: false,
        };
        let id = super::carried_gate_identity_for(&carried, Some(local)).expect("identity");
        assert_eq!(id.gate_id, gate);
        assert_eq!(
            id.consuming_device_id, claimer,
            "the stored claimer, never this boot's id"
        );
        let fresh = CarriedContinuation {
            anchor_key: None,
            work_identity: None,
            gate_id: Some(gate),
            consuming_device_id: None,
            shell_hosted: false,
        };
        assert_eq!(
            super::carried_gate_identity_for(&fresh, Some(local)).map(|i| i.consuming_device_id),
            Some(local)
        );
        assert!(super::carried_gate_identity_for(&fresh, None).is_none());
        let no_gate = CarriedContinuation {
            anchor_key: None,
            work_identity: None,
            gate_id: None,
            consuming_device_id: Some(claimer),
            shell_hosted: false,
        };
        assert!(super::carried_gate_identity_for(&no_gate, Some(local)).is_none());
    }

    // ---- idle-prompt watcher -------------------------------------------------

    fn v2_screen(
        rows: &[&str],
        cursor_row: u16,
        cursor_col: u16,
    ) -> crate::terminal::graceful_exit::ScreenText {
        crate::terminal::graceful_exit::ScreenText {
            lines: rows.iter().map(|r| r.to_string()).collect(),
            cursor_row,
            cursor_col,
            cursor_row_dim: None,
        }
    }

    fn idle_bypass_screen() -> crate::terminal::graceful_exit::ScreenText {
        let rule = "─".repeat(75);
        v2_screen(
            &[
                "● Done — the branch is pushed.",
                &rule,
                "❯\u{a0}Try \"write a test for <filepath>\"",
                &rule,
                "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents",
            ],
            2,
            2,
        )
    }

    fn reading(
        exited: Option<Option<i32>>,
        screen: crate::terminal::graceful_exit::ScreenText,
    ) -> crate::terminal::respawn_liveness::PaneReading {
        crate::terminal::respawn_liveness::PaneReading { exited, screen }
    }

    /// Every end but `Ready`, which submits.
    #[test]
    fn each_end_of_the_idle_watch_reports_its_outcome() {
        use IdlePromptOutcome as O;
        let gave_up = |why: &str| O::GaveUp {
            last_refusal: why.to_string(),
        };
        for (end, want) in [
            (IdleWatchEnd::Gone, O::TerminalGone),
            (IdleWatchEnd::ChildExited(Some(127)), O::TerminalGone),
            (IdleWatchEnd::ChildExited(None), O::TerminalGone),
            (IdleWatchEnd::ClaudeGone, O::TerminalGone),
            (IdleWatchEnd::Busy, O::AlreadyBusy),
            (IdleWatchEnd::LimitShown, gave_up(LIMIT_SHOWN_REFUSAL)),
            (IdleWatchEnd::GaveUp("no box".into()), gave_up("no box")),
        ] {
            assert_eq!(unsubmitted_outcome(&end), Some(want), "{end:?}");
        }
        assert_eq!(unsubmitted_outcome(&IdleWatchEnd::Ready), None);
    }

    /// [`watch_for_live_idle_prompt`] over a pane that shows `screens` one read
    /// at a time (the last one repeats), with the process look answering
    /// `claude`.
    async fn live_watch(
        screens: &[crate::terminal::graceful_exit::ScreenText],
        claude: super::super::claude_live::PaneClaude,
    ) -> IdleWatchEnd {
        let read = std::cell::Cell::new(0usize);
        watch_for_live_idle_prompt(
            || {
                let i = read.replace(read.get() + 1).min(screens.len() - 1);
                Some(reading(None, screens[i].clone()))
            },
            || std::future::ready(claude.clone()),
            IDLE_WATCH_POLL,
            IdleWait::NUDGE,
        )
        .await
    }

    /// After `/exit` a starship prompt `❯ ` with the cursor on it is, on
    /// screen, an empty Claude input line. Only the process table can tell,
    /// and nothing may be typed there: a shell would run it (plan
    /// 2026-11-22-runner-terminal-pages-follow-ups, Phase 8 item 4).
    #[tokio::test(start_paused = true)]
    async fn an_idle_prompt_no_claude_reads_is_never_ready() {
        use super::super::claude_live::PaneClaude;
        let shell = [v2_screen(&["~/repo on main", "❯ "], 1, 2)];
        assert_eq!(
            live_watch(&shell, PaneClaude::Live).await,
            IdleWatchEnd::Ready,
            "the screen alone cannot refuse a shell prompt"
        );
        assert_eq!(
            live_watch(&shell, PaneClaude::NotLive).await,
            IdleWatchEnd::ClaudeGone
        );
        // Where no answer is possible (macOS) the screen decides, as before.
        assert_eq!(
            live_watch(&shell, PaneClaude::NoAnswerHere).await,
            IdleWatchEnd::Ready
        );
    }

    /// A process table that cannot be read is no answer: the watch waits, and
    /// gives up at its deadline without a `Ready`.
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_process_table_waits_and_then_gives_up() {
        use super::super::claude_live::PaneClaude;
        let started = tokio::time::Instant::now();
        let end = live_watch(
            &[idle_bypass_screen()],
            PaneClaude::Unreadable("ps failed".into()),
        )
        .await;
        let IdleWatchEnd::GaveUp(why) = end else {
            panic!("expected GaveUp, got {end:?}");
        };
        assert!(why.contains("ps failed"), "{why}");
        assert!(started.elapsed() >= IDLE_WATCH_DEADLINE);
    }

    /// The process look takes time, so the screen is read again after it: a
    /// turn that began meanwhile stands the watch down.
    #[tokio::test(start_paused = true)]
    async fn a_turn_that_begins_during_the_process_look_is_not_typed_over() {
        use super::super::claude_live::PaneClaude;
        let rule = "─".repeat(75);
        let busy = v2_screen(&["✻ Compiling… (esc to interrupt)", &rule, "❯\u{a0}"], 2, 2);
        let end = live_watch(
            &[idle_bypass_screen(), idle_bypass_screen(), busy],
            PaneClaude::Live,
        )
        .await;
        assert_eq!(end, IdleWatchEnd::Busy);
    }

    /// The respawn receiver's claim is held until its prompt watch has ended,
    /// and released before the pane is made due for a rescan: a rescan's hint
    /// is refused while the session is still held.
    #[tokio::test]
    async fn the_initial_prompt_watch_holds_the_session_and_rescans_once_released() {
        use crate::session::in_flight::{is_in_flight, SessionInFlight};
        let sid = "test/account_migration/initial-prompt";
        let claim = SessionInFlight::claim(sid, "respawn-receiver").expect("free");
        let mut held_during = false;
        let mut rescanned = None;
        hold_claim_through(
            "t-9".to_string(),
            claim,
            async { held_during = is_in_flight(sid) },
            |t| rescanned = Some((t.to_string(), is_in_flight(sid))),
        )
        .await;
        assert!(held_during, "held while the prompt waits to be typed");
        assert_eq!(rescanned, Some(("t-9".to_string(), false)));
    }

    /// The production wiring the test above cannot see: the receiver hands its
    /// own claim over, and the pane is made due through `mark_due`.
    #[test]
    fn the_respawn_receiver_hands_its_claim_to_the_prompt_watch() {
        const RESPAWN: &str = include_str!("../session/respawn.rs");
        let call = RESPAWN
            .split_once("spawn_prompt_when_idle(")
            .expect("the receiver types the initial prompt")
            .1;
        let args = call.get(..call.find(");").expect("its end")).unwrap();
        assert!(args.trim_end().ends_with("in_flight,"), "{args}");
        let spawn = source_between(
            "\npub(crate) fn spawn_prompt_when_idle(",
            "\n/// Hold `claim` through `work`",
        );
        assert!(spawn.contains("hold_claim_through("));
        assert!(spawn.contains("crate::terminal::usage_limit::mark_due,"));
    }

    /// The 11:51Z shape (plan
    /// 2026-10-20-account-migration-respawn-dies-during-cli-reinstall-churn): a
    /// resumed pane whose child already EXITED 127 is not read for the full
    /// 3-minute bound — the watch stands down at its first read, naming the
    /// exit code, instead of giving up with a "never painted" reason.
    #[tokio::test(start_paused = true)]
    async fn the_idle_watch_stands_down_at_once_on_an_exited_child() {
        let reads = std::cell::Cell::new(0u32);
        let started = tokio::time::Instant::now();
        let end = watch_for_idle_prompt(
            || {
                reads.set(reads.get() + 1);
                Some(reading(Some(Some(127)), v2_screen(&["$ "], 0, 2)))
            },
            IDLE_WATCH_POLL,
            IdleWait::NUDGE,
        )
        .await;
        assert_eq!(end, IdleWatchEnd::ChildExited(Some(127)));
        assert_eq!(reads.get(), 1, "one read, not the whole bound");
        assert_eq!(started.elapsed(), IDLE_WATCH_POLL);
    }

    /// The other arms of the same loop: an exit with no recorded code, a pane
    /// that is gone, a busy pane, a settled idle prompt (two identical Ready
    /// reads), and a live pane that never paints (gives up at the deadline).
    #[tokio::test(start_paused = true)]
    async fn the_idle_watch_arms() {
        let poll = IDLE_WATCH_POLL;
        let deadline = IDLE_WATCH_DEADLINE;
        let wait = IdleWait::NUDGE;
        assert_eq!(
            watch_for_idle_prompt(
                || Some(reading(Some(None), idle_bypass_screen())),
                poll,
                wait
            )
            .await,
            IdleWatchEnd::ChildExited(None),
            "an exited child wins over a prompt still on its last frame"
        );
        assert_eq!(
            watch_for_idle_prompt(|| None, poll, wait).await,
            IdleWatchEnd::Gone
        );
        let rule = "─".repeat(75);
        let busy = v2_screen(&["✻ Compiling… (esc to interrupt)", &rule, "❯\u{a0}"], 2, 2);
        assert_eq!(
            watch_for_idle_prompt(|| Some(reading(None, busy.clone())), poll, wait).await,
            IdleWatchEnd::Busy
        );
        let reads = std::cell::Cell::new(0u32);
        assert_eq!(
            watch_for_idle_prompt(
                || {
                    reads.set(reads.get() + 1);
                    Some(reading(None, idle_bypass_screen()))
                },
                poll,
                wait
            )
            .await,
            IdleWatchEnd::Ready
        );
        assert_eq!(
            reads.get(),
            2,
            "Ready is debounced over two identical reads"
        );
        let started = tokio::time::Instant::now();
        let end = watch_for_idle_prompt(
            || {
                Some(reading(
                    None,
                    v2_screen(&["$ claude --resume abc", ""], 1, 0),
                ))
            },
            poll,
            wait,
        )
        .await;
        assert!(matches!(end, IdleWatchEnd::GaveUp(_)), "{end:?}");
        assert!(started.elapsed() >= deadline);
    }

    /// The screen every resumed session actually paints: bypass mode, so the
    /// footer carries no `? for shortcuts`. The old literal check never matched
    /// it, and the watcher gave up on every migration nudge and respawn prompt.
    #[test]
    fn an_idle_bypass_mode_prompt_is_ready_without_the_shortcuts_hint() {
        let rule = "─".repeat(75);
        let s = v2_screen(
            &[
                "● Done — the branch is pushed.",
                &rule,
                "❯\u{a0}Try \"write a test for <filepath>\"",
                &rule,
                "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents",
            ],
            2,
            2,
        );
        assert!(
            !super::super::output_scan::normalize(&s.lines.join("\n")).contains("? for shortcuts")
        );
        assert_eq!(probe_idle_prompt(&s), IdlePromptProbe::Ready);
    }

    #[test]
    fn a_working_pane_is_busy_even_with_a_prompt_on_screen() {
        let rule = "─".repeat(75);
        let s = v2_screen(
            &[
                "✻ Compiling… (esc to interrupt)",
                &rule,
                "❯\u{a0}",
                &rule,
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
            ],
            2,
            2,
        );
        assert_eq!(probe_idle_prompt(&s), IdlePromptProbe::Busy);
    }

    /// 2b review fix 6: the marker QUOTED high up the conversation is not a
    /// turn, so the nudge does not stand down as `AlreadyBusy` on it. (The
    /// shared idle predicate still declines such a screen, so the watcher
    /// keeps reading — `NotYet` — rather than submitting.)
    ///
    /// Mutation check: reading the whole screen for the marker again makes
    /// this `Busy`.
    #[test]
    fn a_marker_quoted_in_history_is_not_busy() {
        let rule = "─".repeat(75);
        let mut rows: Vec<String> =
            vec!["● the spinner reads `esc to interrupt` while it works".to_string()];
        rows.extend((0..12).map(|i| format!("  line {i}")));
        rows.extend([
            rule.clone(),
            "❯\u{a0}".to_string(),
            rule,
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
        ]);
        let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
        let prompt_row = refs.len() - 3;
        let s = v2_screen(&refs, prompt_row as u16, 2);
        assert!(
            matches!(probe_idle_prompt(&s), IdlePromptProbe::NotYet(_)),
            "{:?}",
            probe_idle_prompt(&s)
        );
    }

    /// An operator draft on the input line must never receive the prompt
    /// appended to it.
    #[test]
    fn an_unsent_draft_is_not_ready() {
        let rule = "─".repeat(75);
        let s = v2_screen(
            &[
                &rule,
                "❯\u{a0}half typed",
                &rule,
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
            ],
            1,
            12,
        );
        assert!(matches!(probe_idle_prompt(&s), IdlePromptProbe::NotYet(_)));
    }

    #[test]
    fn a_pane_with_no_prompt_drawn_yet_is_not_ready() {
        let s = v2_screen(
            &[
                "$ claude --permission-mode bypassPermissions --resume abc",
                "",
            ],
            1,
            0,
        );
        assert!(matches!(probe_idle_prompt(&s), IdlePromptProbe::NotYet(_)));
    }

    /// The old literal readiness check read the whole screen, so a transcript
    /// row quoting the default-mode hint must not admit an operator's draft.
    #[test]
    fn a_quoted_shortcuts_hint_does_not_admit_a_draft() {
        let rule = "─".repeat(75);
        let s = v2_screen(
            &[
                "● The footer used to read `? for shortcuts`.",
                &rule,
                "❯\u{a0}half typed",
                &rule,
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
            ],
            2,
            12,
        );
        assert!(matches!(probe_idle_prompt(&s), IdlePromptProbe::NotYet(_)));
    }

    // ---- parked limit-stop screens (plan 2026-11-05, Phase 1) ----------------
    //
    // RECONSTRUCTED from the plan's description of the two shapes its vet read
    // on merytshost through the non-mutating
    // `GET /ui-bridge/sdk/terminal/sessions/{id}/text` (panes `ac77c109` /
    // `a3982390`, and `131b4908`); not a byte capture. The banner and footer
    // rows are the measured texts; the surrounding layout, the transcript row
    // and the menu's `❯ 1.` spacing are assumed. The menu test therefore sweeps
    // every cursor position rather than trusting one.

    fn fixture_screen(
        text: &str,
        cursor_row: u16,
        cursor_col: u16,
    ) -> crate::terminal::graceful_exit::ScreenText {
        crate::terminal::graceful_exit::ScreenText {
            lines: text.lines().map(str::to_string).collect(),
            cursor_row,
            cursor_col,
            cursor_row_dim: None,
        }
    }

    const IDLE_UNDER_WEEKLY_BANNER: &str =
        include_str!("fixtures/parked_screens/idle_prompt_under_weekly_banner.txt");
    const RATE_LIMIT_OPTIONS_MENU: &str =
        include_str!("fixtures/parked_screens/rate_limit_options_menu.txt");

    /// An idle, empty `❯` under the weekly-limit banner, bypass footer: the
    /// watcher may submit into it, so a reset-continue reaches these panes.
    #[test]
    fn a_parked_idle_prompt_under_the_weekly_banner_is_ready() {
        let s = fixture_screen(IDLE_UNDER_WEEKLY_BANNER, 4, 2);
        assert_eq!(s.lines[4], "❯\u{a0}");
        assert!(s.lines[1].contains("You've hit your weekly limit"));
        assert_eq!(probe_idle_prompt(&s), IdlePromptProbe::Ready);
    }

    /// The `/rate-limit-options` menu is never `Ready`, wherever the cursor
    /// sits: the idle watcher gives up on it, which is why Phase 2 adopts
    /// runner#2417's one-Esc limit-wait gate.
    #[test]
    fn the_rate_limit_options_menu_is_never_ready() {
        let rows = RATE_LIMIT_OPTIONS_MENU.lines().count();
        assert_eq!(rows, 7);
        for row in 0..rows as u16 {
            for col in 0..=6 {
                let s = fixture_screen(RATE_LIMIT_OPTIONS_MENU, row, col);
                assert!(
                    matches!(probe_idle_prompt(&s), IdlePromptProbe::NotYet(_)),
                    "cursor ({row},{col}) read {:?}",
                    probe_idle_prompt(&s)
                );
            }
        }
        // The pointer row itself is refused as a dialog, not as "no prompt".
        let on_pointer = fixture_screen(RATE_LIMIT_OPTIONS_MENU, 4, 3);
        assert!(
            matches!(probe_idle_prompt(&on_pointer), IdlePromptProbe::NotYet(ref why) if why.contains("numbered choice")),
            "{:?}",
            probe_idle_prompt(&on_pointer)
        );
    }

    #[test]
    fn ready_is_submitted_only_on_a_second_identical_read() {
        let first = v2_screen(&["❯\u{a0}"], 0, 2);
        let mut changed = first.clone();
        changed
            .lines
            .insert(0, "  ⎿ SessionStart hook loading".to_string());
        let mut d = ReadyDebounce::default();
        assert!(!d.settled(first.clone()), "one read is never enough");
        assert!(
            !d.settled(changed.clone()),
            "the screen moved between reads"
        );
        assert!(
            d.settled(changed.clone()),
            "two identical idle reads settle"
        );
        d.reset();
        assert!(
            !d.settled(changed),
            "a refusal in between restarts the count"
        );
    }

    /// The `--resume` respawn carries the hook carrier and, with a cached body,
    /// the body-only file — and never the inline flag, since it has no briefing.
    #[test]
    fn resume_respawn_tail_carries_settings_then_the_body_file_only_when_resolved() {
        use crate::session::spawn_prompt::{SystemPromptCarrier, APPEND_SYSTEM_PROMPT_FLAG};
        let settings = vec!["--settings".to_string(), "/h/s.json".to_string()];
        let file = SystemPromptCarrier::File {
            path: std::path::PathBuf::from("/h/spawn-prompts/spawn-1.md"),
            policy_sha: "cd".repeat(32),
        };
        assert_eq!(
            resume_respawn_extra_required(settings.clone(), Some(&file)),
            vec![
                "--settings",
                "/h/s.json",
                "--append-system-prompt-file",
                "/h/spawn-prompts/spawn-1.md"
            ]
        );
        let bare = resume_respawn_extra_required(settings.clone(), None);
        assert_eq!(bare, settings, "no cached body ⇒ exactly today's tail");
        assert!(!bare.iter().any(|a| a == APPEND_SYSTEM_PROMPT_FLAG));
    }

    /// Review A2 / r4 A6: the evidence step itself — an operator template's
    /// `--settings` in the built argv is not hook delivery. With empty hook
    /// args the argv still carries the template's flag, yet the evidence says
    /// "not delivered", so the pane's death counts as a launched CLI and the
    /// cap slot is kept. Wiring the evidence from the argv fails this.
    #[test]
    fn an_operator_settings_flag_is_not_hook_delivery() {
        let cfg = crate::session::launch_spec::LaunchConfig {
            default_template: Some("claude --settings /operator/own.json".to_string()),
            ..Default::default()
        };
        let build = |hook_args: Vec<String>| {
            resume_respawn_argv(
                "/fake/bin/claude",
                "7b4a9fb4-5526-4ab0-b89e-f13b6316874a",
                None,
                &cfg,
                resume_respawn_extra_required(hook_args, None),
            )
        };
        let (argv, carried) = resume_command_with_evidence(Vec::new(), build);
        assert!(
            argv.iter().any(|a| a == "--settings"),
            "fixture: the template's flag reaches the argv: {argv:?}"
        );
        assert!(!carried, "no runner hook args: not delivered");
        let pane = super::super::respawn_launch::SpawnedPane {
            terminal_id: "new-1".into(),
            created_at_ms: Some(1_000),
            carried_settings: carried,
        };
        assert!(
            !super::super::respawn_launch::death_was_launch_failure(&pane, None),
            "hook delivery unknown: the death counts as launched, the slot is kept"
        );
        let (argv, carried) = resume_command_with_evidence(
            vec!["--settings".to_string(), "hooks.json".to_string()],
            build,
        );
        assert!(carried);
        assert!(
            argv.windows(2).any(|w| w == ["--settings", "hooks.json"]),
            "{argv:?}"
        );
    }

    /// The 2026-09-18 regression: the respawn argv's head was the bare
    /// `claude_bin_path()`, which the PTY spawn resolved against the child's
    /// PATH to the extensionless identity-shim script and `CreateProcessW`
    /// refused (os error 193) — after the source pane had already been closed.
    /// The head must be exactly the binary the caller resolved, verbatim, with
    /// the flags the migration has always carried behind it. The head is passed
    /// in rather than read from the resolver so this reads no process-global
    /// env (`PATH`, `QONTINUI_CLAUDE_BIN`) that other tests in this binary
    /// mutate; the one-line wiring in `spawn_resumed_pane` is
    /// `&spec.claude_bin`, which the caller fills: the migration from its CLI
    /// hold (`cli_availability::launch_with_hold`), the resume door and the
    /// respawn receiver from `claude_cli_spawn::resolve_resume_claude_bin`.
    #[test]
    fn resume_respawn_argv_head_is_the_binary_the_caller_resolved() {
        let bin = if cfg!(windows) {
            r"C:\fake\bin\claude.exe"
        } else {
            "/fake/bin/claude"
        };
        let argv = resume_respawn_argv(
            bin,
            "7b4a9fb4-5526-4ab0-b89e-f13b6316874a",
            Some("claude-opus-5".to_string()),
            &crate::session::launch_spec::LaunchConfig::default(),
            vec!["--settings".to_string(), "hooks.json".to_string()],
        );
        assert_eq!(
            argv[0], bin,
            "head must be the resolved binary verbatim: {argv:?}"
        );
        assert_ne!(argv[0], "claude", "the bare name is the os-error-193 shape");
        assert!(
            argv.windows(2)
                .any(|w| w == ["--permission-mode", "bypassPermissions"]),
            "{argv:?}"
        );
        assert!(
            argv.windows(2).any(|w| w == ["--model", "claude-opus-5"]),
            "{argv:?}"
        );
        assert!(
            argv.windows(2)
                .any(|w| w == ["--resume", "7b4a9fb4-5526-4ab0-b89e-f13b6316874a"]),
            "{argv:?}"
        );
        assert!(
            argv.windows(2).any(|w| w == ["--settings", "hooks.json"]),
            "extra_required tail must survive: {argv:?}"
        );
    }

    /// The slice of this file's source from `start` to the next `end`.
    fn source_between(start: &str, end: &str) -> &'static str {
        const SRC: &str = include_str!("account_migration.rs");
        let from = SRC.find(start).expect("start marker");
        let rest = SRC.get(from..).expect("a char boundary");
        rest.get(..rest.find(end).expect("end marker"))
            .expect("a char boundary")
    }

    /// A1 + A3 wiring no unit test reaches: `confirm_migration` takes the
    /// hand-off hold before the respawn, and hands its in-flight claim to the
    /// follow-up (when auto-continue is on) rather than dropping it.
    ///
    /// Mutation checks: removing the hold, taking it after
    /// `confirm_respawn`, or passing `None` as the follow-up's claim fails it.
    #[test]
    fn the_migration_holds_its_hand_off_and_hands_its_claim_to_the_follow_up() {
        let body = source_between("\nasync fn confirm_migration(", "\nfn outcome_result(");
        let hold = body
            .find("migration_handoff::hold_handoff(&record.claude_session_id)")
            .expect("the hand-off hold");
        let respawn = body
            .find("respawn_liveness::confirm_respawn(")
            .expect("the respawn");
        assert!(hold < respawn, "held before the first spawn");
        assert!(
            body.contains("let _handoff_hold ="),
            "bound, not dropped at once"
        );
        assert!(
            body.contains("in_flight.take()"),
            "the claim is handed over"
        );
        let spawn = body
            .split_once("followup::spawn_post_migration(")
            .expect("the follow-up")
            .1;
        assert!(
            spawn.contains("followup_claim,"),
            "the follow-up receives the claim"
        );
    }

    /// Review r9 A5: the stall finding's owner record is read AFTER the
    /// respawn — from the store, by the session's id, so it names the new
    /// pane's terminal — and falls back to the record re-read under the
    /// guard, never the caller's older copy.
    ///
    /// Mutation checks: passing `current_record` (or `record`) straight
    /// through, or reading the store before the respawn's outcome is known,
    /// fails it.
    #[test]
    fn the_stall_owner_is_the_record_read_after_the_respawn() {
        let body = source_between("\nasync fn confirm_migration(", "\nfn outcome_result(");
        let outcome = body
            .find("let new_terminal_id = match outcome_result(")
            .expect("the respawn's outcome");
        let spawn = body
            .find("followup::spawn_post_migration(")
            .expect("the follow-up");
        let owner = body
            .get(spawn..)
            .expect("a char boundary")
            .split_once("owner_record: ")
            .expect("the owner record")
            .1;
        let owner = owner.get(..owner.find("),").expect("its end") + 1).unwrap();
        assert!(outcome < spawn, "read after the respawn resolved");
        let compact: String = owner.split_whitespace().collect();
        assert_eq!(
            compact,
            "store.get(&record.claude_session_id).unwrap_or_else(||current_record.clone())",
            "the post-respawn store read, falling back to the guarded re-read"
        );
    }

    /// Round-21 R4: production's follow-up passes
    /// `usage_limit::mark_due` as `run_claimed`'s `on_release` — the end-to-end
    /// test `a_limit_menu_during_the_catch_up_ends_it_and_rescans_once_released`
    /// (followup_tests.rs) hands in its own closure, so it cannot see the
    /// production wiring.
    ///
    /// Mutation checks: passing a no-op (`|_| {}`) or any other function as
    /// `on_release`, or dropping the argument, fails it; so does moving
    /// `mark_due` ahead of the `then` closure.
    #[test]
    fn the_follow_up_makes_the_pane_due_once_its_claim_is_released() {
        const SRC: &str = include_str!("account_migration/followup.rs");
        let from = SRC
            .find("\npub(crate) fn spawn_post_migration(")
            .expect("spawn_post_migration");
        let rest = SRC.get(from..).expect("a char boundary");
        let body = rest
            .get(..rest.find("\n}\n").expect("the end of its body"))
            .expect("a char boundary");
        let call = body
            .split_once("run_claimed(")
            .expect("spawns run_claimed")
            .1;
        let then = call
            .find("move |gate| run(p, gate),")
            .expect("the `then` closure");
        let on_release = call
            .find("crate::terminal::usage_limit::mark_due,")
            .expect("on_release is usage_limit::mark_due");
        assert!(then < on_release, "mark_due is the argument after `then`");
    }

    /// A reset-continue holds the session in the ONE in-flight registry: it
    /// does not start while another mover holds the session, and while it
    /// holds it no mover (a migration, the resume door) can start.
    #[test]
    fn a_reset_continue_and_a_mover_exclude_each_other() {
        let sid = "test/account_migration/continue-vs-mover";
        let door =
            crate::session::in_flight::SessionInFlight::claim(sid, "resume-door").expect("free");
        assert_eq!(claim_for_continue(sid).unwrap_err(), "resume-door");
        drop(door);
        let continuing = claim_for_continue(sid).expect("free again");
        assert_eq!(
            crate::session::in_flight::SessionInFlight::claim(sid, "account-migration")
                .unwrap_err(),
            CONTINUE_IN_FLIGHT_HOLDER
        );
        drop(continuing);
        assert!(!crate::session::in_flight::is_in_flight(sid));
    }

    /// A continue refused by a real mover re-parks its stop; one refused by
    /// another continue of the same session leaves the stop to that run.
    #[test]
    fn only_a_mover_not_a_sibling_continue_makes_a_refused_continue_repark() {
        assert!(continue_refusal_reparks("resume-door"));
        assert!(continue_refusal_reparks("account-migration"));
        assert!(continue_refusal_reparks("respawn-receiver"));
        assert!(!continue_refusal_reparks(CONTINUE_IN_FLIGHT_HOLDER));
    }

    /// The continue path holds that claim for the whole function, taken
    /// before it touches the pane. A claim refused by a mover re-parks the stop
    /// and returns; one refused by another continue of the same session
    /// returns without a park, because that run settles the stop.
    #[test]
    fn the_continue_claims_the_session_before_it_touches_the_pane() {
        let body = source_between(
            "\nasync fn continue_after_reset(",
            "\n/// The in-flight registry holder",
        );
        let claim = body
            .find("let _in_flight = match claim_for_continue(")
            .expect("the continue binds its claim for the whole function");
        let menu = body.find("close_rate_limit_menu(").expect("the menu Esc");
        assert!(claim < menu, "the claim comes before the first keystroke");
        let (_, refused) = body.split_once("Err(holder)").expect("the refusal arm");
        let refused = refused
            .split_once("\n        }\n    };")
            .map_or(refused, |(arm, _)| arm);
        assert!(
            refused.contains("park_stop("),
            "a refused continue re-parks"
        );
        assert!(
            refused.contains("return HintEnd::Parked;"),
            "a refused continue stops there"
        );
    }

    /// Source pins on wiring no unit test reaches (plan 2026-11-05 Phase 2):
    /// the migration records when it moved a session, and the usage-limit
    /// handler leaves every gate to `limit_hint::run_hint` (which a fake env
    /// tests) and parks a refused stop instead of reporting it as skipped.
    #[test]
    fn the_hint_handler_keeps_no_gate_of_its_own_and_the_migration_stamps_itself() {
        let migrate = source_between("\nasync fn confirm_migration(\n", "\nfn emit_skipped(");
        assert_eq!(
            migrate.matches("note_migrated(").count(),
            2,
            "confirm_migration stamps on the proven arm and the Unconfirmed arm"
        );
        let handler = source_between(
            "pub async fn handle_usage_limit_hint(",
            "\nstruct ProdHintEnv",
        );
        let (before, after) = handler
            .split_once("run_hint(")
            .expect("the handler runs the hint path");
        for gate in [
            "get_claude_config_dirs",
            "auto_migrate_on_token_exhaustion",
            "auto_continue_after_limit_reset",
            "finished_at",
        ] {
            assert!(!before.contains(gate), "{gate} read before run_hint");
        }
        assert_eq!(after.matches("report_migration_refused(").count(), 2);
        assert!(!after.contains("emit_skipped(&app, &record, &src, \""));
        // A no-target refusal gives its cap slot back: the target pick runs
        // inside `admit_hint`, whose `CapSlot` refunds on drop when no target
        // is found (pinned by `admit_hint`'s own tests).
        let (admit, rest) = after
            .split_once("pick_migration_target(")
            .expect("the target pick");
        assert!(
            admit.contains("admit_hint("),
            "the target pick runs inside admit_hint, which holds the cap slot"
        );
        assert!(
            rest.contains("NoUsableTarget"),
            "the no-target refusal parks"
        );
        let env = source_between("for ProdHintEnv<'_> {", "\n}\n");
        assert!(env.contains("self.record.finished_at.is_some()"));
        assert!(env.contains("hint_switches(&crate::settings::get_ai_settings().claude_cli)"));
        // The rest of the one-liners: each reads or writes the runner's own
        // state for THIS session, account and pane.
        let env: String = env.split_whitespace().collect();
        for one_liner in [
            "crate::settings::get_claude_config_dirs().len()",
            "read_limit_stop(self.record,self.src).await",
            "ai_settings::refresh_account_usage_snapshot().await",
            "ai_settings::probe_account_usage(self.src.to_string(),crate::commands::ai_settings::USAGE_PROBE_CONFIRM_MAX_AGE,)",
            "ai_provider::account_known_exhausted(self.src)",
            "ai_settings::probe_result_exhausted(row)",
            "self.store.get(&self.record.claude_session_id).and_then(|r|r.migrated_at)",
            "l.note_unknown_park(&self.record.claude_session_id,entry_uuid)",
            "l.clear_unknown_parks(&self.record.claude_session_id,entry_uuid)",
            "chrono::Utc::now().timestamp_millis()",
            "park_stop(self.app,self.record,self.src,entry_uuid,due_at_ms,reason,);",
            "with_parks(|p|p.forget(&self.record.terminal_id))",
            "continue_after_reset(self.app,self.record,self.src,stop).await",
        ] {
            assert!(env.contains(one_liner), "ProdHintEnv lost {one_liner}");
        }
        // One hint per session at a time: bound for the whole handler, before
        // the identity read and the decision.
        let guard = before
            .find("let Some(_running_hint) = super::limit_hint::RunningHint::begin(")
            .expect("the handler holds the running-hint guard");
        let identity = before
            .find("resolve_migration_subject(")
            .expect("the identity read");
        assert!(guard < identity);
    }

    #[test]
    fn migration_cap_allows_then_blocks() {
        let sid = "test/account_migration/cap-session";
        let base = 1_750_000_000_000i64;
        assert!(migration_cap_permits(sid, base));
        assert!(migration_cap_permits(sid, base + 1000));
        assert!(migration_cap_permits(sid, base + 2000));
        assert!(
            !migration_cap_permits(sid, base + 3000),
            "4th migration within the window must be blocked"
        );
        // Outside the 24h window the old entries age out.
        assert!(migration_cap_permits(
            sid,
            base + MIGRATION_CAP_WINDOW_MS + 4000
        ));
    }

    // ---- one migration in flight per session (W1) ----------------------------

    /// A minimal open record for `sid` in `terminal`, under `config_dir`.
    fn session_record(
        sid: &str,
        terminal: &str,
        config_dir: Option<&str>,
    ) -> TerminalSessionRecord {
        serde_json::from_value(json!({
            "claudeSessionId": sid,
            "configDir": config_dir,
            "workingDir": "D:\\qontinui-root",
            "pageId": "default",
            "zoneIndex": 0,
            "terminalId": terminal,
            "openedAt": 1,
            "lastSeenAt": 1,
            "state": "open",
            "finishSynced": false,
        }))
        .expect("a minimal TerminalSessionRecord")
    }

    #[test]
    fn a_second_migration_of_the_same_session_is_refused_while_one_is_in_flight() {
        let sid = "test/account_migration/in-flight";
        let rec = session_record(sid, "t-1", Some("C:/a"));
        let held = begin_migration(&rec, "C:/a", || Some(rec.clone())).expect("first one starts");
        let refusal = begin_migration(&rec, "C:/a", || Some(rec.clone())).unwrap_err();
        assert_eq!(
            refusal,
            MigrationRefusal::InFlight {
                session: sid.to_string(),
                holder: IN_FLIGHT_HOLDER,
            }
        );
        assert_eq!(
            refusal.to_string(),
            format!("migration already in flight for {sid} (held by account-migration)")
        );
        // ONE registry: a resume-door or respawn-receiver claim on the same
        // session refuses a migration too, naming its holder.
        let other_mover = "test/account_migration/in-flight-resume-door";
        let door = crate::session::in_flight::SessionInFlight::claim(other_mover, "resume-door")
            .expect("the door claims first");
        let door_rec = session_record(other_mover, "t-3", Some("C:/a"));
        assert_eq!(
            begin_migration(&door_rec, "C:/a", || Some(door_rec.clone())).unwrap_err(),
            MigrationRefusal::InFlight {
                session: other_mover.to_string(),
                holder: "resume-door",
            }
        );
        drop(door);
        assert!(begin_migration(&door_rec, "C:/a", || Some(door_rec.clone())).is_ok());
        let other = session_record("test/account_migration/in-flight-other", "t-2", None);
        assert!(
            begin_migration(&other, "C:/a", || Some(other.clone())).is_ok(),
            "another session is not blocked"
        );
        drop(held);
        assert!(
            begin_migration(&rec, "C:/a", || Some(rec.clone())).is_ok(),
            "the slot is free once the first migration ends"
        );
    }

    #[test]
    fn the_in_flight_slot_is_released_after_an_error_return_a_panic_and_a_moved_refusal() {
        let sid = "test/account_migration/release";
        let rec = session_record(sid, "t-1", Some("C:/a"));
        // An early error return (`?`) while the guard is held.
        let failing = || -> Result<(), String> {
            let _guard =
                begin_migration(&rec, "C:/a", || Some(rec.clone())).map_err(|r| r.to_string())?;
            Err("the carry failed".to_string())
        };
        assert!(failing().is_err());
        assert!(begin_migration(&rec, "C:/a", || Some(rec.clone())).is_ok());
        // A panic while the guard is held.
        let panicked = std::panic::catch_unwind(|| {
            let _guard = begin_migration(&rec, "C:/a", || Some(rec.clone())).unwrap();
            panic!("the migration panicked");
        });
        assert!(panicked.is_err());
        assert!(begin_migration(&rec, "C:/a", || Some(rec.clone())).is_ok());
        // A refusal by the moved-check releases the slot it took.
        let moved = session_record(sid, "t-1", Some("C:/b"));
        assert!(begin_migration(&rec, "C:/a", || Some(moved.clone())).is_err());
        assert!(begin_migration(&rec, "C:/a", || Some(rec.clone())).is_ok());
    }

    #[test]
    fn a_session_that_already_moved_is_refused() {
        let sid = "test/account_migration/moved";
        let seen = session_record(sid, "t-1", Some("C:/a"));
        // The record now says the session runs under C:/b (a migration that
        // finished while this one waited).
        let now = session_record(sid, "t-9", Some("C:/b"));
        let refusal = begin_migration(&seen, "C:/a", || Some(now.clone())).unwrap_err();
        assert_eq!(
            refusal,
            MigrationRefusal::AlreadyMoved {
                to: "C:/b".to_string()
            }
        );
        assert_eq!(refusal.to_string(), "session already moved to C:/b");
        // Same account, another terminal: moved too.
        let rehosted = session_record(sid, "t-9", Some("C:/a"));
        assert!(matches!(
            begin_migration(&seen, "C:/a", || Some(rehosted.clone())),
            Err(MigrationRefusal::AlreadyMoved { .. })
        ));
        // Gone from the store.
        assert!(matches!(
            begin_migration(&seen, "C:/a", || None),
            Err(MigrationRefusal::Unknown { .. })
        ));
        // Unchanged, or never pinned to an account: proceeds.
        assert!(begin_migration(&seen, "C:/a", || Some(seen.clone())).is_ok());
        let unpinned = session_record(sid, "t-1", None);
        assert!(begin_migration(&unpinned, "C:/a", || Some(unpinned.clone())).is_ok());
    }

    /// The "already moved" check compares the re-read record with the
    /// caller's own snapshot, as paths — never with the registry-derived
    /// `src` ALONE for a pinned record (either one matching is no move; see
    /// `a_record_corrected_to_the_resolved_source_is_not_a_move`). The same
    /// account spelled differently (by
    /// the store or by the registry), and a registry that names the account
    /// the process really runs under while the record is stale, are not
    /// moves.
    ///
    /// Mutation checks: comparing the strings (`!=`) fails the first
    /// assertion; comparing against `src` instead of the snapshot fails the
    /// third.
    #[test]
    fn the_same_account_spelled_differently_is_not_a_move() {
        let sid = "test/account_migration/spelling";
        let seen = session_record(sid, "t-1", Some("/claude/.claude-lukas"));
        let respelled = session_record(sid, "t-1", Some("/claude/./.claude-lukas/"));
        assert!(
            begin_migration(&seen, "/claude/.claude-lukas", || Some(respelled.clone())).is_ok(),
            "the store re-spelled the same account"
        );
        assert!(
            begin_migration(&seen, "/claude/./.claude-lukas", || Some(seen.clone())).is_ok(),
            "the registry spells the same account differently"
        );
        assert!(
            begin_migration(&seen, "/claude/.claude-niklas", || Some(seen.clone())).is_ok(),
            "the record is unchanged since the caller read it; src is the registry's account"
        );
    }

    /// A5 — the writer anchor re-read under the guard. A `claude` relaunched
    /// in the pane after the identity proof (a different pid, or the same pid
    /// with another start time) refuses; an unreadable re-read keeps the
    /// proven anchor; with no proven anchor the re-read stands.
    ///
    /// Mutation checks: returning `proven` unconditionally fails the first
    /// two assertions (the pre-fix behaviour: the sync keyed to a dead pid);
    /// returning `now` unconditionally fails the third; comparing pids alone
    /// fails the second.
    #[test]
    fn a_claude_relaunched_after_the_identity_proof_refuses_the_migration() {
        let sid = "test/account_migration/writer-changed";
        let proven = ProcIdentity {
            pid: 100,
            started_at: 1_000,
        };
        let relaunched = ProcIdentity {
            pid: 200,
            started_at: 2_000,
        };
        assert_eq!(
            settle_old_writer(sid, Some(proven), Some(relaunched)),
            Err(MigrationRefusal::WriterChanged {
                session: sid.to_string(),
                was: 100,
                now: 200,
            })
        );
        let pid_reused = ProcIdentity {
            pid: 100,
            started_at: 3_000,
        };
        assert!(
            settle_old_writer(sid, Some(proven), Some(pid_reused)).is_err(),
            "the same pid with another start time is another process"
        );
        assert_eq!(
            settle_old_writer(sid, Some(proven), None),
            Ok(Some(proven)),
            "an unreadable re-read is UNKNOWN, not gone"
        );
        assert_eq!(
            settle_old_writer(sid, Some(proven), Some(proven)),
            Ok(Some(proven))
        );
        assert_eq!(
            settle_old_writer(sid, None, Some(relaunched)),
            Ok(Some(relaunched)),
            "no proven anchor: the one taken under the guard stands"
        );
        assert_eq!(settle_old_writer(sid, None, None), Ok(None));
        // Round-20 A2: the same pid with an UNKNOWN start time on either side
        // is not provably another process — never refused. Round-21 R5: of
        // the two, the identity with a KNOWN start is kept, so a later
        // `alive_in` can still detect pid reuse. Mutation check: keeping
        // `was` unconditionally fails the second assertion.
        let start_unknown = ProcIdentity {
            pid: 100,
            started_at: 0,
        };
        assert_eq!(
            settle_old_writer(sid, Some(proven), Some(start_unknown)),
            Ok(Some(proven)),
            "(P,T) proven, (P,0) re-read: kept"
        );
        assert_eq!(
            settle_old_writer(sid, Some(start_unknown), Some(proven)),
            Ok(Some(proven)),
            "(P,0) proven, (P,T) re-read: the KNOWN start is kept (round-21 R5)"
        );
        assert!(
            settle_old_writer(sid, Some(start_unknown), Some(relaunched)).is_err(),
            "an unknown start does not excuse a different pid"
        );
    }

    /// A record CORRECTED to the resolved `src` between the two checks (the
    /// binder's identity repair writing the provider's account into a record
    /// that named another) is not a move: the second check, which runs after
    /// the carry, must not refuse it. A record naming a third account still
    /// is one.
    ///
    /// Mutation check: dropping the `src` arm of the comparison (comparing
    /// against the caller's snapshot alone, as af9cbab2b did) fails the first
    /// assertion; dropping the snapshot arm fails
    /// `the_same_account_spelled_differently_is_not_a_move`.
    #[test]
    fn a_record_corrected_to_the_resolved_source_is_not_a_move() {
        let sid = "test/account_migration/corrected-to-src";
        let seen = session_record(sid, "t-1", Some("/claude/.claude-lukas"));
        let corrected = session_record(sid, "t-1", Some("/claude/./.claude-niklas"));
        assert_eq!(
            still_migratable(&seen, "/claude/.claude-niklas", Some(corrected.clone())),
            Ok(()),
            "the record now names the account the pane provably runs under"
        );
        let elsewhere = session_record(sid, "t-1", Some("/claude/.claude-tiohorst"));
        assert_eq!(
            still_migratable(&seen, "/claude/.claude-niklas", Some(elsewhere)),
            Err(MigrationRefusal::AlreadyMoved {
                to: "/claude/.claude-tiohorst".to_string()
            }),
            "neither the snapshot's account nor src: a real move"
        );
    }

    /// A record that really moved after the caller read it is refused —
    /// pinned or not when the caller read it.
    #[test]
    fn a_record_that_really_moved_is_refused() {
        let sid = "test/account_migration/really-moved";
        let seen = session_record(sid, "t-1", Some("/claude/.claude-lukas"));
        let moved = session_record(sid, "t-1", Some("/claude/.claude-niklas"));
        assert_eq!(
            begin_migration(&seen, "/claude/.claude-lukas", || Some(moved.clone())).unwrap_err(),
            MigrationRefusal::AlreadyMoved {
                to: "/claude/.claude-niklas".to_string()
            }
        );
        let unpinned = session_record(sid, "t-1", None);
        assert!(matches!(
            begin_migration(&unpinned, "/claude/.claude-lukas", || Some(moved.clone())),
            Err(MigrationRefusal::AlreadyMoved { .. })
        ));
    }

    // ---- the hint's transcript read sees a background subagent's stop -------
    // (plan 2026-11-05 Phase 3, coord finding 1776d1cf)

    /// The read every hint makes, through the session record the way the
    /// handler resolves it: a stop recorded only in the session's background
    /// subagent transcript, after its last main-thread turn, reads Stopped.
    #[tokio::test]
    async fn the_hint_read_sees_a_background_subagent_stop() {
        let config = tempfile::tempdir().expect("tempdir");
        let working_dir = "/work/limit-reentry-proj";
        let sid = "0f1e2d3c-4b5a-4968-8776-655443322110";
        let project = config
            .path()
            .join("projects")
            .join(super::super::transcript::encode_project_path(working_dir));
        let subagents = project.join(sid).join("subagents");
        std::fs::create_dir_all(&subagents).expect("mkdir");
        std::fs::write(
            project.join(format!("{sid}.jsonl")),
            include_str!("fixtures/limit_stop/subagent_parent.jsonl"),
        )
        .expect("write main");
        std::fs::write(
            subagents.join("agent-a0c1d2e3f4a5b6c7d.jsonl"),
            include_str!("fixtures/limit_stop/subagent_stop.jsonl"),
        )
        .expect("write subagent");
        let mut rec = session_record(sid, "t-1", None);
        rec.working_dir = Some(working_dir.to_string());
        let src = config.path().to_str().expect("utf-8 path");
        match read_limit_stop(&rec, src).await {
            super::super::limit_stop::LimitStopRead::Stopped(stop) => {
                assert_eq!(stop.entry_uuid, "5a000004-0000-4000-8000-000000000004");
                assert_eq!(stop.resets_at_ms, Some(1_795_032_000_000));
            }
            other => panic!("expected the subagent's stop, read {other:?}"),
        }
    }

    // ---- the guard's async shape (S6) ---------------------------------------

    /// The migration future dropped while it is still in its async prepare
    /// step — before the blocking task that would take over the guard was
    /// spawned — releases the slot with it.
    #[tokio::test]
    async fn dropping_the_migration_before_its_blocking_spawn_releases_the_slot() {
        use std::future::Future;
        let sid = "test/account_migration/dropped-before-spawn";
        let rec = session_record(sid, "t-1", Some("C:/a"));
        let mut migration = Box::pin(run_migration_guarded(
            || begin_migration(&rec, "C:/a", || Some(rec.clone())),
            // An async prepare that never completes.
            std::future::pending::<()>,
            |()| -> Result<(), String> { unreachable!("the blocking work is never spawned") },
        ));
        // One poll: the guard is taken, then the future parks in `prepare`.
        std::future::poll_fn(|cx| {
            assert!(migration.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(
            matches!(
                begin_migration(&rec, "C:/a", || Some(rec.clone())),
                Err(MigrationRefusal::InFlight { .. })
            ),
            "the parked migration holds the slot"
        );
        drop(migration);
        assert!(
            begin_migration(&rec, "C:/a", || Some(rec.clone())).is_ok(),
            "dropping it before the blocking spawn released the slot"
        );
    }

    /// Held through the blocking work, released when it ends; a failure and a
    /// refusal are typed apart, and a refusal prepares and runs nothing.
    #[tokio::test]
    async fn the_guarded_migration_holds_the_slot_through_its_work_and_types_a_refusal() {
        let sid = "test/account_migration/guarded";
        let rec = session_record(sid, "t-1", Some("C:/a"));
        let probe = rec.clone();
        let out = run_migration_guarded(
            || begin_migration(&rec, "C:/a", || Some(rec.clone())),
            || std::future::ready(7),
            move |prepared| -> Result<_, String> {
                let refused = matches!(
                    begin_migration(&probe, "C:/a", || Some(probe.clone())),
                    Err(MigrationRefusal::InFlight { .. })
                );
                Ok((prepared, refused))
            },
        )
        .await
        .map(|(_guard, out)| out)
        .expect("the migration runs");
        assert_eq!(
            out,
            (7, true),
            "prepare's output reaches the work, under the guard"
        );
        assert!(begin_migration(&rec, "C:/a", || Some(rec.clone())).is_ok());

        let failed = run_migration_guarded(
            || begin_migration(&rec, "C:/a", || Some(rec.clone())),
            || std::future::ready(()),
            |()| -> Result<(), String> { Err("the carry failed".to_string()) },
        )
        .await;
        assert!(matches!(failed, Err(MigrateError::Failed(ref e)) if e == "the carry failed"));
        assert!(begin_migration(&rec, "C:/a", || Some(rec.clone())).is_ok());

        let refused = run_migration_guarded(
            || {
                begin_migration(&rec, "C:/a", || {
                    Some(session_record(sid, "t-1", Some("C:/b")))
                })
            },
            || async { panic!("a refused migration prepares nothing") },
            |()| -> Result<(), String> { unreachable!() },
        )
        .await;
        let Err(MigrateError::Refused(refusal)) = refused else {
            panic!("expected a refusal, got {refused:?}");
        };
        assert_eq!(
            MigrateError::Refused(refusal.clone()).to_string(),
            refusal.to_string(),
            "the manual command's UI string is the refusal's own sentence"
        );
    }

    // ---- the auto path's answer to a refusal (W1) ----------------------------

    /// What `settle_hint_migration` did: (unrecorded, skipped reason).
    fn settle(
        sid: &str,
        stamp: i64,
        result: Result<MigrationOutcome, MigrateError>,
    ) -> (bool, Option<String>) {
        let mut unrecorded = false;
        let mut skipped = None;
        settle_hint_migration(
            sid,
            stamp,
            stamp + 10,
            result,
            || unrecorded = true,
            |reason| skipped = Some(reason.to_string()),
            || false,
        );
        (unrecorded, skipped)
    }

    /// How many more migrations the cap admits for `sid` at `now` (consumes
    /// them).
    fn cap_left(sid: &str, now: i64) -> usize {
        (0..=MIGRATION_CAP)
            .take_while(|i| migration_cap_permits(sid, now + *i as i64))
            .count()
    }

    #[test]
    fn a_refused_auto_migration_reports_nothing_and_gives_its_cap_slot_back() {
        let base = 1_760_000_000_000i64;
        for (i, refusal) in [
            MigrationRefusal::InFlight {
                session: "s".to_string(),
                holder: IN_FLIGHT_HOLDER,
            },
            MigrationRefusal::AlreadyMoved {
                to: "C:/b".to_string(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let sid = format!("test/account_migration/refused-{i}");
            assert!(migration_cap_permits(&sid, base), "the hint takes a slot");
            let (unrecorded, skipped) = settle(&sid, base, Err(MigrateError::Refused(refusal)));
            assert!(unrecorded, "the picked target must not count as a handoff");
            assert_eq!(skipped, None, "no session-account-migration-skipped");
            assert_eq!(
                cap_left(&sid, base + 10),
                MIGRATION_CAP,
                "the refused hint's slot was given back"
            );
        }
    }

    /// S3 — `SessionLifecycleStore::get` answers closed rows too: a session
    /// whose record is closed by the time the guard re-reads it has no pane to
    /// migrate, and is refused `Closed` on either path (both go through
    /// `begin_migration`). The auto path treats that like any refusal: nothing
    /// reported, the cap slot given back. The slot is released, and a closed
    /// record that also moved is still refused as closed.
    #[test]
    fn a_closed_session_is_refused_and_the_auto_path_refunds_its_cap_slot() {
        let sid = "test/account_migration/closed";
        let seen = session_record(sid, "t-1", Some("C:/a"));
        let mut closed = seen.clone();
        closed.state = "closed".to_string();
        let refusal = begin_migration(&seen, "C:/a", || Some(closed.clone())).unwrap_err();
        assert_eq!(
            refusal,
            MigrationRefusal::Closed {
                session: sid.to_string()
            }
        );
        assert_eq!(
            refusal.to_string(),
            format!("session {sid} is closed — there is no pane to migrate")
        );
        let mut closed_elsewhere = session_record(sid, "t-9", Some("C:/b"));
        closed_elsewhere.state = "closed".to_string();
        assert!(matches!(
            begin_migration(&seen, "C:/a", || Some(closed_elsewhere.clone())),
            Err(MigrationRefusal::Closed { .. })
        ));
        assert!(
            begin_migration(&seen, "C:/a", || Some(seen.clone())).is_ok(),
            "the refusal released the slot, and an open record proceeds"
        );

        let base = 1_760_000_000_000i64;
        assert!(migration_cap_permits(sid, base), "the hint takes a slot");
        let (unrecorded, skipped) = settle(sid, base, Err(MigrateError::Refused(refusal)));
        assert!(unrecorded);
        assert_eq!(skipped, None, "no session-account-migration-skipped");
        assert_eq!(cap_left(sid, base + 10), MIGRATION_CAP);
    }

    /// R9 S5a — the re-check `prepare_migration` runs just before the respawn,
    /// under the guard `begin_migration` took: a pane the operator closed (or
    /// a session that moved, or vanished) while the carry ran is refused with
    /// the typed refusal, without contending for the slot it already holds;
    /// an unchanged open record proceeds. A refusal returned from inside the
    /// guarded work reaches the caller as `Refused`, not as a failure — so
    /// the auto path reports nothing, exactly as for an up-front refusal.
    #[tokio::test]
    async fn a_session_closed_during_the_carry_is_refused_before_the_respawn() {
        let sid = "test/account_migration/closed-mid-carry";
        let seen = session_record(sid, "t-1", Some("C:/a"));
        let held = begin_migration(&seen, "C:/a", || Some(seen.clone())).expect("starts open");
        let mut closed = seen.clone();
        closed.state = "closed".to_string();
        assert_eq!(
            still_migratable(&seen, "C:/a", Some(closed.clone())),
            Err(MigrationRefusal::Closed {
                session: sid.to_string()
            }),
            "closed while the carry ran: no respawn"
        );
        assert_eq!(
            still_migratable(
                &seen,
                "C:/a",
                Some(session_record(sid, "t-1", Some("C:/b")))
            ),
            Err(MigrationRefusal::AlreadyMoved {
                to: "C:/b".to_string()
            })
        );
        assert_eq!(
            still_migratable(
                &seen,
                "C:/a",
                Some(session_record(sid, "t-2", Some("C:/a")))
            ),
            Err(MigrationRefusal::AlreadyMoved {
                to: "terminal t-2".to_string()
            })
        );
        assert_eq!(
            still_migratable(&seen, "C:/a", None),
            Err(MigrationRefusal::Unknown {
                session: sid.to_string()
            })
        );
        assert_eq!(
            still_migratable(&seen, "C:/a", Some(seen.clone())),
            Ok(()),
            "still open, same account, same terminal — and the held slot is no obstacle"
        );
        drop(held);

        let rec = seen.clone();
        let out = run_migration_guarded(
            || begin_migration(&rec, "C:/a", || Some(rec.clone())),
            || std::future::ready(()),
            move |()| -> Result<(), MigrateError> {
                still_migratable(&seen, "C:/a", Some(closed)).map_err(MigrateError::Refused)
            },
        )
        .await
        .map(|(_guard, ())| ());
        assert!(
            matches!(
                out,
                Err(MigrateError::Refused(MigrationRefusal::Closed { .. }))
            ),
            "{out:?}"
        );
        let base = 1_770_000_000_000i64;
        assert!(migration_cap_permits(sid, base));
        let (unrecorded, skipped) = settle(
            sid,
            base,
            out.map(|()| -> MigrationOutcome { unreachable!() }),
        );
        assert!(unrecorded, "a late refusal gives the cap slot back");
        assert_eq!(skipped, None, "and reports nothing");
    }

    #[test]
    fn a_failed_auto_migration_is_reported_and_keeps_its_cap_slot() {
        let base = 1_760_000_000_000i64;
        let sid = "test/account_migration/failed";
        assert!(migration_cap_permits(sid, base));
        let (unrecorded, skipped) = settle(
            sid,
            base,
            Err(MigrateError::Failed("respawn failed".to_string())),
        );
        assert!(unrecorded);
        assert_eq!(skipped.as_deref(), Some("migration-failed: respawn failed"));
        assert_eq!(cap_left(sid, base + 10), MIGRATION_CAP - 1);
    }

    /// The guard is handed BACK with the prefix's output: still held after the
    /// blocking work returns, released only when the caller drops it — the
    /// liveness proof that follows runs under it.
    #[tokio::test]
    async fn the_guard_outlives_the_blocking_prefix_until_the_caller_drops_it() {
        let sid = "test/account_migration/guard-handed-back";
        let rec = session_record(sid, "t-1", Some("C:/a"));
        let (guard, ()) = run_migration_guarded(
            || begin_migration(&rec, "C:/a", || Some(rec.clone())),
            || std::future::ready(()),
            |()| -> Result<(), String> { Ok(()) },
        )
        .await
        .expect("the prefix runs");
        assert!(
            crate::session::in_flight::is_in_flight(sid),
            "the session stays claimed for the proof"
        );
        assert!(matches!(
            begin_migration(&rec, "C:/a", || Some(rec.clone())),
            Err(MigrationRefusal::InFlight { .. })
        ));
        drop(guard);
        assert!(!crate::session::in_flight::is_in_flight(sid));
    }

    /// Only an unconfirmed migration that kept the new pane leaves the session
    /// on `dst`; every other failure must withdraw its handoff.
    #[test]
    fn only_an_unrolled_back_unconfirmed_migration_reached_the_destination() {
        assert!(MigrateError::Unconfirmed {
            new_terminal_id: "new-1".into(),
            rolled_back: false,
        }
        .reached_destination());
        for e in [
            MigrateError::Failed("spawn failed".into()),
            MigrateError::Refused(MigrationRefusal::AlreadyMoved { to: "C:/b".into() }),
            MigrateError::RespawnDied {
                exit_code: Some(127),
                attempts: 3,
                retry_spawn_error: None,
                all_launch_failures: false,
            },
            MigrateError::Unconfirmed {
                new_terminal_id: "new-1".into(),
                rolled_back: true,
            },
        ] {
            assert!(!e.reached_destination(), "{e}");
        }
    }

    /// A died migration whose last retry could not spawn says so in its skip
    /// reason, instead of reading as one more pane that exited.
    #[test]
    fn a_died_migration_names_a_retry_that_could_not_spawn() {
        let e = MigrateError::RespawnDied {
            exit_code: Some(127),
            attempts: 3,
            retry_spawn_error: Some("claude not found".into()),
            all_launch_failures: false,
        };
        assert_eq!(
            e.skip_reason(),
            "respawn-died: exit 127 after 3 attempts; last retry could not spawn: claude not found"
        );
        assert_eq!(e.to_string(), e.skip_reason());
    }

    /// The died / unconfirmed arms reported themselves (they changed panes):
    /// the auto path emits nothing more, keeps the cap slot (a dead respawn
    /// is a hop), and withdraws the handoff unless the new pane kept the row.
    #[test]
    fn a_died_or_unconfirmed_auto_migration_is_not_reported_twice() {
        let base = 1_780_000_000_000i64;
        for (i, (e, handoff_withdrawn)) in [
            (
                MigrateError::RespawnDied {
                    exit_code: Some(127),
                    attempts: 3,
                    retry_spawn_error: None,
                    all_launch_failures: false,
                },
                true,
            ),
            (
                MigrateError::Unconfirmed {
                    new_terminal_id: "new-1".into(),
                    rolled_back: true,
                },
                true,
            ),
            (
                MigrateError::Unconfirmed {
                    new_terminal_id: "new-1".into(),
                    rolled_back: false,
                },
                false,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let sid = format!("test/account_migration/self-reported-{i}");
            assert!(migration_cap_permits(&sid, base));
            let (unrecorded, skipped) = settle(&sid, base, Err(e));
            assert_eq!(unrecorded, handoff_withdrawn, "case {i}");
            assert_eq!(skipped, None, "case {i}: reported once, by the migration");
            assert_eq!(cap_left(&sid, base + 10), MIGRATION_CAP - 1, "case {i}");
        }
    }

    /// Two hints that took slots in the same millisecond: refunding one leaves
    /// the other's.
    #[test]
    fn a_refund_gives_back_exactly_one_slot() {
        let base = 1_760_000_000_000i64;
        let sid = "test/account_migration/refund-one";
        assert!(migration_cap_permits(sid, base));
        assert!(migration_cap_permits(sid, base));
        refund_migration_cap(sid, base, CapRefund::NeverStarted);
        assert_eq!(cap_left(sid, base + 10), MIGRATION_CAP - 1);
        assert!(!refund_migration_cap(
            "test/account_migration/never-capped",
            base,
            CapRefund::NeverStarted
        ));
    }

    #[test]
    fn migration_cap_is_per_session() {
        let base = 1_750_000_000_000i64;
        for i in 0..MIGRATION_CAP {
            assert!(migration_cap_permits("test/cap/a", base + i as i64));
        }
        assert!(!migration_cap_permits("test/cap/a", base + 10));
        assert!(
            migration_cap_permits("test/cap/b", base + 10),
            "an unrelated session is not capped"
        );
    }

    // ---- plan 2026-11-10-migration-holds-for-missing-claude-cli, Phases 4-5 --

    /// `settle_hint_migration` once, after the hint took its slot at `stamp`:
    /// (the cap slots left as it logs them, skipped reason).
    fn settled_cap_left(
        sid: &str,
        stamp: i64,
        result: Result<MigrationOutcome, MigrateError>,
    ) -> (usize, Option<String>) {
        assert!(migration_cap_permits(sid, stamp), "the hint takes a slot");
        let mut skipped = None;
        settle_hint_migration(
            sid,
            stamp,
            stamp + 10,
            result,
            || {},
            |reason| skipped = Some(reason.to_string()),
            || false,
        );
        (migration_cap_left(sid, stamp + 10), skipped)
    }

    fn died(all_launch_failures: bool) -> MigrateError {
        MigrateError::RespawnDied {
            exit_code: Some(1),
            attempts: 3,
            retry_spawn_error: None,
            all_launch_failures,
        }
    }

    fn cli_unavailable() -> MigrateError {
        MigrateError::CliUnavailable {
            waited: std::time::Duration::from_secs(900),
            kind: super::super::cli_availability::LastSeen::Absent,
        }
    }

    /// A failed migration parks only while its pane still has the session: one
    /// that ended with its old pane, or a pane another session took over, has
    /// nothing a park could come back to.
    #[test]
    fn a_session_that_ended_with_its_pane_is_not_still_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::session_lifecycle_store::SessionLifecycleStore::open(
            dir.path().join("terminal-sessions.json"),
        )
        .unwrap();
        let on = |sid: &str| session_record(sid, "t-1", Some("C:/a"));
        let session = on("a");
        assert!(!still_on_its_pane(&store, &session), "no row at all");
        store.record_open(session.clone());
        assert!(still_on_its_pane(&store, &session));
        assert!(
            !still_on_its_pane(&store, &on("b")),
            "another session's pane"
        );
        store.record_close("a", "exited");
        assert!(!still_on_its_pane(&store, &session), "the session ended");
    }

    /// A migration that failed without reaching its destination leaves the
    /// session stopped on its exhausted account: its stop is parked. A
    /// refusal, a move, and a session that did reach the target park nothing
    /// (plan 2026-11-22-runner-terminal-pages-follow-ups, Phase 8 item 5).
    #[test]
    fn a_failed_migration_parks_its_stop_and_a_refusal_does_not() {
        let unconfirmed = |rolled_back| MigrateError::Unconfirmed {
            new_terminal_id: "new-1".into(),
            rolled_back,
        };
        let refused = |refusal| Err(MigrateError::Refused(refusal));
        let confirmed = |to: Option<&str>| HintOutcome::Confirmed {
            migrated_to: to.map(str::to_string),
        };
        let rows: Vec<(&str, Result<MigrationOutcome, MigrateError>, HintOutcome)> = vec![
            ("died", Err(died(false)), HintOutcome::Parked),
            (
                "failed",
                Err(MigrateError::Failed("x".into())),
                HintOutcome::Parked,
            ),
            (
                "spawn-failed",
                Err(MigrateError::SpawnFailed("x".into())),
                HintOutcome::Parked,
            ),
            (
                "cli-unavailable",
                Err(cli_unavailable()),
                HintOutcome::Parked,
            ),
            (
                "the user closed the new pane",
                Err(MigrateError::ClosedByUser),
                confirmed(None),
            ),
            ("rolled back", Err(unconfirmed(true)), HintOutcome::Parked),
            (
                "kept the new pane",
                Err(unconfirmed(false)),
                confirmed(Some("new-1")),
            ),
            (
                "refused: closed",
                refused(MigrationRefusal::Closed {
                    session: "s".into(),
                }),
                confirmed(None),
            ),
            (
                "refused: another mover",
                refused(MigrationRefusal::InFlight {
                    session: "s".into(),
                    holder: "resume-door",
                }),
                HintOutcome::HandledElsewhere,
            ),
            (
                "moved",
                Ok(MigrationOutcome {
                    new_terminal_id: "new-1".into(),
                    from_config_dir: "C:/a".into(),
                    to_config_dir: "C:/b".into(),
                }),
                confirmed(Some("new-1")),
            ),
        ];
        for (i, (arm, result, want)) in rows.into_iter().enumerate() {
            let sid = format!("test/account_migration/settle-parks-{i}");
            let mut parked = false;
            let outcome = settle_hint_migration(
                &sid,
                1,
                2,
                result,
                || {},
                |_| {},
                || {
                    parked = true;
                    true
                },
            );
            assert_eq!(parked, want == HintOutcome::Parked, "{arm}");
            assert_eq!(outcome, want, "{arm}");
        }
        // The production closure parks only while the pane still has the session.
        let handler = source_between(
            "pub async fn handle_usage_limit_hint(",
            "\nfn still_on_its_pane(",
        );
        assert!(handler.contains("if !still_on_its_pane(&store, &record) {"));
        // Not a stop: there is nothing to park, and the failure is told.
        let not_a_stop = settle_hint_migration(
            "test/account_migration/settle-parks-none",
            1,
            2,
            Err(died(false)),
            || {},
            |_| {},
            || false,
        );
        assert_eq!(not_a_stop, confirmed(None));
    }

    /// Phase 5's table: each arm of the automatic path and the slots it
    /// leaves, as literals.
    #[test]
    fn each_settle_arm_leaves_its_literal_cap_left() {
        let base = 1_795_000_000_000i64;
        let migrated = || {
            Ok(MigrationOutcome {
                new_terminal_id: "new-1".into(),
                from_config_dir: "C:/a".into(),
                to_config_dir: "C:/b".into(),
            })
        };
        let refused = || {
            Err(MigrateError::Refused(MigrationRefusal::InFlight {
                session: "s".into(),
                holder: IN_FLIGHT_HOLDER,
            }))
        };
        // `OldPaneClosed` reaches the settle as this refusal (confirm_migration).
        let old_pane_closed = || {
            Err(MigrateError::Refused(MigrationRefusal::Closed {
                session: "s".into(),
            }))
        };
        let rows: Vec<(&str, Result<MigrationOutcome, MigrateError>, usize)> = vec![
            ("refused", refused(), 3),
            ("cli-unavailable", Err(cli_unavailable()), 3),
            ("old-pane-closed", old_pane_closed(), 3),
            // The boolean only; which death shapes set it is pinned per shape in
            // `respawn_liveness::every_died_shape_reports_whether_any_attempt_launched`.
            ("died: all_launch_failures = true", Err(died(true)), 3),
            ("died: all_launch_failures = false", Err(died(false)), 2),
            (
                "spawn-failed: the first spawn failed, no CLI launched",
                Err(MigrateError::SpawnFailed("exec failed".into())),
                3,
            ),
            (
                "unconfirmed",
                Err(MigrateError::Unconfirmed {
                    new_terminal_id: "new-1".into(),
                    rolled_back: true,
                }),
                2,
            ),
            ("alive", migrated(), 2),
            (
                "failed",
                Err(MigrateError::Failed("spawn failed".into())),
                2,
            ),
        ];
        for (i, (arm, result, want)) in rows.into_iter().enumerate() {
            let sid = format!("test/account_migration/settle-table-{i}");
            let (left, _) = settled_cap_left(&sid, base, result);
            assert_eq!(left, want, "{arm}");
        }
    }

    #[test]
    fn a_cli_unavailable_migration_is_reported_with_its_kind_and_the_returned_slot() {
        let e = cli_unavailable();
        assert_eq!(
            e.skip_reason(),
            "migration-failed: claude_cli_unavailable:absent after 900s — the session stays on the old pane"
        );
        assert!(!e.reported_itself(), "the settle reports it");
        assert!(!e.reached_destination());
        let (left, skipped) = settled_cap_left(
            "test/account_migration/cli-unavailable-toast",
            1_796_000_000_000,
            Err(e),
        );
        assert_eq!(left, MIGRATION_CAP);
        assert_eq!(
            skipped.as_deref(),
            Some(
                "migration-failed: claude_cli_unavailable:absent after 900s — the session stays on the old pane (cap slot returned)"
            )
        );
    }

    /// A launch-failure death reports itself (inside `confirm_migration`, a
    /// toast shared with the manual path), so the settle emits nothing and
    /// does not name the refund there — the `cap_left` log carries it.
    #[test]
    fn a_launch_failure_death_is_not_reported_twice_and_names_no_refund() {
        let (left, skipped) = settled_cap_left(
            "test/account_migration/died-launch-failure",
            1_797_000_000_000,
            Err(died(true)),
        );
        assert_eq!(left, MIGRATION_CAP);
        assert_eq!(skipped, None);
    }

    /// D4's no-loop bound, independent of whatever re-fires the hint: however
    /// many launch failures a session has, at most `MIGRATION_CAP` of them
    /// are refunded per window, so the cap still stops it.
    #[test]
    fn launch_failure_refunds_per_session_are_bounded_by_the_cap() {
        let sid = "test/account_migration/refund-bound";
        let base = 1_798_000_000_000i64;
        let mut admitted = 0;
        let mut refunded = 0;
        for i in 0..20i64 {
            let stamp = base + i;
            if !migration_cap_permits(sid, stamp) {
                break;
            }
            admitted += 1;
            if refund_migration_cap(sid, stamp, CapRefund::NeverLaunched) {
                refunded += 1;
            }
        }
        assert_eq!(refunded, MIGRATION_CAP, "refunds stop at the cap");
        assert_eq!(admitted, 2 * MIGRATION_CAP, "then the cap holds");
        assert!(!migration_cap_permits(sid, base + 100));
        // A window later both bounds have rolled over.
        let later = base + MIGRATION_CAP_WINDOW_MS + 1_000;
        assert!(migration_cap_permits(sid, later));
        assert!(refund_migration_cap(sid, later, CapRefund::NeverLaunched));
    }

    /// A refusal's refund (nothing ever started) is not bounded: it cannot
    /// feed a loop, and bounding it would charge a slot for a migration that
    /// never ran.
    #[test]
    fn never_started_refunds_are_not_bounded() {
        let sid = "test/account_migration/refund-never-started";
        let base = 1_799_000_000_000i64;
        for i in 0..(3 * MIGRATION_CAP as i64) {
            assert!(migration_cap_permits(sid, base + i));
            assert!(refund_migration_cap(sid, base + i, CapRefund::NeverStarted));
        }
        assert_eq!(migration_cap_left(sid, base + 100), MIGRATION_CAP);
    }

    #[test]
    fn a_failed_first_spawn_is_reported_and_returns_its_slot() {
        let e = MigrateError::SpawnFailed("exec failed".into());
        assert!(e.returns_cap_slot());
        let (left, skipped) = settled_cap_left(
            "test/account_migration/spawn-failed",
            1_796_500_000_000,
            Err(e),
        );
        assert_eq!(left, MIGRATION_CAP);
        assert_eq!(
            skipped.as_deref(),
            Some("migration-failed: exec failed (cap slot returned)")
        );
    }

    /// Review r3 A11: the automatic path's slot is held in a `CapSlot`, so a
    /// hint that finds no usable target gives it back; a spent cap takes none.
    #[test]
    fn a_hint_with_no_usable_target_gives_its_slot_back() {
        let base = 1_793_000_000_000i64;
        let sid = "test/account_migration/admit-no-target";
        assert_eq!(admit_hint(sid, base, || None).err(), Some(HINT_NO_TARGET));
        assert_eq!(migration_cap_left(sid, base + 10), MIGRATION_CAP);

        // Review r4 A2: an admitted hint's slot is already launched — nothing a
        // cancelled migration drops afterwards can refund it unbounded.
        let (stamp, dst) = admit_hint(sid, base, || Some("C:/b".into())).expect("admitted");
        assert_eq!((stamp, dst.as_str()), (base, "C:/b"));
        assert_eq!(
            migration_cap_left(sid, base + 10),
            MIGRATION_CAP - 1,
            "launched before the migration: kept until the settle decides"
        );

        let full = "test/account_migration/admit-cap-spent";
        for i in 0..MIGRATION_CAP as i64 {
            assert!(migration_cap_permits(full, base + i));
        }
        assert_eq!(
            admit_hint(full, base + 9, || Some("C:/b".into())).err(),
            Some(HINT_CAP_REACHED)
        );
    }

    /// Review r3 A2: the held event names its trigger, so a move the operator
    /// asked for is not toasted as "out of tokens".
    #[test]
    fn the_held_event_names_its_trigger() {
        use crate::coord_drain_state::SpawnOrigin;
        assert_eq!(hold_trigger(SpawnOrigin::OperatorTerminal), "operator");
        assert_eq!(hold_trigger(SpawnOrigin::Respawn), "usage_limit");
    }

    /// A real lifecycle store with `sid` open on `old`, its closes HELD (as
    /// `confirm_respawn`'s close hold does before the first spawn), and a
    /// retry's dead pane `new-1` re-keyed onto it.
    fn held_store(
        sid: &str,
    ) -> (
        tempfile::TempDir,
        crate::session::session_lifecycle_store::SessionLifecycleStore,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::session_lifecycle_store::SessionLifecycleStore::open(
            dir.path().join("terminal-sessions.json"),
        )
        .unwrap();
        store.record_open(session_record(sid, "old", Some("C:/a")));
        store.hold_session_closes(sid);
        store.record_open(session_record(sid, "new-1", Some("C:/b")));
        (dir, store)
    }

    /// Review r4 A1, through the REAL abort (`hold_aborts_for`, which
    /// `MigrationSpawnSpec::hold_aborts` calls): a USER close of a pane this
    /// respawn spawned ends a retry's hold; the first spawn (no pane yet) is
    /// unaffected by it; an exit-close of that pane is not a user close.
    #[test]
    fn a_user_close_of_a_spawned_pane_ends_a_retrys_hold() {
        let sid = "test/account_migration/hold-abort-spawned";
        let (_d, store) = held_store(sid);
        let spawned = vec!["new-1".to_string()];
        assert!(
            !hold_aborts_for(&store, sid, "old", true, &spawned),
            "nothing closed yet"
        );
        assert!(
            !hold_aborts_for(&store, sid, "old", false, &spawned),
            "a retry does not abort on the old pane gone by itself"
        );
        assert!(
            hold_aborts_for(&store, sid, "old", false, &[]),
            "the first spawn does"
        );
        store.record_close_checked(sid, Some("new-1"), "pty-exit");
        assert!(
            !hold_aborts_for(&store, sid, "old", true, &spawned),
            "the dead pane's own exit-close is no user close"
        );
        store.record_close_checked(
            sid,
            Some("new-1"),
            crate::session::session_lifecycle_store::USER_CLOSE_REASON,
        );
        assert!(hold_aborts_for(&store, sid, "old", true, &spawned));
        assert!(
            !hold_aborts_for(&store, sid, "old", true, &[]),
            "the first spawn reads only the old pane"
        );
    }

    /// Review r4 A1: that close ends the held retry PROMPTLY (the next tick,
    /// not at the ceiling) with nothing spawned.
    #[tokio::test(start_paused = true)]
    async fn a_user_close_during_a_retrys_hold_ends_it_with_nothing_spawned() {
        use super::super::cli_availability::{launch_with_hold, CliHold, CliProbe, LastSeen, Look};
        let sid = "test/account_migration/hold-abort-prompt";
        let (_d, store) = held_store(sid);
        struct ClosingProbe<'s> {
            store: &'s crate::session::session_lifecycle_store::SessionLifecycleStore,
            sid: &'s str,
            calls: usize,
        }
        impl CliProbe for ClosingProbe<'_> {
            async fn look(&mut self) -> Look {
                self.calls += 1;
                if self.calls == 2 {
                    self.store.record_close_checked(
                        self.sid,
                        Some("new-1"),
                        crate::session::session_lifecycle_store::USER_CLOSE_REASON,
                    );
                }
                Look::Unlaunchable(LastSeen::Absent)
            }
        }
        let spawned = vec!["new-1".to_string()];
        let mut hold = CliHold::new(
            std::time::Duration::from_secs(900),
            std::time::Duration::from_secs(1),
        );
        let mut probe = ClosingProbe {
            store: &store,
            sid,
            calls: 0,
        };
        let mut spawns = 0;
        let start = tokio::time::Instant::now();
        let out = launch_with_hold(
            &mut hold,
            &mut probe,
            &mut |_| {},
            &mut || hold_aborts_for(&store, sid, "old", true, &spawned),
            |_bin| {
                spawns += 1;
                std::future::ready(Ok(super::super::respawn_launch::SpawnedPane::bare("new-2")))
            },
        )
        .await;
        assert_eq!(
            out,
            Err(super::super::respawn_launch::SpawnNextError::HoldAborted)
        );
        assert_eq!(spawns, 0, "nothing spawned");
        assert_eq!(probe.calls, 2);
        assert_eq!(
            start.elapsed(),
            std::time::Duration::from_secs(2),
            "ended on the next tick"
        );
    }

    /// Review r5 A5: every (held, origin, outcome) gets its closing event as
    /// a literal; a held move always gets exactly one, and a held OPERATOR
    /// move never gets the out-of-tokens `-skipped`.
    #[test]
    fn every_outcome_gets_exactly_one_closing_event() {
        use super::super::respawn_launch::FirstSpawnError;
        use super::super::respawn_liveness::RespawnOutcome as O;
        use crate::coord_drain_state::SpawnOrigin;
        use ClosingEvent::*;
        let outcomes = [
            (
                "alive",
                O::Alive {
                    terminal_id: "t".into(),
                    attempts: 1,
                },
            ),
            ("old-pane-closed", O::OldPaneClosed { attempts: 0 }),
            (
                "not-spawned",
                O::NotSpawned(FirstSpawnError::Spawn("x".into())),
            ),
            ("closed-by-user", O::ClosedByUser { attempts: 1 }),
            (
                "died",
                O::Died {
                    exit_code: Some(1),
                    attempts: 3,
                    retry_spawn_error: None,
                    all_launch_failures: false,
                },
            ),
            (
                "unconfirmed",
                O::Unconfirmed {
                    terminal_id: "t".into(),
                },
            ),
            (
                "rolled-back",
                O::UnconfirmedRolledBack {
                    terminal_id: "t".into(),
                },
            ),
        ];
        // (held, origin) -> expected per outcome, in `outcomes` order.
        let table = [
            (
                (true, SpawnOrigin::Respawn),
                [
                    Migrated,
                    Abandoned,
                    SkippedBySettle,
                    SkippedBySettle,
                    SkippedHere,
                    SkippedHere,
                    SkippedHere,
                ],
            ),
            (
                (false, SpawnOrigin::Respawn),
                [
                    Migrated,
                    Nothing,
                    SkippedBySettle,
                    SkippedBySettle,
                    SkippedHere,
                    SkippedHere,
                    SkippedHere,
                ],
            ),
            (
                (true, SpawnOrigin::OperatorTerminal),
                [
                    Migrated,
                    Abandoned,
                    OperatorFailed,
                    OperatorFailed,
                    OperatorFailed,
                    OperatorFailed,
                    OperatorFailed,
                ],
            ),
            (
                (false, SpawnOrigin::OperatorTerminal),
                [
                    Migrated,
                    Nothing,
                    Nothing,
                    Nothing,
                    SkippedHere,
                    SkippedHere,
                    SkippedHere,
                ],
            ),
        ];
        for ((held, origin), want) in table {
            for ((name, outcome), want) in outcomes.iter().zip(want) {
                let got = closing_event(held, origin, outcome);
                assert_eq!(got, want, "held={held} origin={origin:?} outcome={name}");
                if held {
                    assert_ne!(
                        got, Nothing,
                        "a held toast always gets a closing event: {name}"
                    );
                }
                if held && origin == SpawnOrigin::OperatorTerminal {
                    assert!(
                        !matches!(got, SkippedHere | SkippedBySettle),
                        "a held operator move never gets the out-of-tokens toast: {name}"
                    );
                }
            }
        }
    }

    /// Review r7 C1: every respawn outcome maps to its exact migration
    /// result — the variant and every field the settle and the refund read.
    #[test]
    fn each_outcome_maps_to_its_exact_migration_result() {
        use super::super::cli_availability::{CliUnavailable, LastSeen};
        use super::super::respawn_launch::FirstSpawnError;
        use super::super::respawn_liveness::RespawnOutcome as O;
        let waited = std::time::Duration::from_secs(900);
        assert!(matches!(
            outcome_result(O::Alive { terminal_id: "new".into(), attempts: 2 }, "sid"),
            Ok(t) if t == "new"
        ));
        assert!(matches!(
            outcome_result(
                O::NotSpawned(FirstSpawnError::CliUnavailable(CliUnavailable {
                    waited,
                    last_seen: LastSeen::Changing,
                })),
                "sid"
            ),
            Err(MigrateError::CliUnavailable { waited: w, kind: LastSeen::Changing }) if w == waited
        ));
        assert!(matches!(
            outcome_result(O::NotSpawned(FirstSpawnError::Spawn("exec".into())), "sid"),
            Err(MigrateError::SpawnFailed(e)) if e == "exec"
        ));
        assert!(matches!(
            outcome_result(O::ClosedByUser { attempts: 1 }, "sid"),
            Err(e @ MigrateError::ClosedByUser) if e.to_string().starts_with("closed_by_user:")
        ));
        assert!(matches!(
            outcome_result(O::OldPaneClosed { attempts: 0 }, "sid"),
            Err(MigrateError::Refused(MigrationRefusal::Closed { session })) if session == "sid"
        ));
        assert!(matches!(
            outcome_result(
                O::Died {
                    exit_code: Some(7),
                    attempts: 3,
                    retry_spawn_error: Some("again".into()),
                    all_launch_failures: true,
                },
                "sid"
            ),
            Err(MigrateError::RespawnDied {
                exit_code: Some(7),
                attempts: 3,
                retry_spawn_error: Some(r),
                all_launch_failures: true,
            }) if r == "again"
        ));
        assert!(matches!(
            outcome_result(
                O::Died {
                    exit_code: None,
                    attempts: 1,
                    retry_spawn_error: None,
                    all_launch_failures: false,
                },
                "sid"
            ),
            Err(MigrateError::RespawnDied {
                all_launch_failures: false,
                ..
            })
        ));
        assert!(matches!(
            outcome_result(O::Unconfirmed { terminal_id: "new".into() }, "sid"),
            Err(MigrateError::Unconfirmed { new_terminal_id: t, rolled_back: false }) if t == "new"
        ));
        assert!(matches!(
            outcome_result(O::UnconfirmedRolledBack { terminal_id: "new".into() }, "sid"),
            Err(MigrateError::Unconfirmed { new_terminal_id: t, rolled_back: true }) if t == "new"
        ));
    }

    /// Review r6 A2: the closing event `confirm_migration` emits and the
    /// report the automatic path's `settle_hint_migration` makes agree, over
    /// the errors the migration really builds ([`outcome_result`]): on the
    /// automatic path the settle reports exactly the outcomes `closing_event`
    /// leaves to it, so a held toast gets exactly one closing event; on the
    /// operator path no settle runs, so nothing is left to it.
    #[test]
    fn the_closing_event_and_the_settles_report_agree() {
        use super::super::cli_availability::{CliUnavailable, LastSeen};
        use super::super::respawn_launch::FirstSpawnError;
        use super::super::respawn_liveness::RespawnOutcome as O;
        use crate::coord_drain_state::SpawnOrigin;
        let outcomes = || {
            vec![
                O::Alive {
                    terminal_id: "t".into(),
                    attempts: 1,
                },
                O::OldPaneClosed { attempts: 0 },
                O::OldPaneClosed { attempts: 2 },
                O::NotSpawned(FirstSpawnError::Spawn("x".into())),
                O::NotSpawned(FirstSpawnError::CliUnavailable(CliUnavailable {
                    waited: std::time::Duration::from_secs(900),
                    last_seen: LastSeen::Absent,
                })),
                O::ClosedByUser { attempts: 1 },
                O::Died {
                    exit_code: Some(1),
                    attempts: 3,
                    retry_spawn_error: None,
                    all_launch_failures: true,
                },
                O::Unconfirmed {
                    terminal_id: "t".into(),
                },
                O::UnconfirmedRolledBack {
                    terminal_id: "t".into(),
                },
            ]
        };
        for held in [true, false] {
            for origin in [SpawnOrigin::Respawn, SpawnOrigin::OperatorTerminal] {
                for outcome in outcomes() {
                    let name = format!("{outcome:?}");
                    let closing = closing_event(held, origin, &outcome);
                    // What `settle_hint_migration` itself emits for this
                    // result (review r7 A2: the real settle, not a model of
                    // it). It runs on the automatic path only.
                    let settle_emits = origin == SpawnOrigin::Respawn
                        && match outcome_result(outcome, "sid") {
                            Ok(_) => false,
                            Err(e) => {
                                let mut emitted = false;
                                let sid = format!("closing-agree-{name}");
                                settle_hint_migration(
                                    &sid,
                                    1,
                                    2,
                                    Err(e),
                                    || {},
                                    |_| emitted = true,
                                    || false,
                                );
                                emitted
                            }
                        };
                    assert_eq!(
                        closing == ClosingEvent::SkippedBySettle,
                        settle_emits,
                        "held={held} origin={origin:?} outcome={name}"
                    );
                    let emitted_here = !matches!(
                        closing,
                        ClosingEvent::SkippedBySettle | ClosingEvent::Nothing
                    );
                    if held {
                        assert_eq!(
                            usize::from(emitted_here) + usize::from(settle_emits),
                            1,
                            "a held toast gets exactly one closing event: {name}"
                        );
                    } else {
                        assert!(
                            usize::from(emitted_here) + usize::from(settle_emits) <= 1,
                            "never two closing events: {name}"
                        );
                    }
                }
            }
        }
    }

    /// Review r4 A3: only an operator move that held emits its own closing
    /// `-failed`; the automatic path's settle already reports `-skipped`.
    #[test]
    fn only_a_held_operator_move_emits_its_own_failure() {
        use crate::coord_drain_state::SpawnOrigin;
        assert!(operator_hold_needs_close(
            true,
            SpawnOrigin::OperatorTerminal
        ));
        assert!(
            !operator_hold_needs_close(true, SpawnOrigin::Respawn),
            "the settle reports it"
        );
        assert!(
            !operator_hold_needs_close(false, SpawnOrigin::OperatorTerminal),
            "no held toast"
        );
        assert!(!operator_hold_needs_close(false, SpawnOrigin::Respawn));
    }

    /// Review r3 A3: the abandoned toast says the close came during the CLI
    /// hold only when no pane had been spawned yet.
    #[test]
    fn the_abandoned_reason_depends_on_when_the_old_pane_closed() {
        assert_eq!(
            held_abandoned_reason(0),
            "the old pane closed or exited while the migration waited for the Claude CLI"
        );
        assert_eq!(
            held_abandoned_reason(1),
            "the old pane was closed during the migration"
        );
        assert_eq!(
            held_abandoned_reason(3),
            "the old pane was closed during the migration"
        );
    }

    #[test]
    fn transcript_last_model_prefers_latest_real_model() {
        let tmp =
            std::env::temp_dir().join(format!("qontinui-acctmig-model-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("t.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n",
                "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-4-8\",\"content\":[]}}\n",
                "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-fable-5\",\"content\":[]}}\n",
                "{\"type\":\"assistant\",\"message\":{\"model\":\"<synthetic>\",\"content\":[]}}\n",
                "{\"type\":\"user\",\"message\":{\"content\":\"quoted \\\"assistant\\\" \\\"model\\\" text\"}}\n",
            ),
        )
        .unwrap();
        assert_eq!(
            transcript_last_model(&path).as_deref(),
            Some("claude-fable-5"),
            "synthetic error turns and quoting user turns must be skipped"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn transcript_last_model_missing_file_is_none() {
        assert!(transcript_last_model(Path::new("Z:/nope/never.jsonl")).is_none());
    }

    // ---- continue nudge (plan 2026-10-21-…-forks-live-sessions, Phase 2) ----

    /// A pane-bound record carrying another session's state, built through
    /// serde ([`session_record`]) so a field the store adds later defaults
    /// instead of breaking the fixture.
    fn record(sid: &str) -> TerminalSessionRecord {
        let mut r = session_record(sid, "314176b7", Some(".claude-tiohorst"));
        r.working_dir = Some("D:/w".to_string());
        r.page_id = "page-1".to_string();
        r.zone_index = 3;
        r.title = Some("t".to_string());
        r.last_seen_at = 2;
        r.provider = "claude".to_string();
        r.origin = Some("observed".to_string());
        r.confirmed_at = Some(5);
        r.session_name = Some("old name".to_string());
        r.name_source = Some("operator".to_string());
        r
    }

    /// The `Rebound` correction re-keys the record onto the provider's id and
    /// account, authoritative, on the SAME terminal and placement, and drops
    /// the old session's name.
    ///
    /// Mutation check: leaving `origin` as the record's (`observed`), or
    /// keeping `config_dir`, fails this.
    #[test]
    fn a_rebound_record_is_the_provider_identity_on_the_same_pane() {
        let r = rebound_record(&record("0c4e3025"), "506a0190", ".claude-lukas", None);
        assert_eq!(r.claude_session_id, "506a0190");
        assert_eq!(r.config_dir.as_deref(), Some(".claude-lukas"));
        assert_eq!(
            r.origin.as_deref(),
            Some(crate::session::session_lifecycle_store::ORIGIN_AUTHORITATIVE)
        );
        assert_eq!(r.confirmed_at, None);
        assert_eq!(r.session_name, None);
        assert_eq!(r.terminal_id, "314176b7");
        assert_eq!((r.page_id.as_str(), r.zone_index), ("page-1", 3));
    }

    /// Round-12 W2: a rebound from a FINISHED record that carried a coord
    /// handle and a task run yields a record for the new id with none of the
    /// old session's state: no finish / wind-down / restore stamps, no
    /// handle, no task run, no account label. Pane-scoped facts carry over.
    ///
    /// Mutation check: building the correction with `..record.clone()`
    /// again carries `finished_at`, `handle` and `task_run_id` and fails.
    #[test]
    fn a_rebound_from_a_finished_record_carries_none_of_its_session_state() {
        let mut old = record("0c4e3025");
        old.finished_at = Some(10);
        old.finish_reason = Some("done".to_string());
        old.finish_synced = true;
        old.wind_down_outcome = Some("exited".to_string());
        old.wind_down_at = Some(11);
        old.handle = Some("fleet-handle".to_string());
        old.task_run_id = Some("task-run-1".to_string());
        old.restored_from_boot_at = Some(12);
        old.account_label = Some("erik".to_string());
        old.tenant_id = Some("tenant-a".to_string());
        old.bypass_permissions = Some(true);
        let r = rebound_record(&old, "506a0190", ".claude-lukas", Some(20));
        assert_eq!(r.finished_at, None);
        assert_eq!(r.finish_reason, None);
        assert!(!r.finish_synced);
        assert_eq!(r.wind_down_outcome, None);
        assert_eq!(r.wind_down_at, None);
        assert_eq!(r.handle, None);
        assert_eq!(r.task_run_id, None);
        assert_eq!(r.restored_from_boot_at, None);
        assert_eq!(r.account_label, None);
        assert_eq!(r.confirmed_at, Some(20));
        assert_eq!(
            r.tenant_id, None,
            "a spawn fact: filled from the pane's donors"
        );
        assert_eq!(
            r.spawn_device_default, None,
            "a spawn fact, like the tenant"
        );
        assert_eq!(r.bypass_permissions, Some(true), "pane-scoped");
        assert_eq!(r.working_dir.as_deref(), Some("D:/w"));
        assert_eq!(r.title.as_deref(), Some("t"));
    }

    /// Review r11 A1: a `Rebound` correction built from a RESUMED session's
    /// record does not carry that session's spawn facts onto the provider's
    /// id. The pane: its native pin P (chose B, spawned under A) and the
    /// resumed record X (chose C, default D, re-opened on the pane, so not a
    /// donor). The correction for the provider's id Y, opened through
    /// `record_open` as `commit_correction` opens it, fills B and A from the
    /// pane's donor, and Y's later `/clear` successor reads B as well. An
    /// EXISTING provider record keeps its own tenant.
    ///
    /// Mutation check: copying `tenant_id` / `spawn_device_default` in
    /// `rebound_record` again stamps Y with C (a donor of C to its `/clear`
    /// successor) and overwrites the existing record's tenant — every
    /// assertion on B fails.
    #[test]
    fn a_rebound_correction_takes_the_panes_facts_not_the_resumed_sessions() {
        // The successor's open reaches `settings::load_settings_full`; hold
        // an isolated ambient for the whole test so it never reads the
        // operator's real settings.
        let _amb = crate::test_env::isolated_ambient();
        use crate::session::session_lifecycle_store::{
            SessionLifecycleStore, SpawnDeviceDefault, SuccessorOutcome,
        };
        let sdd = |t: &str| SpawnDeviceDefault {
            tenant_id: Some(t.to_string()),
            unresolvable: false,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        // X existed before this pane: opened elsewhere, then closed.
        let mut x = session_record("x-sid", "t-old", Some("C:/a"));
        x.tenant_id = Some("tenant-c".to_string());
        x.spawn_device_default = Some(sdd("tenant-d"));
        store.record_open(x);
        store.record_close("x-sid", "exited");
        // The pane's own pin, confirmed, then X resumed into it and confirmed.
        let mut pin = session_record("pin-sid", "t-pane", Some("C:/a"));
        pin.tenant_id = Some("tenant-b".to_string());
        pin.spawn_device_default = Some(sdd("tenant-a"));
        pin.confirmed_at = Some(1);
        store.record_open(pin);
        store.record_open(session_record("x-sid", "t-pane", Some("C:/a")));
        store.confirm_session("x-sid");
        let resumed = store.get("x-sid").unwrap();
        assert_eq!(
            (resumed.terminal_id.as_str(), resumed.tenant_id.as_deref()),
            ("t-pane", Some("tenant-c"))
        );

        // The correction for the provider's id Y, as `commit_correction`
        // writes it.
        let correction = rebound_record(&resumed, "y-sid", "C:/b", Some(10));
        store.record_open(correction);
        let y = store.get("y-sid").unwrap();
        assert_eq!(
            y.tenant_id.as_deref(),
            Some("tenant-b"),
            "the pane's tenant"
        );
        assert_eq!(y.spawn_device_default, Some(sdd("tenant-a")));

        // Y's `/clear` successor.
        let mut succ = session_record("succ-sid", "t-pane", Some("C:/b"));
        succ.confirmed_at = Some(11);
        assert!(matches!(
            store.open_successor_if_unchanged("y-sid", succ, None),
            SuccessorOutcome::Opened(_)
        ));
        assert_eq!(
            store.get("succ-sid").unwrap().tenant_id.as_deref(),
            Some("tenant-b"),
            "Y's successor reads B"
        );

        // An EXISTING provider record keeps the tenant it has.
        let mut existing = session_record("z-sid", "t-z", Some("C:/b"));
        existing.tenant_id = Some("tenant-z".to_string());
        store.record_open(existing);
        store.record_open(rebound_record(&resumed, "z-sid", "C:/b", Some(12)));
        assert_eq!(
            store.get("z-sid").unwrap().tenant_id.as_deref(),
            Some("tenant-z")
        );
    }

    /// Review r11 A9, r12 A1: every runner spawn of a pane FOR an existing
    /// session — the account migration, the resume door, the respawn
    /// receiver, all through `spawn_resumed_pane` — re-opens the session's
    /// EXISTING record on the new pane and marks it that pane's donor, so a
    /// `/clear` there inherits the session's facts. The store half runs the
    /// door's own writes: the pinned open the capture hint makes on the new
    /// pane (no donor yet), then the mark `spawn_resumed_pane` makes. The
    /// wiring half: `spawn_resumed_pane` marks the pane it just created, and
    /// each of the three paths spawns through it.
    ///
    /// Mutation checks: dropping the mark from `spawn_resumed_pane` fails the
    /// source assertion; a mark that does not mark leaves the `/clear`
    /// successor with no tenant and no default; a door that spawned its pane
    /// some other way fails the caller assertions.
    #[test]
    fn a_pane_spawned_for_an_existing_session_makes_it_the_panes_donor() {
        let _amb = crate::test_env::isolated_ambient();
        use crate::session::session_lifecycle_store::{SessionLifecycleStore, SpawnDeviceDefault};
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let mut x = session_record("x-sid", "t-old", Some("C:/a"));
        x.tenant_id = Some("tenant-c".to_string());
        x.spawn_device_default = Some(SpawnDeviceDefault {
            tenant_id: Some("tenant-d".to_string()),
            unresolvable: false,
        });
        store.record_open(x);
        // The resume door's pinned open on the pane it created (the capture
        // hint's `claude_session_id`).
        crate::commands::terminal::record_pinned_session_open(
            &store,
            "x-sid".to_string(),
            "t-new".to_string(),
            Some("C:/b".to_string()),
            "D:\\qontinui-root".to_string(),
            "resumed".to_string(),
            "default".to_string(),
            0,
            crate::session::session_lifecycle_store::DEFAULT_PROVIDER.to_string(),
            None,
        );
        assert_eq!(
            store.get("x-sid").unwrap().pane_native_terminal,
            None,
            "the re-open alone makes no donor"
        );
        assert!(crate::commands::terminal::mark_spawned_pane_native(
            &store, "x-sid", "t-new", "test"
        ));
        assert!(
            !crate::commands::terminal::mark_spawned_pane_native(&store, "x-sid", "t-old", "test"),
            "only the terminal it is open on"
        );
        // A `/clear` on the new pane: a brand-new id there.
        store.record_open(session_record("after-clear", "t-new", None));
        let successor = store.get("after-clear").unwrap();
        assert_eq!(
            (
                successor.tenant_id.as_deref(),
                successor
                    .spawn_device_default
                    .as_ref()
                    .and_then(|d| d.tenant_id.as_deref()),
            ),
            (Some("tenant-c"), Some("tenant-d")),
            "the /clear successor inherits the session's facts"
        );

        let body = source_between(
            "\npub(crate) fn spawn_resumed_pane(",
            "\n/// The full PTY-child argv of the `--resume` respawn.",
        );
        let spawned = body
            .find("create_tracked_terminal_session_backend(")
            .expect("the spawn");
        let marked = body
            .find(
                "crate::commands::terminal::mark_spawned_pane_native(
                store.inner(),
                spec.claude_session_id,
                &terminal_id,
                \"spawn_resumed_pane\",
            );",
            )
            .expect("spawn_resumed_pane marks the session the new pane's donor");
        assert!(spawned < marked, "marked after the pane exists");

        let migration = source_between(
            "\n    async fn spawn_with(",
            "\nimpl super::respawn_liveness::RespawnEffects",
        );
        assert!(
            migration.contains("let pane = spawn_resumed_pane("),
            "the migration"
        );
        for (path, src) in [
            ("resume_door.rs", include_str!("../session/resume_door.rs")),
            ("respawn.rs", include_str!("../session/respawn.rs")),
        ] {
            assert!(
                src.contains("crate::terminal::account_migration::spawn_resumed_pane("),
                "{path} spawns through spawn_resumed_pane"
            );
        }
    }

    /// Round-12 W1: on the automatic path an identity refusal is reported
    /// only once the probe has CONFIRMED the account exhausted; an
    /// unconfirmed hint (quoted conversation text) ends silently.
    ///
    /// Mutation check: returning `Some(reason)` regardless of the probe
    /// fails the first assertion.
    #[test]
    fn an_identity_refusal_is_reported_only_on_a_confirmed_exhaustion() {
        let reason = "identity-unresolved(no valid registry row)";
        assert_eq!(identity_refusal_report(reason, false), None);
        assert_eq!(identity_refusal_report(reason, true), Some(reason));
    }

    /// Round-13 W1: on a refusal, the probe reads the RECORD's account in the
    /// roster's spelling, so an exhausted account whose record spells it
    /// differently (backslashes on Windows; a trailing slash elsewhere) still
    /// reports the refusal. The snapshot is keyed by the roster spelling, as
    /// the probe that fills it keys it.
    ///
    /// Mutation check: probing the record's raw spelling misses the snapshot
    /// entry and fails the final assertions.
    #[test]
    fn a_refusal_on_a_respelled_exhausted_account_is_reported() {
        let roster = vec!["C:/claude/.claude-r13w1-exhausted".to_string()];
        let record_spelling = if cfg!(windows) {
            r"C:\claude\.claude-r13w1-exhausted"
        } else {
            "C:/claude/.claude-r13w1-exhausted/"
        };
        crate::ai_provider::record_account_usage(&[(roster[0].clone(), 1.0, None, None, true)]);
        let probe_src = record_source_account_in(Some(record_spelling), || None, &roster)
            .expect("the record names an account");
        assert_eq!(probe_src, roster[0], "probed in the roster's spelling");
        let exhausted = crate::ai_provider::account_known_exhausted(&probe_src);
        for identity in [
            crate::terminal::migration_identity::MigrationIdentity::Unknown(
                "no valid registry row".into(),
            ),
            crate::terminal::migration_identity::MigrationIdentity::MaybeHeldElsewhere {
                pid: 4242,
                why: "its registry row could not be read".into(),
            },
        ] {
            let MigrationVerdict::Refuse { reason } =
                migration_verdict(identity, "sid", MigrationTrigger::UsageLimitHint)
            else {
                panic!("the automatic path refuses an unresolved identity");
            };
            assert_eq!(
                identity_refusal_report(&reason, exhausted),
                Some(reason.as_str())
            );
        }
        // The resolved dir is the fallback, roster-spelled the same way.
        assert_eq!(
            record_source_account_in(None, || Some(record_spelling.to_string()), &roster),
            Some(roster[0].clone())
        );
        assert_eq!(record_source_account_in(None, || None, &roster), None);
    }

    /// Round-12 S7: the operator's target is the current account when it is
    /// the same path under another spelling, not only the same string.
    #[test]
    fn a_respelled_current_account_is_not_a_migration_target() {
        assert!(target_is_current_account(
            "C:/claude/.claude-a",
            "C:/claude/./.claude-a/"
        ));
        assert!(!target_is_current_account(
            "C:/claude/.claude-a",
            "C:/claude/.claude-b"
        ));
        #[cfg(windows)]
        assert!(target_is_current_account(
            r"C:\claude\.claude-A",
            "c:/claude/.claude-a"
        ));
    }

    fn agent(id: &str, description: Option<&str>) -> CarriedSubagent {
        CarriedSubagent {
            agent_id: id.to_string(),
            description: description.map(str::to_string),
        }
    }

    #[test]
    fn with_no_subagent_the_nudge_is_the_existing_text_verbatim() {
        assert_eq!(continue_nudge(&[]), CONTINUE_NUDGE);
    }

    #[test]
    fn carried_subagents_are_named_on_one_line_as_resumable() {
        let text = continue_nudge(&[
            // Whitespace controls AND a non-whitespace one (ESC), which only
            // the control-character scrub removes.
            agent("a10fe2a6718228f32", Some("Finish\nPhase 2\r\tnow\u{1b}[0m")),
            agent("a56400", None),
        ]);
        assert_eq!(
            text.strip_prefix(CONTINUE_NUDGE)
                .expect("the existing text, then the list"),
            " The migration carried 2 subagent transcript(s) to this account, resumable with \
             SendMessage to their agent id: a10fe2a6718228f32 (\"Finish Phase 2 now [0m\"), a56400."
        );
        assert!(
            !text.chars().any(char::is_control),
            "typed into a PTY: a newline would submit early"
        );
    }

    #[test]
    fn a_large_fan_out_is_listed_up_to_the_bound_then_counted() {
        let many: Vec<CarriedSubagent> = (0..NUDGE_MAX_LISTED_SUBAGENTS + 3)
            .map(|i| agent(&format!("a{i:02}"), Some(&"x".repeat(200))))
            .collect();
        let text = continue_nudge(&many);
        assert!(text.contains(&format!("a{:02}", NUDGE_MAX_LISTED_SUBAGENTS - 1)));
        assert!(!text.contains(&format!("a{:02}", NUDGE_MAX_LISTED_SUBAGENTS)));
        assert!(text.ends_with(", and 3 more under this session's subagents/ folder."));
        assert!(text.contains(&format!("\"{}…\"", "x".repeat(NUDGE_MAX_DESCRIPTION_CHARS))));
    }

    // ---- the nudge waits for the step-4b delta sync (S4) ---------------------

    use crate::terminal::session_carry::{DeltaSync, DELTA_SYNC_EXIT_WAIT};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    fn delivery_flag() -> (
        Arc<AtomicBool>,
        impl FnOnce(SyncGate) -> std::future::Ready<()> + Send + 'static,
    ) {
        let delivered = Arc::new(AtomicBool::new(false));
        let flag = delivered.clone();
        (delivered, move |_gate| {
            flag.store(true, Ordering::SeqCst);
            std::future::ready(())
        })
    }

    /// The nudge is not delivered while the delta sync is still running — not
    /// even just short of the deadline — and is delivered as soon as it
    /// reports.
    #[tokio::test(start_paused = true)]
    async fn the_continue_nudge_is_not_delivered_before_the_delta_sync_reports() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (delivered, deliver) = delivery_flag();
        let nudge = tokio::spawn(run_after_delta_sync(
            "t-1".to_string(),
            Some(rx),
            NUDGE_SYNC_WAIT,
            deliver,
        ));
        tokio::time::sleep(NUDGE_SYNC_WAIT - Duration::from_secs(1)).await;
        assert!(
            !delivered.load(Ordering::SeqCst),
            "the nudge fired before the delta sync completed"
        );
        let reported_at = tokio::time::Instant::now();
        tx.send(DeltaSyncOutcome::Synced(DeltaSync::default()))
            .unwrap();
        nudge.await.unwrap();
        assert!(delivered.load(Ordering::SeqCst));
        assert_eq!(
            tokio::time::Instant::now(),
            reported_at,
            "delivered on the report, not at the deadline"
        );
    }

    /// A delta sync that never reports holds the nudge only until the
    /// deadline; the nudge still goes.
    #[tokio::test(start_paused = true)]
    async fn a_delta_sync_that_never_reports_releases_the_nudge_at_the_deadline() {
        let (_tx, rx) = tokio::sync::oneshot::channel::<DeltaSyncOutcome>();
        let (delivered, deliver) = delivery_flag();
        let started = tokio::time::Instant::now();
        run_after_delta_sync("t-2".to_string(), Some(rx), NUDGE_SYNC_WAIT, deliver).await;
        assert!(delivered.load(Ordering::SeqCst));
        assert!(started.elapsed() >= NUDGE_SYNC_WAIT);
        assert!(started.elapsed() < NUDGE_SYNC_WAIT + Duration::from_secs(1));
    }

    /// W3 — the delta sync starts as late as `DELTA_SYNC_EXIT_WAIT` (the
    /// writer proven gone on its very last look) and then needs time to copy.
    /// A sync that reports just AFTER `DELTA_SYNC_EXIT_WAIT` still holds the
    /// nudge back: the nudge's own wait carries `DELTA_SYNC_REPORT_MARGIN` on
    /// top. Driven end to end — the real writer-exit wait and the real nudge
    /// wait on one paused clock.
    #[tokio::test(start_paused = true)]
    async fn a_sync_finishing_just_after_the_exit_wait_still_gates_the_nudge() {
        use crate::terminal::session_carry::{run_delta_sync_after_exit, WriterProbe};
        let poll = crate::terminal::graceful_exit::POLL_INTERVAL;
        let started = tokio::time::Instant::now();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sync = tokio::spawn(async move {
            let outcome = run_delta_sync_after_exit(
                // Alive until the deadline; gone on the looks that land on it.
                move || {
                    std::future::ready(if started.elapsed() + poll >= DELTA_SYNC_EXIT_WAIT {
                        WriterProbe::Gone
                    } else {
                        WriterProbe::Alive
                    })
                },
                DELTA_SYNC_EXIT_WAIT,
                poll,
                || async {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    Ok(DeltaSync::default())
                },
            )
            .await;
            let _ = tx.send(outcome);
        });
        let (delivered, deliver) = delivery_flag();
        let delivered_at = Arc::new(std::sync::Mutex::new(None));
        let at = delivered_at.clone();
        run_after_delta_sync("t-4".to_string(), Some(rx), NUDGE_SYNC_WAIT, move |gate| {
            *at.lock().unwrap() = Some(tokio::time::Instant::now());
            deliver(gate)
        })
        .await;
        sync.await.unwrap();
        assert!(delivered.load(Ordering::SeqCst));
        let elapsed = delivered_at.lock().unwrap().unwrap() - started;
        assert!(
            elapsed > DELTA_SYNC_EXIT_WAIT,
            "the sync finished after the exit wait, and the nudge waited for it: {elapsed:?}"
        );
        assert!(
            elapsed < NUDGE_SYNC_WAIT,
            "delivered on the sync's report, not at the nudge's deadline: {elapsed:?}"
        );
    }

    /// No sync started (no writer identity), or a sync task that died without
    /// reporting: nothing to wait for.
    #[tokio::test(start_paused = true)]
    async fn with_no_delta_sync_to_wait_for_the_nudge_goes_at_once() {
        let started = tokio::time::Instant::now();
        let (delivered, deliver) = delivery_flag();
        run_after_delta_sync("t-3".to_string(), None, NUDGE_SYNC_WAIT, deliver).await;
        assert!(delivered.load(Ordering::SeqCst));
        let (tx, rx) = tokio::sync::oneshot::channel::<DeltaSyncOutcome>();
        drop(tx);
        assert_eq!(
            await_delta_sync(Some(rx), NUDGE_SYNC_WAIT).await,
            SyncGate::Dropped
        );
        // The nudge itself, behind a sync that died without reporting.
        let (tx, rx) = tokio::sync::oneshot::channel::<DeltaSyncOutcome>();
        drop(tx);
        let (delivered, deliver) = delivery_flag();
        run_after_delta_sync("t-3b".to_string(), Some(rx), NUDGE_SYNC_WAIT, deliver).await;
        assert!(delivered.load(Ordering::SeqCst));
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    // ---- the nudge names the subagents as they are after the sync (S4) -------

    /// The nudge text from a carry-time list and what the recompute returned.
    /// The follow-up builds it only after its delta-sync gate
    /// (`followup::run`), so the recompute sees what the sync copied.
    async fn nudge_text(
        carry_time: Vec<CarriedSubagent>,
        recomputed: Result<Vec<CarriedSubagent>, String>,
    ) -> String {
        nudge_text_after_sync("t-6", carry_time, move || std::future::ready(recomputed)).await
    }

    /// The carry-time list named `a1` and missed `n9` (written by the old pane
    /// after the carry, first copied by the delta sync); the recompute after
    /// the sync names `n9` and not `a1` (no longer resumable at the
    /// destination). A failed recompute falls back to the carry-time list.
    #[tokio::test]
    async fn the_nudge_names_the_subagents_recomputed_after_the_sync() {
        let text = nudge_text(vec![agent("a1", None)], Ok(vec![agent("n9", None)])).await;
        assert!(
            text.ends_with("resumable with SendMessage to their agent id: n9."),
            "{text}"
        );
        assert!(!text.contains("a1"), "{text}");

        let text = nudge_text(vec![agent("a1", None)], Err("unreadable".to_string())).await;
        assert!(
            text.ends_with("resumable with SendMessage to their agent id: a1."),
            "{text}"
        );

        let text = nudge_text(vec![agent("a1", None)], Ok(Vec::new())).await;
        assert_eq!(text, CONTINUE_NUDGE, "nothing resumable now: nothing named");
    }

    /// Shell 5 → `node` 50 (an npm-installed `claude`, `node … cli.js`).
    fn npm_pane_table() -> crate::process_capture::process_tree::ProcessSnapshot {
        let mut snap = crate::process_capture::process_tree::ProcessSnapshot {
            stale: false,
            ..Default::default()
        };
        snap.parent_map.insert(1, vec![5]);
        snap.parent_map.insert(5, vec![50]);
        for (pid, name, started) in [(5, "bash", 1_000), (50, "node", 1_050)] {
            snap.names.insert(pid, name.to_string());
            snap.creation_times.insert(pid, started);
        }
        snap
    }

    fn npm_look(
        witness: crate::terminal::graceful_exit::RegistryWitness,
    ) -> crate::terminal::graceful_exit::PaneLook {
        crate::terminal::graceful_exit::PaneLook::over_whole_table(npm_pane_table(), witness)
    }

    /// The migration anchor (the old writer the post-exit top-up waits on):
    /// an npm `claude` the registry names is the writer. Partner: drop the
    /// witness and there is no writer. Unsettled, the anchor is unresolved:
    /// no writer, so the top-up migrates nothing from it.
    #[test]
    fn an_npm_claude_is_the_old_writer_and_an_unsettled_one_is_none() {
        use crate::terminal::graceful_exit::RegistryWitness;
        assert_eq!(
            pane_claude_anchor(&npm_look(RegistryWitness::naming(&[50])), 5),
            Some(ProcIdentity {
                pid: 50,
                started_at: 1_050
            })
        );
        assert_eq!(
            pane_claude_anchor(&npm_look(RegistryWitness::naming(&[])), 5),
            None
        );
        assert_eq!(
            pane_claude_anchor(&npm_look(RegistryWitness::unreadable("test")), 5),
            None
        );
    }

    /// The old writer of a pane holding a suspended Codex and a newer `claude`
    /// is the `claude`: only it writes the transcript the sync waits on.
    #[test]
    fn an_older_codex_in_the_pane_is_not_the_old_writer() {
        use crate::terminal::graceful_exit::{PaneLook, RegistryWitness};
        let mut snap = npm_pane_table();
        snap.names.insert(50, "codex".to_string());
        snap.parent_map.insert(5, vec![50, 60]);
        snap.names.insert(60, "claude".to_string());
        snap.creation_times.insert(60, 1_100);
        let look = PaneLook::over_whole_table(snap, RegistryWitness::naming(&[]));
        assert_eq!(
            pane_claude_anchor(&look, 5),
            Some(ProcIdentity {
                pid: 60,
                started_at: 1_100
            })
        );
    }

    /// The follow-up reads the transcript tail only when the delta sync's
    /// report proves the old writer gone. Mutation check: widening
    /// `writer_proven_gone` to `WriterNotGone` (or to any gate) fails here.
    #[test]
    fn only_a_sync_that_ran_proves_the_old_writer_gone() {
        assert!(
            SyncGate::Reported(DeltaSyncOutcome::Synced(DeltaSync::default())).writer_proven_gone()
        );
        assert!(
            SyncGate::Reported(DeltaSyncOutcome::Failed("io".to_string())).writer_proven_gone()
        );
        for gate in [
            SyncGate::Reported(DeltaSyncOutcome::WriterNotGone),
            SyncGate::NoSync,
            SyncGate::Dropped,
            SyncGate::TimedOut,
        ] {
            assert!(!gate.writer_proven_gone(), "{gate:?} proved nothing");
        }
    }

    /// The gate hands its verdict to the follow-up, so the tail decision is
    /// made on what the sync actually reported.
    #[tokio::test(start_paused = true)]
    async fn the_follow_up_receives_the_sync_report() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(DeltaSyncOutcome::WriterNotGone).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(None));
        let sink = seen.clone();
        run_after_delta_sync("t-5".to_string(), Some(rx), NUDGE_SYNC_WAIT, move |gate| {
            *sink.lock().unwrap() = Some(gate);
            std::future::ready(())
        })
        .await;
        assert_eq!(
            seen.lock().unwrap().take(),
            Some(SyncGate::Reported(DeltaSyncOutcome::WriterNotGone))
        );
    }

    // ---- Phase 2b: the watcher's busy policy -------------------------------

    fn busy_screen() -> crate::terminal::graceful_exit::ScreenText {
        let rule = "─".repeat(75);
        v2_screen(
            &["✻ Compiling… (esc to interrupt)", &rule, "❯\u{a0}", &rule],
            2,
            2,
        )
    }

    /// Mutation check: dropping the `stand_down_on_busy` guard makes the
    /// catch-up stand down on a busy pane (the second assert fails).
    #[test]
    fn the_nudge_stands_down_on_a_busy_pane_but_the_catch_up_waits_through_it() {
        let mut debounce = ReadyDebounce::default();
        assert_eq!(
            idle_step(busy_screen(), &mut debounce, IdleWait::NUDGE),
            IdleStep::StandDown
        );
        let through = IdleWait {
            stand_down_on_busy: false,
            ..IdleWait::NUDGE
        };
        assert_eq!(
            idle_step(busy_screen(), &mut debounce, through),
            IdleStep::Wait("the session is mid-turn".to_string())
        );
    }

    /// The debounce still governs submission: a busy read between two ready
    /// reads restarts it.
    #[test]
    fn a_busy_read_restarts_the_ready_debounce() {
        let rule = "─".repeat(75);
        let ready = v2_screen(
            &[
                "● Done.",
                &rule,
                "❯\u{a0}",
                &rule,
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
            ],
            2,
            2,
        );
        let wait = IdleWait {
            stand_down_on_busy: false,
            ..IdleWait::NUDGE
        };
        let mut debounce = ReadyDebounce::default();
        assert!(matches!(
            idle_step(ready.clone(), &mut debounce, wait),
            IdleStep::Wait(_)
        ));
        assert!(matches!(
            idle_step(busy_screen(), &mut debounce, wait),
            IdleStep::Wait(_)
        ));
        assert!(
            matches!(
                idle_step(ready.clone(), &mut debounce, wait),
                IdleStep::Wait(_)
            ),
            "the busy read reset the debounce"
        );
        assert_eq!(idle_step(ready, &mut debounce, wait), IdleStep::Submit);
    }
}
