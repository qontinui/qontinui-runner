//! "Is the resumed CLI alive?" — the proof a `--resume` respawn must pass
//! before anything treats it as done, and the retry-then-rollback that runs
//! when it does not.
//!
//! Plan `2026-10-20-account-migration-respawn-dies-during-cli-reinstall-churn`
//! D2 / Phase 4. A successful PTY spawn is NOT a successful respawn: on
//! merytshost (measured in that plan's Phase 1) five of sixty account migrations spawned, closed the old pane,
//! logged `session migrated`, and then watched the new child exit 127 fourteen
//! seconds later — and `poll-dead` closed the row that had been re-keyed onto
//! it. Every one of those sessions was lost.
//!
//! ## The proof ([`judge`])
//!
//! The child is still running AND the screen reads Busy (`esc to interrupt`)
//! or Ready (the idle input prompt, debounced over two identical reads) — the
//! existing [`super::account_migration::probe_idle_prompt`] /
//! [`super::account_migration::ReadyDebounce`]. Only a CLI that is painting can
//! satisfy it. A child exit is [`LivenessVerdict::Died`] at once, never after
//! the deadline; a live child that has painted nothing by the deadline is
//! [`LivenessVerdict::Unconfirmed`] — UNKNOWN, which no caller resolves to the
//! destructive arm.
//!
//! ## The retry ([`confirm_respawn`])
//!
//! The session's closes are HELD for the whole respawn ([`SessionCloseHold`]
//! over `SessionLifecycleStore::hold_session_closes`), from BEFORE the first
//! spawn — the spawn re-keys the row onto a terminal id nobody knows until it
//! returns. A child that exits 127 makes the frontend send its `pty-exit` close
//! at once, while the row is still bound to that pane, and applying it would
//! enqueue a coord `Closed` and revoke the workdir nonce the still-running OLD
//! pane uses. The old pane's closes are held too, so a user's close of it is
//! seen (`OldPane::ClosedByUser`) rather than applied mid-respawn. A held
//! close is answered `HeldInFlight` and remembered per terminal.
//!
//! A USER close (`explicit`) of the pane under proof ends the respawn: nothing
//! is retried behind it. With an old pane still running the session goes back
//! onto it; with none, or one that is gone, the user's close is applied
//! ([`RespawnOutcome::ClosedByUser`]). A USER close of a migration's OLD pane
//! abandons the migration: the pane under proof is closed and the session
//! closed as the user asked ([`RespawnOutcome::OldPaneClosed`]).
//!
//! On a death the next pane is spawned FIRST (each retry consuming an attempt
//! whether or not its spawn succeeds), then the dead pane is marked superseded
//! by it and closed — so a late exit-close is answered `TerminalSuperseded`
//! and never closes the row the live pane now owns. When the budget is spent
//! and the caller had an OLD pane (an account migration), the pre-migration
//! record is restored EXACTLY with `restore_record_exact(old.clone())` and the
//! last dead pane is marked superseded by the OLD terminal before it closes —
//! while the old pane still runs. With no old pane, or one that went away
//! mid-proof, the session ended on the last dead pane, and its row is closed
//! for real — the held close is applied, or one is made on its behalf.
//! A CANCELLED respawn (task abort, shutdown) restores the old record exactly
//! when there is one and it still runs; with the old pane closed by the user it
//! closes the session, and with none (or one gone) it applies the current
//! pane's held close.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use tracing::{info, warn};

use super::account_migration::{probe_idle_prompt, IdlePromptProbe, ReadyDebounce};
use super::respawn_launch::{
    death_was_launch_failure, FirstSpawnError, SpawnNextError, SpawnedPane,
};
use crate::session::session_lifecycle_store::{
    HeldClose, SessionLifecycleStore, TerminalSessionRecord, USER_CLOSE_REASON,
};

/// How long a resumed CLI gets to paint — the existing idle watcher's bound.
pub(crate) const RESUME_LIVENESS_DEADLINE: Duration = Duration::from_secs(180);
/// Grid/child poll cadence.
pub(crate) const RESUME_LIVENESS_POLL: Duration = Duration::from_millis(500);
/// Respawn attempts in all (the first spawn included) before giving up.
pub(crate) const MAX_RESPAWN_ATTEMPTS: usize = 3;
/// How long a dead pane's SessionStart stamp may lag its death before the
/// death counts as a launch failure (plan
/// `2026-11-10-migration-holds-for-missing-claude-cli` D4): the stamp is
/// re-read once after this, so a CLI that started and died before its hook's
/// POST landed is not mistaken for one that never launched. Paid only by a
/// death the first read already classes as a launch failure.
pub(crate) const LAUNCH_STAMP_GRACE: Duration = Duration::from_secs(3);

/// The pause before retry number `retry` (1-based), on the headless spawn
/// helper's own budget ([`crate::claude_cli_spawn::RETRY_DELAYS`]); past its
/// end the last delay repeats.
pub(crate) fn retry_delay(retry: usize) -> Duration {
    let d = &crate::claude_cli_spawn::RETRY_DELAYS;
    d[retry.saturating_sub(1).min(d.len() - 1)]
}

/// A value that MUST be settled exactly once — the account migration's lifted
/// continuation registration and its anchor permit, carried across the
/// respawn's `await`. [`Self::settle`] consumes it, so it cannot settle twice.
///
/// Dropping it unsettled — the migration future cancelled mid-respawn (task
/// abort, shutdown), or an early exit added inside the window — runs the
/// `on_drop` fallback with a `warn!` instead of silently releasing the anchor.
/// It never panics: a cancelled future is an ordinary event, and a panic in a
/// drop during an unwind or a task abort would abort the process.
#[must_use = "an owed settle must be settled, or its drop fallback runs"]
pub(crate) struct OwedSettle<T> {
    inner: Option<T>,
    on_drop: Option<Box<dyn FnOnce(T) + Send>>,
}

impl<T> OwedSettle<T> {
    /// `on_drop` settles the value safely when it is dropped unsettled (for the
    /// migration: re-pin onto the OLD terminal, so the anchor is kept).
    pub(crate) fn new(inner: Option<T>, on_drop: impl FnOnce(T) + Send + 'static) -> Self {
        Self {
            inner,
            on_drop: Some(Box::new(on_drop)),
        }
    }

    /// The carried value, for reads before the settle.
    pub(crate) fn get(&self) -> Option<&T> {
        self.inner.as_ref()
    }

    /// Hand the value (when there is one) to `f`, exactly once.
    pub(crate) fn settle(mut self, f: impl FnOnce(T)) {
        if let Some(v) = self.inner.take() {
            f(v);
        }
    }
}

impl<T> Drop for OwedSettle<T> {
    fn drop(&mut self) {
        if let (Some(v), Some(fallback)) = (self.inner.take(), self.on_drop.take()) {
            warn!("respawn-liveness: an owed settle was dropped unsettled (cancelled respawn?) — settling it through its fallback");
            fallback(v);
        }
    }
}

/// What one look at a resumed pane concludes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LivenessVerdict {
    /// The child runs and the CLI is painting (busy, or idle at its prompt).
    Alive,
    /// The child exited (`Some(code)` when the waiter recorded one), or the
    /// pane itself is gone.
    Died(Option<i32>),
    /// Not decided yet — read again.
    Pending,
    /// The child still runs but painted nothing by the deadline. UNKNOWN.
    Unconfirmed,
}

/// Pure classifier. `child_exited`: `None` while the child runs, `Some(code)`
/// once it exited. `debounce_settled` is meaningful only for a `Ready` probe.
pub(crate) fn judge(
    child_exited: Option<Option<i32>>,
    probe: &IdlePromptProbe,
    debounce_settled: bool,
    past_deadline: bool,
) -> LivenessVerdict {
    if let Some(code) = child_exited {
        return LivenessVerdict::Died(code);
    }
    match probe {
        IdlePromptProbe::Busy => LivenessVerdict::Alive,
        IdlePromptProbe::Ready if debounce_settled => LivenessVerdict::Alive,
        _ if past_deadline => LivenessVerdict::Unconfirmed,
        _ => LivenessVerdict::Pending,
    }
}

/// One read of a pane: whether its child exited, and what its grid shows.
pub(crate) struct PaneReading {
    pub exited: Option<Option<i32>>,
    pub screen: crate::terminal::graceful_exit::ScreenText,
}

/// The poll loop over an injected reader (`None` = the pane is gone), so the
/// arms are testable without a PTY. Returns only a terminal verdict.
pub(crate) async fn await_liveness_with<R>(
    mut read: R,
    poll: Duration,
    deadline: Duration,
) -> LivenessVerdict
where
    R: FnMut() -> Option<PaneReading>,
{
    let until = tokio::time::Instant::now() + deadline;
    let mut debounce = ReadyDebounce::default();
    loop {
        let Some(reading) = read() else {
            return LivenessVerdict::Died(None);
        };
        let probe = probe_idle_prompt(&reading.screen);
        let settled = if probe == IdlePromptProbe::Ready {
            debounce.settled(reading.screen)
        } else {
            debounce.reset();
            false
        };
        let verdict = judge(
            reading.exited,
            &probe,
            settled,
            tokio::time::Instant::now() >= until,
        );
        if verdict != LivenessVerdict::Pending {
            return verdict;
        }
        tokio::time::sleep(poll).await;
    }
}

/// Watch `terminal_id` until its resumed CLI is proven alive, dies, or the
/// deadline passes. Child state first (`is_alive` / `exit_code`), then the grid.
pub(crate) async fn await_resumed_cli(
    tm: &Arc<crate::terminal::TerminalManager>,
    terminal_id: &str,
    deadline: Duration,
) -> LivenessVerdict {
    let verdict = await_liveness_with(
        || {
            let session = tm.get(terminal_id)?;
            let exited = (!session.is_alive()).then(|| session.exit_code());
            Some(PaneReading {
                exited,
                screen: session.grid_screen(),
            })
        },
        RESUME_LIVENESS_POLL,
        deadline,
    )
    .await;
    info!(terminal_id, verdict = ?verdict, "respawn-liveness: resumed CLI judged");
    verdict
}

/// The effects [`confirm_respawn`] drives. Each caller of the resume seam
/// implements it over its own spawn spec; the tests implement it over a fake.
pub(crate) trait RespawnEffects {
    /// The Claude session being respawned. Its closes are held for the whole
    /// respawn, from BEFORE the first spawn re-keys its row.
    fn claude_session_id(&self) -> &str;
    /// Spawn the next resumed pane (async binary pre-step, then the seam).
    /// `Ok(pane)`; the spawn re-keys the session's row onto `pane.terminal_id`.
    /// [`SpawnNextError::HoldAborted`] (a migration's CLI hold saw a user
    /// close of the old pane or of a pane this respawn spawned, or, on the
    /// first spawn, the old pane exit on its own) spawned nothing.
    ///
    /// `spawned` is every pane this respawn has spawned so far (empty on the
    /// first spawn) — the close hold's own list, so a caller that watches
    /// those panes reads the one copy rather than keeping a second.
    fn spawn_next(
        &mut self,
        spawned: &[String],
    ) -> impl Future<Output = Result<SpawnedPane, SpawnNextError>> + Send;
    /// Judge one pane ([`await_resumed_cli`] in production).
    fn await_liveness(&mut self, terminal_id: &str)
        -> impl Future<Output = LivenessVerdict> + Send;
    /// The pause before retry number `retry` (1-based).
    fn pause_before_retry(&mut self, retry: usize) -> impl Future<Output = ()> + Send;
    /// The grace a dead pane's SessionStart stamp gets before its death is
    /// read as a launch failure ([`LAUNCH_STAMP_GRACE`]): a CLI that started
    /// and died at once can have its hook's POST still in flight.
    fn await_launch_stamp_grace(&mut self) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(LAUNCH_STAMP_GRACE)
    }
    /// Close / probe panes. An owned handle, so a CANCELLED respawn (whose
    /// `&mut self` is gone with its future) can still close its pane.
    fn panes(&self) -> Arc<dyn PaneOps>;
}

/// The pane operations a respawn needs beyond spawning.
pub(crate) trait PaneOps: Send + Sync {
    /// Close a pane. `Err` when it was already gone.
    fn close(&self, terminal_id: &str) -> Result<(), String>;
    /// [`crate::terminal::TerminalManager::move_isolated_edit_ctx`].
    fn move_isolated_edit_ctx(&self, from: &str, to: &str);
    /// Is the pane still there with its child running?
    fn alive(&self, terminal_id: &str) -> bool;
    /// Does the pane still HOST a CLI — a live `claude` process in its
    /// inclusive subtree? `alive` only says the PTY child runs: a restored pane
    /// is a shell that `claude --resume` was typed into, so its CLI can have
    /// exited while the shell lives on. [`CliPresence::Unknown`] when the
    /// subtree could not be observed — never folded into `NoCli`.
    fn hosts_claude<'a>(&'a self, terminal_id: &'a str) -> BoxFuture<'a, CliPresence>;
}

/// What a look at a pane's process subtree found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliPresence {
    /// A live `claude` is in the pane's subtree.
    Hosts,
    /// The subtree was read and holds no `claude` (or the pane is gone).
    NoCli,
    /// The subtree could not be read: the process snapshot failed (empty, as
    /// the lifecycle poll's `tick_snapshot_ok` guard treats it), or the pane
    /// has no local process id. UNKNOWN — not evidence of absence.
    Unknown,
}

/// [`PaneOps`] over the real [`crate::terminal::TerminalManager`].
pub(crate) struct ManagerPanes(pub(crate) Arc<crate::terminal::TerminalManager>);

impl PaneOps for ManagerPanes {
    fn close(&self, terminal_id: &str) -> Result<(), String> {
        // Bound to a manager-shaped name so `runner_close_sites`' scan sees
        // this `TerminalManager::close`: `self.0.close(..)` is invisible to
        // it, which would hide every respawn close behind the trait.
        let manager = &self.0;
        manager.close(terminal_id)
    }
    fn move_isolated_edit_ctx(&self, from: &str, to: &str) {
        self.0.move_isolated_edit_ctx(from, to);
    }
    fn alive(&self, terminal_id: &str) -> bool {
        self.0.get(terminal_id).is_some_and(|s| s.is_alive())
    }
    fn hosts_claude<'a>(&'a self, terminal_id: &'a str) -> BoxFuture<'a, CliPresence> {
        Box::pin(async move {
            let Some(session) = self.0.get(terminal_id).filter(|s| s.is_alive()) else {
                return CliPresence::NoCli;
            };
            let Some(pid) = session.child_pid() else {
                info!(
                    terminal_id,
                    "respawn-liveness: the pane has no local process id (a remote pane) — whether it hosts a CLI is UNKNOWN"
                );
                return CliPresence::Unknown;
            };
            // A FRESH look, never the memo: a `NoCli` here lets the respawn
            // treat a pane as gone, so it must be a table read after this call.
            let look = crate::terminal::graceful_exit::PaneLook::take_fresh(&[pid]).await;
            // The steward's own "does a claude live in this pane" read: an
            // image named `claude` or a pid Claude Code's registry names (an
            // npm-installed CLI runs as `node`), `None` for an unreadable table
            // — the lifecycle poll's `tick_snapshot_ok` guard.
            match crate::mcp::steward::pane_hosts_claude(&look, Some(pid)) {
                Some(true) => CliPresence::Hosts,
                Some(false) => CliPresence::NoCli,
                None => {
                    info!(
                        terminal_id,
                        pid,
                        "respawn-liveness: the process snapshot is unavailable — whether the pane hosts a CLI is UNKNOWN"
                    );
                    CliPresence::Unknown
                }
            }
        })
    }
}

/// How a respawn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RespawnOutcome {
    /// The FIRST spawn failed: nothing moved, no pane was created.
    NotSpawned(FirstSpawnError),
    /// The resumed CLI is painting on `terminal_id`. With an old pane, it has
    /// been marked superseded and closed.
    Alive {
        terminal_id: String,
        attempts: usize,
    },
    /// `terminal_id` runs but never painted, and there was no old pane to fall
    /// back on — none, gone, or one READ to host no CLI: it keeps the row. An
    /// old pane alive without a CLI (a bare shell) is left open, marked
    /// superseded by `terminal_id`. UNKNOWN, never resolved to the destructive
    /// arm.
    Unconfirmed { terminal_id: String },
    /// A migration's new CLI on `terminal_id` never painted while the OLD pane
    /// still ran and was not read to have lost its CLI (it hosts one, or its
    /// subtree could not be read): the session was kept on the old pane
    /// (restored exactly) and the unproven pane superseded and closed.
    UnconfirmedRolledBack { terminal_id: String },
    /// The USER closed the pane being proven (an `explicit` close): nothing is
    /// retried; with an old pane still running the pre-respawn record is
    /// restored onto it, otherwise the user's close is applied.
    ClosedByUser { attempts: usize },
    /// A migration's OLD pane is closed or gone: before the first spawn
    /// (`attempts: 0` — nothing moved, nothing spawned), or closed by the user
    /// mid-proof (the migration is abandoned, the pane under proof closed, and
    /// the session closed as the user asked). Never produced without an old
    /// pane. Typed apart from [`Self::ClosedByUser`] because it is the same
    /// fact as the migration's own up-front refusal of a closed session — no
    /// failure to report.
    OldPaneClosed { attempts: usize },
    /// Every attempt died (or a retry could not spawn). The last dead pane is
    /// closed; with an old pane the pre-respawn record is restored onto it.
    Died {
        exit_code: Option<i32>,
        attempts: usize,
        retry_spawn_error: Option<String>,
        /// Every attempt was a LAUNCH failure — a spawn error, or a pane that
        /// died with no CLI start after it was created
        /// ([`super::respawn_launch`], plan
        /// `2026-11-10-migration-holds-for-missing-claude-cli` D4). Such a
        /// respawn was never a hop, so its caller gives its cap slot back.
        all_launch_failures: bool,
    },
}

impl RespawnOutcome {
    /// The `respawn-died: exit <code> after <n> attempts` reason.
    pub(crate) fn died_reason(exit_code: Option<i32>, attempts: usize) -> String {
        let code = exit_code.map_or_else(|| "unknown".to_string(), |c| c.to_string());
        format!("respawn-died: exit {code} after {attempts} attempts")
    }

    /// [`Self::died_reason`], plus the last retry's spawn error when a retry
    /// could not even spawn — so a report of the death says the final attempts
    /// never launched, rather than reading as one more pane that exited.
    pub(crate) fn died_detail(
        exit_code: Option<i32>,
        attempts: usize,
        retry_spawn_error: Option<&str>,
    ) -> String {
        let base = Self::died_reason(exit_code, attempts);
        match retry_spawn_error {
            Some(e) => format!("{base}; last retry could not spawn: {e}"),
            None => base,
        }
    }
}

/// What became of the OLD pane (an account migration's) while the respawn ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OldPane {
    /// Still there, its child running, nobody closed it.
    Running,
    /// The USER closed it: the session is to end, not to move.
    ClosedByUser,
    /// Gone some other way (its CLI exited, or the pane vanished). Nothing to
    /// roll back onto.
    Gone,
}

/// The close hold on the session for the length of one respawn
/// ([`SessionLifecycleStore::hold_session_closes`]), installed BEFORE the first
/// spawn — the spawn re-keys the row onto a terminal id nobody knows until it
/// returns, and a child that exits in that gap must not close it. The OLD pane
/// (an account migration's) is held too, so a close of it is SEEN — the user
/// closing it ends the migration ([`OldPane::ClosedByUser`]) — rather than
/// applied behind the respawn's back and then undone by the next re-key.
///
/// Every way out settles it: [`Self::finish_replaying`] (the current pane's
/// fate is its own — its held close is applied), [`Self::finish_dropping`] (a
/// rollback or an abort owns the row — held closes concern panes that are
/// gone), and `Drop` — a CANCELLED respawn — which, with an old pane still
/// running, restores it exactly and closes the pane under proof, and otherwise
/// applies what the user or the exit asked for. A hold never outlives the
/// respawn.
struct SessionCloseHold<'s> {
    store: &'s SessionLifecycleStore,
    panes: Arc<dyn PaneOps>,
    session: String,
    old: Option<TerminalSessionRecord>,
    current: Option<String>,
    /// Every pane this respawn spawned — the current one and each it retired.
    /// Only a user close naming one of THESE is the user's answer to the
    /// respawn; the old pane has its own check ([`Self::old_pane`]).
    spawned: Vec<String>,
    settled: bool,
}

impl<'s> SessionCloseHold<'s> {
    fn new(
        store: &'s SessionLifecycleStore,
        panes: Arc<dyn PaneOps>,
        session: &str,
        old: Option<&TerminalSessionRecord>,
    ) -> Self {
        store.hold_session_closes(session);
        Self {
            store,
            panes,
            session: session.to_string(),
            old: old.cloned(),
            current: None,
            spawned: Vec::new(),
            settled: false,
        }
    }

    fn set_current(&mut self, terminal_id: &str) {
        self.current = Some(terminal_id.to_string());
        if !self.spawned.iter().any(|t| t == terminal_id) {
            self.spawned.push(terminal_id.to_string());
        }
    }

    /// Did the USER close a pane this respawn SPAWNED — the one under proof or
    /// one it already retired? (The old pane is [`Self::old_pane`]'s.) Every
    /// spawned pane is read, so a user close landing on a pane after it was
    /// retired is not lost while a retry runs. A close naming a terminal the
    /// respawn never spawned — a stale tab still carrying the session id, which
    /// the hold files under the session because no open row owns it — is NOT
    /// the user's answer: it stays held and is dropped with the hold, as
    /// applying it would have closed nothing.
    fn user_closed(&self) -> bool {
        self.store
            .peek_held_user_close(&self.session, &self.spawned)
            .is_some()
    }

    /// Take the user close [`Self::user_closed`] sees.
    fn take_user_close(&self) -> Option<HeldClose> {
        let c = self
            .store
            .peek_held_user_close(&self.session, &self.spawned)?;
        self.take(&c.terminal_id)
    }

    /// Is any close held for `terminal_id`? A pane with one has exited (or
    /// been closed), whatever its last screen read said.
    fn has_held(&self, terminal_id: &str) -> bool {
        self.store
            .peek_held_close(&self.session, terminal_id)
            .is_some()
    }

    fn take(&self, terminal_id: &str) -> Option<HeldClose> {
        self.store.take_held_close(&self.session, terminal_id)
    }

    /// A pane whose exit-close is already held has EXITED, whatever its last
    /// screen read said: any verdict but `Died` becomes `Died(None)`, so it is
    /// never handed (or left) the session. Re-run after every await that
    /// follows the screen read — a close can be held during any of them.
    fn judged(&self, terminal_id: &str, verdict: LivenessVerdict) -> LivenessVerdict {
        match verdict {
            LivenessVerdict::Died(code) => LivenessVerdict::Died(code),
            other if self.has_held(terminal_id) => {
                warn!(
                    terminal_id,
                    verdict = ?other,
                    "respawn-liveness: the pane's exit-close is already held — judged Died"
                );
                LivenessVerdict::Died(None)
            }
            other => other,
        }
    }

    /// `None` without an old pane.
    fn old_pane(&self) -> Option<OldPane> {
        let t = self.old.as_ref()?.terminal_id.as_str();
        Some(match self.store.peek_held_close(&self.session, t) {
            Some(c) if c.is_user_close() => OldPane::ClosedByUser,
            Some(_) => OldPane::Gone,
            None if !self.panes.alive(t) => OldPane::Gone,
            None => OldPane::Running,
        })
    }

    /// `to` owns the row now: mark `from` superseded by it and close `from`. A
    /// close of `from` that already arrived means the mark will never be
    /// consumed, so it is withdrawn; that close is returned, so a USER close
    /// of the pane being retired can end the respawn instead of being dropped.
    fn retire(&self, from: &str, to: &str) -> Option<HeldClose> {
        self.store.mark_terminal_superseded(from, to);
        let taken = self.take(from);
        if taken.is_some() {
            self.store.unmark_terminal_superseded(from);
        }
        if let Err(e) = self.panes.close(from) {
            self.store.unmark_terminal_superseded(from);
            info!(from, to, error = %e, "respawn-liveness: superseded pane was already gone");
        }
        taken
    }

    /// End the hold and apply `terminal_id`'s held close, if any; every other
    /// held close concerns a pane that is gone and is dropped. `Some` when a
    /// close was applied.
    fn finish_replaying(mut self, terminal_id: Option<&str>) -> Option<HeldClose> {
        self.settled = true;
        finish_replaying(self.store, &self.session, terminal_id)
    }

    /// End the hold and apply EVERY held close — nothing moved (the first
    /// spawn failed), so each one meant what it said.
    fn finish_replaying_all(mut self) {
        self.settled = true;
        for c in self.store.release_session_hold(&self.session) {
            let t = (!c.terminal_id.is_empty()).then_some(c.terminal_id.as_str());
            self.store
                .record_close_checked(&c.claude_session_id, t, &c.reason);
        }
    }

    /// End the hold and drop what it held: a rollback or an abort decided the
    /// row's fate, and every held close was about a pane that is now gone.
    fn finish_dropping(mut self) {
        self.settled = true;
        log_dropped(self.store.release_session_hold(&self.session));
    }

    /// The user closed the OLD pane: the session ENDS. Close the pane under
    /// proof (its exit-close is still held, and dropped), end the hold, then
    /// apply the user's close to the row wherever it now sits.
    fn abort_for_closed_old(self, current: &str) {
        let user = self.old.as_ref().and_then(|o| self.take(&o.terminal_id));
        if let Err(e) = self.panes.close(current) {
            info!(terminal_id = %current, error = %e, "respawn-liveness: pane under proof already gone");
        }
        let (store, session) = (self.store, self.session.clone());
        self.finish_dropping();
        let reason = user.map_or_else(|| USER_CLOSE_REASON.to_string(), |c| c.reason);
        let outcome = store.record_close_checked(&session, None, &reason);
        warn!(
            session = %session,
            outcome = ?outcome,
            "respawn-liveness: the user closed the OLD pane mid-migration — migration abandoned, the session closed as the user asked"
        );
    }
}

fn finish_replaying(
    store: &SessionLifecycleStore,
    session: &str,
    terminal_id: Option<&str>,
) -> Option<HeldClose> {
    // One lock for the take AND the release: a close landing between two
    // separate calls would be neither taken nor held, and lost.
    let (mine, rest) = store.release_session_hold_taking(session, terminal_id);
    log_dropped(rest);
    let held = mine?;
    let outcome = store.record_close_checked(
        &held.claude_session_id,
        Some(&held.terminal_id),
        &held.reason,
    );
    info!(
        terminal_id = %held.terminal_id,
        reason = %held.reason,
        outcome = ?outcome,
        "respawn-liveness: applied the close held while the pane was being proven"
    );
    Some(held)
}

fn log_dropped(dropped: Vec<HeldClose>) {
    for c in dropped {
        info!(
            terminal_id = %c.terminal_id,
            reason = %c.reason,
            "respawn-liveness: dropped a held close of a pane the respawn retired"
        );
    }
}

impl Drop for SessionCloseHold<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        warn!(
            session = %self.session,
            current = ?self.current,
            "respawn-liveness: respawn ended without settling its close hold (cancelled?)"
        );
        match (self.old.clone(), self.old_pane()) {
            // A migration cancelled mid-proof with the old pane still running:
            // the session goes back onto it EXACTLY, and the pane under proof
            // is superseded and CLOSED — otherwise its `claude --resume` would
            // run on untracked, a second CLI on one session id.
            (Some(old), Some(OldPane::Running)) => {
                self.store.restore_record_exact(old.clone());
                if let Some(cur) = self.current.clone() {
                    self.store.mark_terminal_superseded(&cur, &old.terminal_id);
                    if self.take(&cur).is_some() {
                        self.store.unmark_terminal_superseded(&cur);
                    }
                    if self.panes.close(&cur).is_err() {
                        self.store.unmark_terminal_superseded(&cur);
                    }
                }
                log_dropped(self.store.release_session_hold(&self.session));
            }
            // The user closed the old pane: the session ends, as they asked.
            (Some(old), Some(OldPane::ClosedByUser)) => {
                let user = self.take(&old.terminal_id);
                if let Some(cur) = self.current.clone() {
                    let _ = self.panes.close(&cur);
                }
                log_dropped(self.store.release_session_hold(&self.session));
                let reason = user.map_or_else(|| USER_CLOSE_REASON.to_string(), |c| c.reason);
                self.store
                    .record_close_checked(&self.session, None, &reason);
            }
            // Nothing to roll back onto: the current pane's held close (if
            // any) is that session's own end, and is applied.
            _ => {
                finish_replaying(self.store, &self.session, self.current.as_deref());
            }
        }
    }
}

/// How a failed respawn ended, for [`end_failed`].
enum Failure {
    /// Every attempt died (or could not spawn).
    Died {
        exit_code: Option<i32>,
        retry_spawn_error: Option<String>,
        all_launch_failures: bool,
    },
    /// The user closed a pane under proof; this is their close.
    ClosedByUser(HeldClose),
}

/// The end of a respawn that did not prove alive. With the OLD pane still
/// running: roll back onto it EXACTLY and close the pane under proof. With no
/// old pane, or one that is gone: the session ended on `current` — close its
/// row for real (the user's close, the held exit-close, or one on its behalf)
/// and close the pane.
fn end_failed(
    hold: SessionCloseHold<'_>,
    store: &SessionLifecycleStore,
    old: Option<&TerminalSessionRecord>,
    current: &str,
    attempts: usize,
    failure: Failure,
) -> RespawnOutcome {
    // A user close of the OLD pane can land from another thread after the
    // caller's own old-pane check: it wins over the pane under proof's
    // failure, so the session ends as the user asked (`explicit`), never with
    // the dead pane's restorable `pty-exit`. Read ONCE, and that one reading
    // decides both this guard and the arm below, so a close cannot slip in
    // between two reads. (A close landing after this read and before the
    // hold is released is still dropped — the window narrows, it does not
    // close; deciding and releasing under one store lock would close it.)
    let old_state = hold.old_pane();
    if old.is_some() && old_state == Some(OldPane::ClosedByUser) {
        hold.abort_for_closed_old(current);
        return RespawnOutcome::OldPaneClosed { attempts };
    }
    let panes = Arc::clone(&hold.panes);
    match (old, old_state) {
        (Some(old), Some(OldPane::Running)) => {
            // Roll back: the row, its account and every re-keyed field go back
            // onto the old terminal EXACTLY as they were, THEN the pane under
            // proof leaves.
            store.restore_record_exact(old.clone());
            let _ = hold.retire(current, &old.terminal_id);
            hold.finish_dropping();
        }
        _ => {
            let applied = match &failure {
                Failure::ClosedByUser(c) => {
                    hold.finish_dropping();
                    store.record_close_checked(&c.claude_session_id, Some(current), &c.reason);
                    true
                }
                Failure::Died { .. } => hold.finish_replaying(Some(current)).is_some(),
            };
            if !applied {
                if let Some(rec) = store.find_open_by_terminal(current) {
                    store.record_close_checked(
                        &rec.claude_session_id,
                        Some(current),
                        crate::session::session_lifecycle_store::CLOSE_REASON_PTY_EXIT,
                    );
                }
            }
            if let Err(e) = panes.close(current) {
                info!(terminal_id = %current, error = %e, "respawn-liveness: dead pane already gone");
            }
        }
    }
    match failure {
        Failure::ClosedByUser(_) => RespawnOutcome::ClosedByUser { attempts },
        Failure::Died {
            exit_code,
            retry_spawn_error,
            all_launch_failures,
        } => RespawnOutcome::Died {
            exit_code,
            attempts,
            retry_spawn_error,
            all_launch_failures,
        },
    }
}

/// Spawn, prove, retry, and (with an `old` pane) roll back. See the module
/// docs. `old` is the pre-respawn record when a live pane is being replaced
/// (account migration); `None` when nothing is left to keep (the respawn
/// receiver, the resume door).
///
/// The session's closes are HELD for the whole respawn ([`SessionCloseHold`]),
/// from before the first spawn, so a child that dies at once cannot close the
/// row the retry or the rollback is about to rebind. A USER close ends the
/// respawn: of the pane under proof (no retry is spawned behind it), or of the
/// OLD pane (the migration is abandoned and the session closed).
pub(crate) async fn confirm_respawn<E: RespawnEffects>(
    effects: &mut E,
    store: &SessionLifecycleStore,
    old: Option<&TerminalSessionRecord>,
    max_attempts: usize,
) -> RespawnOutcome {
    let session = effects.claude_session_id().to_string();
    let panes = effects.panes();
    let mut hold = SessionCloseHold::new(store, Arc::clone(&panes), &session, old);
    // A migration's `old` record was read before this hold existed (and before
    // the caller's network awaits). A close of the old pane in that window was
    // APPLIED, not held — so re-read: the row must still be open on the old
    // pane, and the pane alive. Otherwise nothing moves: the spawn's re-key
    // would reopen a session the user closed.
    if let Some(old) = old {
        let row_still_there = store
            .get(&session)
            .is_some_and(|r| r.state == "open" && r.terminal_id == old.terminal_id);
        if !row_still_there || !panes.alive(&old.terminal_id) {
            hold.finish_replaying_all();
            return RespawnOutcome::OldPaneClosed { attempts: 0 };
        }
    }
    let mut current_pane = match effects.spawn_next(&[]).await {
        Ok(pane) => pane,
        // A migration's CLI hold saw the old pane close (or go): nothing was
        // spawned, the same fact as the up-front check above.
        Err(SpawnNextError::HoldAborted) => {
            hold.finish_replaying_all();
            return RespawnOutcome::OldPaneClosed { attempts: 0 };
        }
        Err(SpawnNextError::CliUnavailable(c)) => {
            hold.finish_replaying_all();
            return RespawnOutcome::NotSpawned(FirstSpawnError::CliUnavailable(c));
        }
        Err(SpawnNextError::Spawn(e)) => {
            hold.finish_replaying_all();
            return RespawnOutcome::NotSpawned(FirstSpawnError::Spawn(e));
        }
    };
    let mut current = current_pane.terminal_id.clone();
    hold.set_current(&current);
    let mut attempts = 1;
    // One entry per attempt: was it a launch failure (D4)? A spawned pane is
    // judged when it dies; a retry that could not spawn is one at once.
    let mut launch_failures: Vec<bool> = Vec::new();
    'proof: loop {
        // The old pane can be closed by the user at any await (the spawn can
        // wait out a CLI install for minutes): checked before the 3-minute
        // proof is started, and again after it.
        if hold.old_pane() == Some(OldPane::ClosedByUser) {
            hold.abort_for_closed_old(&current);
            return RespawnOutcome::OldPaneClosed { attempts };
        }
        if let Some(c) = hold.take_user_close() {
            return end_failed(
                hold,
                store,
                old,
                &current,
                attempts,
                Failure::ClosedByUser(c),
            );
        }
        // Judged before the probe below (an exited pane needs no probe) and
        // again after it (the pane can exit while the probe awaits).
        let verdict = hold.judged(&current, effects.await_liveness(&current).await);
        // Does the old pane still HOST a CLI? Asked only where the answer is
        // used (an unpainted pane during a migration), and BEFORE the
        // user-close checks below, so a close landing during this await is
        // still seen. `Running` only says the old PTY child lives with no
        // close held: a restored pane is a shell that `claude --resume` was
        // typed into, and its CLI may have exited while the shell lives.
        let old_cli = match (&verdict, old) {
            (LivenessVerdict::Unconfirmed | LivenessVerdict::Pending, Some(o))
                if hold.old_pane() == Some(OldPane::Running) =>
            {
                Some(panes.hosts_claude(&o.terminal_id).await)
            }
            _ => None,
        };
        let verdict = hold.judged(&current, verdict);
        if hold.old_pane() == Some(OldPane::ClosedByUser) {
            hold.abort_for_closed_old(&current);
            return RespawnOutcome::OldPaneClosed { attempts };
        }
        if let Some(c) = hold.take_user_close() {
            return end_failed(
                hold,
                store,
                old,
                &current,
                attempts,
                Failure::ClosedByUser(c),
            );
        }
        match verdict {
            LivenessVerdict::Alive => {
                if let Some(old) = old {
                    if hold.old_pane() == Some(OldPane::Running) {
                        hand_off(store, &*panes, &old.terminal_id, &current);
                    } else {
                        // It exited meanwhile; its tab may still be listed.
                        panes.move_isolated_edit_ctx(&old.terminal_id, &current);
                    }
                }
                hold.finish_replaying(Some(&current));
                return RespawnOutcome::Alive {
                    terminal_id: current,
                    attempts,
                };
            }
            LivenessVerdict::Unconfirmed | LivenessVerdict::Pending => {
                let old_running = match (old, hold.old_pane()) {
                    (Some(old), Some(OldPane::Running)) => Some(old),
                    _ => None,
                };
                // Rolling back onto an old pane whose CLI exited would close
                // the new pane's RUNNING CLI and land the session on a bare
                // shell — so the rollback is skipped only on a READ showing no
                // CLI. A snapshot that could not be taken is UNKNOWN and keeps
                // the rollback: the old pane's child runs (`Running`), and
                // leaving the row on the unpainted pane would strand a CLI
                // that may well be alive there, two CLIs on one session.
                let roll_back = match old_cli {
                    Some(CliPresence::Hosts) => true,
                    Some(CliPresence::Unknown) => {
                        warn!(
                            terminal_id = %current,
                            "respawn-liveness: could not read whether the old pane still hosts a CLI (process snapshot unavailable) — rolling back onto it, as its child still runs"
                        );
                        true
                    }
                    Some(CliPresence::NoCli) => {
                        warn!(
                            terminal_id = %current,
                            "respawn-liveness: the old pane no longer hosts a CLI (a bare shell) — the unpainted new pane keeps the session"
                        );
                        false
                    }
                    None => false,
                };
                if let (Some(old), true) = (old_running, roll_back) {
                    // A migration whose new CLI never painted, while the old
                    // CLI still runs: keep the session where it is PROVEN to
                    // live. Leaving the row on the unpainted pane would strand
                    // the old CLI with no row, and that pane's later close
                    // would end the session (coord `Closed`, the workdir nonce
                    // revoked) under the still-running old CLI. The unproven
                    // pane is superseded and closed; it held nothing the old
                    // pane does not.
                    store.restore_record_exact(old.clone());
                    let _ = hold.retire(&current, &old.terminal_id);
                    hold.finish_dropping();
                    warn!(
                        terminal_id = %current,
                        "respawn-liveness: resumed CLI is running but never painted — the migration is rolled back onto the old pane"
                    );
                    return RespawnOutcome::UnconfirmedRolledBack {
                        terminal_id: current,
                    };
                }
                // No old pane to fall back on — none, gone, or a shell whose
                // CLI exited: the new pane is the session's only host and keeps
                // the row. UNKNOWN, not dead. An old pane still alive as a bare
                // shell is left open (nothing is killed on an UNKNOWN), marked
                // superseded so its later close ends nothing.
                if let Some(o) = old {
                    panes.move_isolated_edit_ctx(&o.terminal_id, &current);
                }
                if let Some(o) = old_running {
                    store.mark_terminal_superseded(&o.terminal_id, &current);
                    if hold.has_held(&o.terminal_id) {
                        // Its close already arrived (and is dropped with the
                        // hold): no later close will consume the mark.
                        store.unmark_terminal_superseded(&o.terminal_id);
                    }
                }
                hold.finish_replaying(Some(&current));
                warn!(
                    terminal_id = %current,
                    "respawn-liveness: resumed CLI is running but never painted — kept (respawn-unconfirmed)"
                );
                return RespawnOutcome::Unconfirmed {
                    terminal_id: current,
                };
            }
            LivenessVerdict::Died(code) => {
                warn!(
                    terminal_id = %current,
                    exit_code = ?code,
                    attempt = attempts,
                    "respawn-liveness: resumed CLI exited before painting"
                );
                let stamp = || store.get(&session).and_then(|r| r.last_session_start_at);
                let mut launch_failed = death_was_launch_failure(&current_pane, stamp());
                if launch_failed {
                    effects.await_launch_stamp_grace().await;
                    launch_failed = death_was_launch_failure(&current_pane, stamp());
                }
                launch_failures.push(launch_failed);
                let mut retry_spawn_error = None;
                // Each retry consumes an attempt whether or not its spawn
                // succeeds. A USER close of any pane of this respawn is checked
                // before the pause, after it, and when the pane is retired —
                // never respawned behind.
                while attempts < max_attempts && !hold.user_closed() {
                    effects.pause_before_retry(attempts).await;
                    if hold.old_pane() == Some(OldPane::ClosedByUser) {
                        continue 'proof;
                    }
                    if hold.user_closed() {
                        break;
                    }
                    attempts += 1;
                    let spawned = hold.spawned.clone();
                    match effects.spawn_next(&spawned).await {
                        Ok(next) => {
                            let retired = hold.retire(&current, &next.terminal_id);
                            current = next.terminal_id.clone();
                            current_pane = next;
                            hold.set_current(&current);
                            // An old-pane close wins over a close of the
                            // retired pane landing in the same spawn: the top
                            // of the proof loop abandons the migration and
                            // closes the session as the user asked.
                            if hold.old_pane() == Some(OldPane::ClosedByUser) {
                                continue 'proof;
                            }
                            if let Some(c) = retired.filter(HeldClose::is_user_close) {
                                // The user closed the dead pane while the retry
                                // spawned: honour it — the new pane goes too.
                                return end_failed(
                                    hold,
                                    store,
                                    old,
                                    &current,
                                    attempts,
                                    Failure::ClosedByUser(c),
                                );
                            }
                            continue 'proof;
                        }
                        // A migration's CLI hold saw the USER close the old
                        // pane or a pane of this respawn (on a retry nothing
                        // else aborts it): no further retry, and not a launch
                        // attempt — the checks below end it as the user asked.
                        Err(SpawnNextError::HoldAborted) => {
                            // Nothing was attempted: uncount it.
                            attempts -= 1;
                            warn!(attempts, "respawn-liveness: a user close ended a retry's wait for the Claude CLI");
                            break;
                        }
                        Err(e) => {
                            warn!(attempt = attempts, error = %e, "respawn-liveness: retry spawn failed");
                            launch_failures.push(true);
                            retry_spawn_error = Some(e.to_string());
                        }
                    }
                }
                // The user may have closed the OLD pane during the LAST retry
                // spawn, which failed: no pause follows to see it. Honour that
                // close (the session ends `explicit`, never as the dead pane's
                // restorable `pty-exit`) rather than report a death.
                if hold.old_pane() == Some(OldPane::ClosedByUser) {
                    hold.abort_for_closed_old(&current);
                    return RespawnOutcome::OldPaneClosed { attempts };
                }
                let failure = match hold.take_user_close() {
                    Some(c) => Failure::ClosedByUser(c),
                    None => Failure::Died {
                        exit_code: code,
                        retry_spawn_error,
                        all_launch_failures: launch_failures.iter().all(|f| *f),
                    },
                };
                return end_failed(hold, store, old, &current, attempts, failure);
            }
        }
    }
}

/// Mark `from` superseded by `to`, give `to` the worktree claims the session
/// works under, then close `from`. A close that fails (the
/// pane was already gone) withdraws the mark, so the register holds only
/// closes still expected.
fn hand_off(store: &SessionLifecycleStore, panes: &dyn PaneOps, from: &str, to: &str) {
    store.mark_terminal_superseded(from, to);
    panes.move_isolated_edit_ctx(from, to);
    if let Err(e) = panes.close(from) {
        store.unmark_terminal_superseded(from);
        info!(from, to, error = %e, "respawn-liveness: superseded pane was already gone");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::session_lifecycle_store::CloseOutcome;
    use crate::terminal::graceful_exit::ScreenText;
    use std::collections::VecDeque;

    const SID: &str = "7b4a9fb4-5526-4ab0-b89e-f13b6316874a";

    fn screen(rows: &[&str], cursor_row: u16) -> ScreenText {
        ScreenText {
            lines: rows.iter().map(|r| r.to_string()).collect(),
            cursor_row,
            cursor_col: 2,
            cursor_row_dim: None,
        }
    }

    fn ready_screen() -> ScreenText {
        let rule = "─".repeat(75);
        screen(
            &[
                "● resumed",
                &rule,
                "❯\u{a0}",
                &rule,
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
            ],
            2,
        )
    }

    fn busy_screen() -> ScreenText {
        screen(&["✻ Thinking… (esc to interrupt)"], 0)
    }

    fn blank_screen() -> ScreenText {
        screen(&[""], 0)
    }

    // ---- OwedSettle ---------------------------------------------------------

    #[test]
    fn an_owed_settle_runs_its_settle_once() {
        let mut got = None;
        OwedSettle::new(Some(7), |_| panic!("settled, so no fallback")).settle(|v| got = Some(v));
        assert_eq!(got, Some(7));
        OwedSettle::<u8>::new(None, |_| panic!("nothing owed"))
            .settle(|_| panic!("nothing to settle"));
    }

    /// Suggestion: a cancelled migration future drops its owed settle — that
    /// must settle through the fallback (keeping the anchor), never panic.
    #[test]
    fn an_owed_settle_dropped_unsettled_runs_its_fallback_without_panicking() {
        let got = Arc::new(std::sync::Mutex::new(None));
        let g = Arc::clone(&got);
        drop(OwedSettle::new(Some(7), move |v| {
            *g.lock().unwrap() = Some(v)
        }));
        assert_eq!(*got.lock().unwrap(), Some(7));
    }

    #[tokio::test]
    async fn an_owed_settle_held_by_an_aborted_task_settles_through_its_fallback() {
        let (tx, rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            let _owed = OwedSettle::new(Some(9), move |v| tx.send(v).unwrap());
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), 9);
    }

    #[test]
    fn retry_delays_follow_the_spawn_budget() {
        assert_eq!(retry_delay(1), Duration::from_secs(1));
        assert_eq!(retry_delay(2), Duration::from_secs(3));
        assert_eq!(retry_delay(9), Duration::from_secs(6));
    }

    // ---- judge: every arm, literal inputs --------------------------------

    #[test]
    fn judge_child_exit_is_died_at_once_whatever_the_screen() {
        assert_eq!(
            judge(Some(Some(127)), &IdlePromptProbe::Busy, true, false),
            LivenessVerdict::Died(Some(127))
        );
        assert_eq!(
            judge(Some(None), &IdlePromptProbe::Ready, true, true),
            LivenessVerdict::Died(None)
        );
    }

    #[test]
    fn judge_busy_is_alive() {
        assert_eq!(
            judge(None, &IdlePromptProbe::Busy, false, false),
            LivenessVerdict::Alive
        );
    }

    #[test]
    fn judge_ready_is_alive_only_once_settled() {
        assert_eq!(
            judge(None, &IdlePromptProbe::Ready, true, false),
            LivenessVerdict::Alive
        );
        assert_eq!(
            judge(None, &IdlePromptProbe::Ready, false, false),
            LivenessVerdict::Pending
        );
    }

    #[test]
    fn judge_no_paint_is_pending_then_unconfirmed_at_the_deadline() {
        let p = IdlePromptProbe::NotYet("no prompt".into());
        assert_eq!(judge(None, &p, false, false), LivenessVerdict::Pending);
        assert_eq!(judge(None, &p, false, true), LivenessVerdict::Unconfirmed);
        assert_eq!(
            judge(None, &IdlePromptProbe::Ready, false, true),
            LivenessVerdict::Unconfirmed,
            "an unsettled Ready at the deadline is still unknown"
        );
    }

    // ---- the poll loop ---------------------------------------------------

    fn scripted(
        readings: Vec<Option<(Option<Option<i32>>, ScreenText)>>,
    ) -> impl FnMut() -> Option<PaneReading> {
        let mut q: VecDeque<_> = readings.into();
        let last = q.back().cloned().flatten();
        move || {
            let r = q.pop_front().unwrap_or_else(|| last.clone());
            r.map(|(exited, screen)| PaneReading { exited, screen })
        }
    }

    /// The 11:51Z shape: a child that exited is Died on the first read, not
    /// after the 3-minute deadline.
    #[tokio::test(start_paused = true)]
    async fn a_dead_child_is_died_without_waiting_out_the_deadline() {
        let started = tokio::time::Instant::now();
        let v = await_liveness_with(
            scripted(vec![Some((Some(Some(127)), blank_screen()))]),
            RESUME_LIVENESS_POLL,
            RESUME_LIVENESS_DEADLINE,
        )
        .await;
        assert_eq!(v, LivenessVerdict::Died(Some(127)));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_prompt_is_alive_on_the_second_identical_read() {
        let v = await_liveness_with(
            scripted(vec![
                Some((None, blank_screen())),
                Some((None, ready_screen())),
                Some((None, ready_screen())),
            ]),
            RESUME_LIVENESS_POLL,
            RESUME_LIVENESS_DEADLINE,
        )
        .await;
        assert_eq!(v, LivenessVerdict::Alive);
    }

    #[tokio::test(start_paused = true)]
    async fn a_live_unpainted_child_is_unconfirmed_at_the_deadline() {
        let v = await_liveness_with(
            scripted(vec![Some((None, blank_screen()))]),
            RESUME_LIVENESS_POLL,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(v, LivenessVerdict::Unconfirmed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_vanished_pane_is_died() {
        let v = await_liveness_with(
            scripted(vec![Some((None, busy_screen())), None]),
            RESUME_LIVENESS_POLL,
            RESUME_LIVENESS_DEADLINE,
        )
        .await;
        assert_eq!(v, LivenessVerdict::Alive, "busy on the first read wins");
        let v = await_liveness_with(
            scripted(vec![None]),
            RESUME_LIVENESS_POLL,
            RESUME_LIVENESS_DEADLINE,
        )
        .await;
        assert_eq!(v, LivenessVerdict::Died(None));
    }

    // ---- confirm_respawn: the migration arms ------------------------------

    fn record(terminal_id: &str, config_dir: &str) -> TerminalSessionRecord {
        TerminalSessionRecord {
            config_dir: Some(config_dir.to_string()),
            working_dir: Some("/work".to_string()),
            zone_index: 2,
            terminal_id: terminal_id.to_string(),
            confirmed_at: Some(1),
            ..crate::session::session_lifecycle_store::test_open_record(SID)
        }
    }

    /// The superseded pane's worktree claims go to the pane that runs the
    /// session before the old one closes.
    #[test]
    fn a_hand_off_moves_the_isolated_edit_context() {
        use crate::agent_worktree::isolated_edit::IsolatedEditContext;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let terminals = Arc::new(crate::terminal::TerminalManager::new());
        let pane = |id: &str| {
            let pane = Arc::new(crate::terminal::session::tests::make_test_session(
                Arc::new(std::sync::Mutex::new(Vec::new())),
            ));
            pane.set_alive_for_test(false);
            terminals.insert_for_test(id, Arc::clone(&pane));
            pane
        };
        let (old, new) = (pane("old"), pane("new"));
        old.set_isolated_edit_ctx(IsolatedEditContext::for_test(Vec::new(), Vec::new()));
        // A pane that is gone takes nothing.
        terminals.move_isolated_edit_ctx("old", "gone");
        hand_off(&store, &ManagerPanes(Arc::clone(&terminals)), "old", "new");
        assert!(terminals.get("old").is_none(), "the old pane closed");
        assert!(new.take_isolated_edit_ctx().is_some());
    }

    /// A fake resume seam over a REAL lifecycle store: each spawn re-keys the
    /// row onto a new terminal under the destination account, as the pinned
    /// capture hint does; each pane's verdict is scripted.
    /// Fake panes: a pane is alive until it is closed or listed `gone`.
    #[derive(Default)]
    struct FakePanes {
        closed: std::sync::Mutex<Vec<String>>,
        /// Panes whose close fails (already gone).
        gone: std::sync::Mutex<Vec<String>>,
        /// `(from, to)` of every isolated-edit context move.
        moved: std::sync::Mutex<Vec<(String, String)>>,
        /// Panes still alive whose subtree holds no `claude` (a bare shell).
        no_claude: std::sync::Mutex<Vec<String>>,
        /// Panes whose subtree cannot be read (a failed process snapshot).
        unreadable: std::sync::Mutex<Vec<String>>,
        /// Runs once while the NEXT probe awaits — something landing then.
        #[allow(clippy::type_complexity)]
        on_probe: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl PaneOps for FakePanes {
        fn close(&self, terminal_id: &str) -> Result<(), String> {
            if self.gone.lock().unwrap().iter().any(|g| g == terminal_id) {
                return Err("gone".into());
            }
            self.closed.lock().unwrap().push(terminal_id.to_string());
            Ok(())
        }
        fn move_isolated_edit_ctx(&self, from: &str, to: &str) {
            assert!(
                !self.closed.lock().unwrap().iter().any(|c| c == from),
                "{from} closed with its context still on it"
            );
            self.moved.lock().unwrap().push((from.into(), to.into()));
        }
        fn alive(&self, terminal_id: &str) -> bool {
            !self.gone.lock().unwrap().iter().any(|g| g == terminal_id)
                && !self.closed.lock().unwrap().iter().any(|c| c == terminal_id)
        }
        fn hosts_claude<'a>(&'a self, terminal_id: &'a str) -> BoxFuture<'a, CliPresence> {
            if let Some(f) = self.on_probe.lock().unwrap().take() {
                f();
            }
            let listed = |l: &std::sync::Mutex<Vec<String>>| {
                l.lock().unwrap().iter().any(|n| n == terminal_id)
            };
            let presence = if !self.alive(terminal_id) || listed(&self.no_claude) {
                CliPresence::NoCli
            } else if listed(&self.unreadable) {
                CliPresence::Unknown
            } else {
                CliPresence::Hosts
            };
            Box::pin(async move { presence })
        }
    }

    struct Fake<'a> {
        store: &'a SessionLifecycleStore,
        verdicts: VecDeque<LivenessVerdict>,
        spawn_errors: VecDeque<Option<String>>,
        spawned: Vec<String>,
        panes: Arc<FakePanes>,
        /// When set, a pane judged `Died` first delivers its exit-close — the
        /// frontend's `pty-exit`, which fires the moment the child exits —
        /// exactly as production does, before the verdict returns.
        exit_close: bool,
        exit_close_outcomes: Vec<CloseOutcome>,
        /// When set, a pane judged `Died` was closed by the USER first (the
        /// frontend's `explicit` close, then its exit).
        user_close: bool,
        /// When set, every spawn's child exits INSIDE the spawn — after the
        /// row is re-keyed onto it, before `spawn_next` returns — and its
        /// pty-exit close arrives in that gap.
        close_in_spawn: bool,
        /// When set, the USER closes the OLD pane while the FIRST spawn runs.
        close_old_in_spawn: bool,
        /// When set, the USER closes the dead pane during the pause before a
        /// retry — after its verdict was read.
        user_close_in_pause: bool,
        /// When set, the USER closes the dead pane while the RETRY spawns.
        user_close_prev_in_spawn: bool,
        /// Every pane `await_liveness` was asked to prove, in order.
        awaited: Vec<String>,
        /// When set, the USER closes the OLD pane during the retry pause.
        close_old_in_pause: bool,
        /// When set, the USER closes the OLD pane while a RETRY spawns.
        close_old_in_retry_spawn: bool,
        /// When set, the USER closes the OLD pane while a RETRY spawns, and
        /// that retry spawn then FAILS (a scripted spawn error).
        close_old_in_failing_retry_spawn: bool,
        /// When set, the OLD pane's CLI EXITS (a `pty-exit`, not the user)
        /// while the first spawn runs; the pane itself still reads alive.
        old_exits_in_spawn: bool,
        /// When set, the OLD pane VANISHES (no close seen) while the first
        /// spawn runs.
        old_vanishes_in_spawn: bool,
        /// When set, the FIRST pane judged `Alive` has already exited: its
        /// pty-exit close is delivered before the verdict returns.
        exit_on_first_alive: bool,
        /// When set, the USER closes `new-1` (already retired) while `new-2`
        /// is being proven.
        user_close_retired_while_proving: bool,
        /// When set, the USER dismisses a STALE tab (`stale`, a dead pane
        /// still carrying this session id, owning no open row) while each
        /// pane is being proven.
        user_close_stale_while_proving: bool,
        /// Whether each spawned pane's argv carried `--settings`.
        carried_settings: bool,
        /// Panes (by spawn order, 1-based) whose CLI STARTED: the row's
        /// SessionStart stamp is written when each is judged.
        started: Vec<usize>,
        /// Panes (1-based) whose SessionStart stamp lands only during the
        /// launch-stamp grace, after the pane was judged dead.
        stamp_in_grace: Vec<usize>,
    }

    impl Fake<'_> {
        fn closed(&self) -> Vec<String> {
            self.panes.closed.lock().unwrap().clone()
        }
    }

    impl<'a> Fake<'a> {
        fn new(store: &'a SessionLifecycleStore, verdicts: Vec<LivenessVerdict>) -> Self {
            Self {
                store,
                verdicts: verdicts.into(),
                spawn_errors: VecDeque::new(),
                spawned: Vec::new(),
                panes: Arc::new(FakePanes::default()),
                exit_close: false,
                exit_close_outcomes: Vec::new(),
                user_close: false,
                close_in_spawn: false,
                close_old_in_spawn: false,
                user_close_in_pause: false,
                user_close_prev_in_spawn: false,
                awaited: Vec::new(),
                close_old_in_pause: false,
                close_old_in_retry_spawn: false,
                close_old_in_failing_retry_spawn: false,
                old_exits_in_spawn: false,
                old_vanishes_in_spawn: false,
                exit_on_first_alive: false,
                user_close_retired_while_proving: false,
                user_close_stale_while_proving: false,
                carried_settings: false,
                started: Vec::new(),
                stamp_in_grace: Vec::new(),
            }
        }
    }

    impl RespawnEffects for Fake<'_> {
        fn claude_session_id(&self) -> &str {
            SID
        }
        async fn spawn_next(&mut self, _spawned: &[String]) -> Result<SpawnedPane, SpawnNextError> {
            if let Some(Some(e)) = self.spawn_errors.pop_front() {
                if self.close_old_in_failing_retry_spawn && !self.spawned.is_empty() {
                    let o = self
                        .store
                        .record_close_checked(SID, Some("old"), "explicit");
                    self.exit_close_outcomes.push(o);
                    self.panes.gone.lock().unwrap().push("old".into());
                }
                return Err(SpawnNextError::Spawn(e));
            }
            if self.old_vanishes_in_spawn && self.spawned.is_empty() {
                self.panes.gone.lock().unwrap().push("old".into());
            }
            if self.old_exits_in_spawn && self.spawned.is_empty() {
                let o = self
                    .store
                    .record_close_checked(SID, Some("old"), "pty-exit");
                self.exit_close_outcomes.push(o);
            }
            if self.close_old_in_retry_spawn && !self.spawned.is_empty() {
                let o = self
                    .store
                    .record_close_checked(SID, Some("old"), "explicit");
                self.exit_close_outcomes.push(o);
                self.panes.gone.lock().unwrap().push("old".into());
            }
            if self.close_old_in_spawn && self.spawned.is_empty() {
                let o = self
                    .store
                    .record_close_checked(SID, Some("old"), "explicit");
                self.exit_close_outcomes.push(o);
                self.panes.gone.lock().unwrap().push("old".into());
            }
            if self.user_close_prev_in_spawn {
                if let Some(prev) = self.spawned.last() {
                    let o = self.store.record_close_checked(SID, Some(prev), "explicit");
                    self.exit_close_outcomes.push(o);
                }
            }
            let id = format!("new-{}", self.spawned.len() + 1);
            self.store.record_open(record(&id, "/dst"));
            if self.close_in_spawn {
                let o = self.store.record_close_checked(SID, Some(&id), "pty-exit");
                self.exit_close_outcomes.push(o);
            }
            self.spawned.push(id.clone());
            // Spawned "now"; a pane that STARTS its CLI stamps the row's
            // SessionStart after this (see `stamp_on_await`).
            let created_at_ms = chrono::Utc::now().timestamp_millis();
            Ok(SpawnedPane {
                terminal_id: id,
                created_at_ms: Some(created_at_ms),
                carried_settings: self.carried_settings,
            })
        }
        async fn await_liveness(&mut self, terminal_id: &str) -> LivenessVerdict {
            self.awaited.push(terminal_id.to_string());
            let nth = self
                .spawned
                .iter()
                .position(|t| t == terminal_id)
                .map(|i| i + 1);
            if nth.is_some_and(|n| self.started.contains(&n)) {
                // Strictly after the pane's `created_at`.
                std::thread::sleep(Duration::from_millis(2));
                self.store.note_session_start_hook(SID);
            }
            let v = self
                .verdicts
                .pop_front()
                .expect("a scripted verdict per pane");
            if self.exit_on_first_alive && v == LivenessVerdict::Alive && self.awaited.len() == 1 {
                let o = self
                    .store
                    .record_close_checked(SID, Some(terminal_id), "pty-exit");
                self.exit_close_outcomes.push(o);
            }
            if self.user_close_stale_while_proving {
                let o = self
                    .store
                    .record_close_checked(SID, Some("stale"), "explicit");
                self.exit_close_outcomes.push(o);
            }
            if self.user_close_retired_while_proving && terminal_id == "new-2" {
                let o = self
                    .store
                    .record_close_checked(SID, Some("new-1"), "explicit");
                self.exit_close_outcomes.push(o);
            }
            if self.user_close && matches!(v, LivenessVerdict::Died(_)) {
                let o = self
                    .store
                    .record_close_checked(SID, Some(terminal_id), "explicit");
                self.exit_close_outcomes.push(o);
            }
            if (self.exit_close || self.user_close) && matches!(v, LivenessVerdict::Died(_)) {
                let o = self
                    .store
                    .record_close_checked(SID, Some(terminal_id), "pty-exit");
                self.exit_close_outcomes.push(o);
            }
            v
        }
        async fn pause_before_retry(&mut self, _retry: usize) {
            if self.close_old_in_pause {
                let o = self
                    .store
                    .record_close_checked(SID, Some("old"), "explicit");
                self.exit_close_outcomes.push(o);
                self.panes.gone.lock().unwrap().push("old".into());
            }
            if self.user_close_in_pause {
                if let Some(prev) = self.spawned.last() {
                    let o = self.store.record_close_checked(SID, Some(prev), "explicit");
                    self.exit_close_outcomes.push(o);
                }
            }
        }
        async fn await_launch_stamp_grace(&mut self) {
            if self.stamp_in_grace.contains(&self.spawned.len()) {
                std::thread::sleep(Duration::from_millis(2));
                self.store.note_session_start_hook(SID);
            }
        }
        fn panes(&self) -> Arc<dyn PaneOps> {
            self.panes.clone()
        }
    }

    fn fresh_store() -> (tempfile::TempDir, SessionLifecycleStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        store.record_open(record("old", "/src"));
        (dir, store)
    }

    fn superseded(store: &SessionLifecycleStore, terminal: &str) -> bool {
        matches!(
            store.record_close_checked(SID, Some(terminal), "pty-exit"),
            CloseOutcome::TerminalSuperseded { .. }
        )
    }

    #[tokio::test]
    async fn alive_and_painted_closes_the_old_pane_once() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Alive]);
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Alive {
                terminal_id: "new-1".into(),
                attempts: 1
            }
        );
        assert_eq!(fx.closed(), vec!["old".to_string()]);
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.terminal_id.as_str(), row.config_dir.as_deref()),
            ("new-1", Some("/dst"))
        );
        assert!(
            superseded(&store, "old"),
            "the old pane's exit-close is TerminalSuperseded"
        );
        assert_eq!(store.get(SID).unwrap().state, "open");
        assert_eq!(
            *fx.panes.moved.lock().unwrap(),
            [("old".into(), "new-1".into())]
        );
    }

    /// An old pane that exits while the new one starts is not handed off, but
    /// its tab can still be listed with the context on it.
    #[tokio::test]
    async fn an_old_pane_that_exits_meanwhile_still_gives_its_context_up() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Alive]);
        fx.old_exits_in_spawn = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert!(matches!(out, RespawnOutcome::Alive { .. }), "{out:?}");
        assert_eq!(
            *fx.panes.moved.lock().unwrap(),
            [("old".into(), "new-1".into())]
        );
    }

    #[tokio::test]
    async fn died_then_alive_on_retry_two_closes_the_old_pane_once() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(
            &store,
            vec![LivenessVerdict::Died(Some(127)), LivenessVerdict::Alive],
        );
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Alive {
                terminal_id: "new-2".into(),
                attempts: 2
            }
        );
        assert_eq!(fx.closed(), vec!["new-1".to_string(), "old".to_string()]);
        assert_eq!(
            fx.closed().iter().filter(|c| *c == "old").count(),
            1,
            "the old pane closes exactly once"
        );
        assert!(
            superseded(&store, "new-1"),
            "the dead pane's exit-close closes nothing"
        );
        assert!(superseded(&store, "old"));
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.terminal_id.as_str()),
            ("open", "new-2")
        );
    }

    #[tokio::test]
    async fn died_on_every_attempt_rolls_back_onto_the_old_pane() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(
            &store,
            vec![
                LivenessVerdict::Died(Some(127)),
                LivenessVerdict::Died(Some(127)),
                LivenessVerdict::Died(Some(1)),
            ],
        );
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Died {
                exit_code: Some(1),
                attempts: 3,
                retry_spawn_error: None,
                all_launch_failures: false,
            }
        );
        assert_eq!(fx.spawned.len(), 3);
        assert!(
            !fx.closed().contains(&"old".to_string()),
            "the old pane stays open"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(row.state, "open");
        assert_eq!(
            row.terminal_id, "old",
            "the row is bound to the old terminal again"
        );
        assert_eq!(
            row.config_dir.as_deref(),
            Some("/src"),
            "and to the old account"
        );
        for dead in ["new-1", "new-2", "new-3"] {
            assert!(
                superseded(&store, dead),
                "{dead}'s exit-close must close nothing"
            );
        }
        assert_eq!(store.get(SID).unwrap().state, "open");
        assert_eq!(
            RespawnOutcome::died_reason(Some(1), 3),
            "respawn-died: exit 1 after 3 attempts"
        );
    }

    /// A row a closer reached first is re-opened by the rollback.
    #[tokio::test]
    async fn rollback_reopens_a_row_a_closer_got_to_first() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127))]);
        // Every retry spawn fails, so the budget is spent on spawn errors.
        fx.spawn_errors = vec![
            None,
            Some("claude_cli_unavailable:not_found".into()),
            Some("claude_cli_unavailable:not_found".into()),
        ]
        .into();
        // Simulate `poll-dead` on the dead pane between spawn and rollback.
        struct Closing<'a, 'b>(&'b mut Fake<'a>);
        impl RespawnEffects for Closing<'_, '_> {
            fn claude_session_id(&self) -> &str {
                SID
            }
            async fn spawn_next(
                &mut self,
                spawned: &[String],
            ) -> Result<SpawnedPane, SpawnNextError> {
                self.0.spawn_next(spawned).await
            }
            async fn await_liveness(&mut self, t: &str) -> LivenessVerdict {
                let v = self.0.await_liveness(t).await;
                self.0.store.record_close(SID, "poll-dead");
                v
            }
            async fn pause_before_retry(&mut self, _r: usize) {}
            fn panes(&self) -> Arc<dyn PaneOps> {
                self.0.panes()
            }
        }
        let out = confirm_respawn(
            &mut Closing(&mut fx),
            &store,
            Some(&old),
            MAX_RESPAWN_ATTEMPTS,
        )
        .await;
        assert!(
            matches!(
                out,
                RespawnOutcome::Died {
                    attempts: 3,
                    retry_spawn_error: Some(_),
                    ..
                }
            ),
            "{out:?}"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.terminal_id.as_str()),
            ("open", "old")
        );
    }

    #[tokio::test]
    async fn alive_but_unpainted_with_the_old_pane_running_rolls_back_onto_it() {
        // Round 4, finding 1: the unproven pane is closed and the session stays
        // on the old pane, whose CLI still runs — never stranded with no row.
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Unconfirmed]);
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::UnconfirmedRolledBack {
                terminal_id: "new-1".into()
            }
        );
        assert_eq!(
            fx.closed(),
            vec!["new-1".to_string()],
            "the unproven pane is closed"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(
            (
                row.state.as_str(),
                row.terminal_id.as_str(),
                row.config_dir.as_deref()
            ),
            ("open", "old", Some("/src"))
        );
        assert!(
            superseded(&store, "new-1"),
            "the unproven pane's exit-close closes nothing"
        );
        assert_eq!(
            closes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no coord Closed, nonce kept"
        );
        assert_eq!(store.get(SID).unwrap().state, "open");
        assert!(fx.panes.moved.lock().unwrap().is_empty());
    }

    /// Without an old pane (respawn receiver, resume door) an unpainted pane is
    /// the session's only host: it keeps the row, UNKNOWN.
    #[tokio::test]
    async fn alive_but_unpainted_without_an_old_pane_keeps_the_row() {
        let (_d, store) = fresh_store();
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Unconfirmed]);
        let out = confirm_respawn(&mut fx, &store, None, MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Unconfirmed {
                terminal_id: "new-1".into()
            }
        );
        assert!(fx.closed().is_empty());
        assert_eq!(store.get(SID).unwrap().terminal_id, "new-1");
    }

    /// The existing `unmark` arm: the old pane was closed by the operator after
    /// exhaustion, so its close fails and the supersede mark is withdrawn.
    #[tokio::test]
    async fn an_old_pane_already_gone_withdraws_its_supersede_mark() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Alive]);
        fx.old_vanishes_in_spawn = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert!(matches!(out, RespawnOutcome::Alive { .. }));
        assert!(
            !superseded(&store, "old"),
            "a mark nothing will consume must be withdrawn"
        );
    }

    #[tokio::test]
    async fn a_failed_first_spawn_moves_nothing() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![]);
        fx.spawn_errors = vec![Some("boom".into())].into();
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::NotSpawned(FirstSpawnError::Spawn("boom".into()))
        );
        assert!(fx.closed().is_empty());
        assert_eq!(store.get(SID).unwrap().terminal_id, "old");
    }

    /// A second hint on the old terminal after a migration finds no row — the
    /// row was re-keyed — so it is a no-op (the cap would admit it); after a
    /// rollback the row is back on the old terminal and a hint can migrate.
    #[tokio::test]
    async fn the_old_terminal_owns_no_row_after_a_migration_and_owns_it_again_after_a_rollback() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Alive]);
        confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert!(store.find_open_by_terminal("old").is_none());

        let (_d2, store2) = fresh_store();
        let mut fx = Fake::new(&store2, vec![LivenessVerdict::Died(Some(127)); 3]);
        confirm_respawn(&mut fx, &store2, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        let again = store2.find_open_by_terminal("old").expect("rolled back");
        assert_eq!(again.config_dir.as_deref(), Some("/src"));
    }

    // ---- confirm_respawn: no old pane (receiver, resume door) -------------

    #[tokio::test]
    async fn without_an_old_pane_every_death_closes_the_dead_pane_and_reports_died() {
        let (_d, store) = fresh_store();
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127)); 3]);
        let out = confirm_respawn(&mut fx, &store, None, MAX_RESPAWN_ATTEMPTS).await;
        assert!(matches!(
            out,
            RespawnOutcome::Died {
                exit_code: Some(127),
                attempts: 3,
                ..
            }
        ));
        assert_eq!(fx.closed(), vec!["new-1", "new-2", "new-3"]);
        assert!(superseded(&store, "new-1"));
        assert!(superseded(&store, "new-2"));
    }

    // ---- the dead pane's own exit-close (review finding 1) ----------------

    /// A store whose close observer (the production coord `Closed` enqueue,
    /// and the same branch that revokes the workdir nonce) counts real closes.
    fn observed_store() -> (
        tempfile::TempDir,
        SessionLifecycleStore,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (d, store) = fresh_store();
        let closes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&closes);
        store.attach_close_observer(move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        (d, store, closes)
    }

    #[tokio::test]
    async fn a_dead_panes_exit_close_during_a_migration_closes_nothing_and_rolls_back() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127)); 3]);
        fx.exit_close = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert!(
            matches!(out, RespawnOutcome::Died { attempts: 3, .. }),
            "{out:?}"
        );
        assert_eq!(fx.exit_close_outcomes.len(), 3);
        for o in &fx.exit_close_outcomes {
            assert!(
                matches!(o, CloseOutcome::HeldInFlight { .. }),
                "a dead pane's exit-close is held, never applied: {o:?}"
            );
        }
        assert_eq!(
            closes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no coord Closed was enqueued and no workdir nonce was released"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(
            (
                row.state.as_str(),
                row.terminal_id.as_str(),
                row.config_dir.as_deref()
            ),
            ("open", "old", Some("/src"))
        );
        assert_eq!(
            store.held_session_count(),
            0,
            "no hold outlives the respawn"
        );
        assert_eq!(
            store.superseded_terminal_count(),
            0,
            "a mark whose close already came is withdrawn"
        );
    }

    #[tokio::test]
    async fn a_dead_panes_exit_close_then_a_live_retry_keeps_the_row_open_on_the_retry() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(
            &store,
            vec![LivenessVerdict::Died(Some(127)), LivenessVerdict::Alive],
        );
        fx.exit_close = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert!(
            matches!(out, RespawnOutcome::Alive { attempts: 2, .. }),
            "{out:?}"
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.terminal_id.as_str()),
            ("open", "new-2")
        );
        assert_eq!(store.held_session_count(), 0);
    }

    #[tokio::test]
    async fn without_an_old_pane_the_last_dead_pane_is_closed_for_real_exactly_once() {
        for exit_close in [true, false] {
            let (_d, store, closes) = observed_store();
            let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127)); 3]);
            fx.exit_close = exit_close;
            let out = confirm_respawn(&mut fx, &store, None, MAX_RESPAWN_ATTEMPTS).await;
            assert!(matches!(out, RespawnOutcome::Died { .. }), "{out:?}");
            assert_eq!(
                closes.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "exit_close={exit_close}: the session ended, and is closed once"
            );
            let row = store.get(SID).unwrap();
            assert_eq!(
                (row.state.as_str(), row.close_reason.as_deref()),
                ("closed", Some("pty-exit")),
                "exit_close={exit_close}"
            );
            assert_eq!(store.held_session_count(), 0);
            assert_eq!(
                store.record_close_checked(SID, Some("new-3"), "pty-exit"),
                CloseOutcome::AlreadyClosed {
                    claude_session_id: SID.into()
                },
                "a late exit-close is a benign repeat"
            );
        }
    }

    /// Round 2, finding 2: a respawn future dropped mid-proof (task abort,
    /// shutdown) with NO old pane releases its hold and applies the current
    /// pane's held close — that session's own end; nothing stays held.
    #[tokio::test]
    async fn a_cancelled_respawn_without_an_old_pane_replays_the_current_panes_close() {
        let (_d, store, closes) = observed_store();
        store.record_open(record("new-1", "/dst"));
        {
            let mut hold = SessionCloseHold::new(&store, Arc::new(FakePanes::default()), SID, None);
            hold.set_current("new-1");
            assert!(matches!(
                store.record_close_checked(SID, Some("new-1"), "pty-exit"),
                CloseOutcome::HeldInFlight { .. }
            ));
            assert!(
                matches!(
                    store.record_close_checked(SID, None, "poll-dead"),
                    CloseOutcome::HeldInFlight { .. }
                ),
                "a terminal-less close of a held session is held too"
            );
            assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
        assert_eq!(store.held_session_count(), 0);
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.close_reason.as_deref()),
            ("closed", Some("pty-exit")),
            "the FIRST held close is the one replayed"
        );
    }

    /// Round 2, finding 2 / round 3, finding 3: a MIGRATION cancelled
    /// mid-proof closes nothing of the session — the old pane still runs, so
    /// the old record is restored exactly — and CLOSES the pane under proof, so
    /// no second `claude --resume` runs on untracked.
    #[tokio::test]
    async fn a_cancelled_migration_restores_the_old_record_and_closes_nothing() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        store.record_open(record("new-1", "/dst"));
        let panes = Arc::new(FakePanes::default());
        {
            let mut hold = SessionCloseHold::new(&store, panes.clone(), SID, Some(&old));
            hold.set_current("new-1");
            assert!(matches!(
                store.record_close_checked(SID, Some("new-1"), "pty-exit"),
                CloseOutcome::HeldInFlight { .. }
            ));
        }
        assert_eq!(
            closes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no coord Closed, no nonce release"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(
            (
                row.state.as_str(),
                row.terminal_id.as_str(),
                row.config_dir.as_deref()
            ),
            ("open", "old", Some("/src"))
        );
        assert_eq!(store.held_session_count(), 0);
        assert_eq!(
            *panes.closed.lock().unwrap(),
            vec!["new-1".to_string()],
            "the pane under proof is closed, never left running untracked"
        );

        // And with no close held yet, the pane under proof is superseded, so
        // its later exit-close closes nothing either.
        let (_d2, store2, closes2) = observed_store();
        store2.record_open(record("new-1", "/dst"));
        {
            let mut hold =
                SessionCloseHold::new(&store2, Arc::new(FakePanes::default()), SID, Some(&old));
            hold.set_current("new-1");
        }
        assert!(superseded(&store2, "new-1"));
        assert_eq!(closes2.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(store2.get(SID).unwrap().terminal_id, "old");
    }

    /// The whole `confirm_respawn` future dropped mid-proof (not just the
    /// guard) leaves the migration restored onto the old pane.
    #[tokio::test]
    async fn an_aborted_migration_respawn_task_restores_the_old_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );
        store.record_open(record("old", "/src"));
        struct Hang(Arc<SessionLifecycleStore>);
        impl RespawnEffects for Hang {
            fn claude_session_id(&self) -> &str {
                SID
            }
            async fn spawn_next(
                &mut self,
                _spawned: &[String],
            ) -> Result<SpawnedPane, SpawnNextError> {
                self.0.record_open(record("new-1", "/dst"));
                Ok(SpawnedPane::bare("new-1"))
            }
            async fn await_liveness(&mut self, _t: &str) -> LivenessVerdict {
                std::future::pending().await
            }
            async fn pause_before_retry(&mut self, _r: usize) {}
            fn panes(&self) -> Arc<dyn PaneOps> {
                Arc::new(FakePanes::default())
            }
        }
        let s2 = Arc::clone(&store);
        let task = tokio::spawn(async move {
            let old = record("old", "/src");
            confirm_respawn(
                &mut Hang(Arc::clone(&s2)),
                &s2,
                Some(&old),
                MAX_RESPAWN_ATTEMPTS,
            )
            .await
        });
        for _ in 0..100 {
            if store.get(SID).unwrap().terminal_id == "new-1" {
                break;
            }
            tokio::task::yield_now().await;
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.terminal_id.as_str()),
            ("open", "old")
        );
        assert_eq!(store.held_session_count(), 0);
    }

    // ---- round 2, finding 1: a USER close of the pane under proof ----------

    #[tokio::test]
    async fn a_user_close_of_the_pane_under_proof_is_not_respawned() {
        let (_d, store, closes) = observed_store();
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(None); 3]);
        fx.user_close = true;
        let out = confirm_respawn(&mut fx, &store, None, MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::ClosedByUser { attempts: 1 });
        assert_eq!(
            fx.spawned.len(),
            1,
            "no `claude --resume` pane is spawned behind the user's close"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.close_reason.as_deref()),
            ("closed", Some("explicit")),
            "the user's close is honoured as the user's close"
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(store.held_session_count(), 0);
    }

    #[tokio::test]
    async fn a_user_close_of_the_new_pane_during_a_migration_rolls_back_without_a_retry() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(None); 3]);
        fx.user_close = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::ClosedByUser { attempts: 1 });
        assert_eq!(fx.spawned.len(), 1);
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.terminal_id.as_str()),
            ("open", "old")
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    // ---- round 2, finding 3: the spawn-to-hold gap ------------------------

    /// A child that exits INSIDE the spawn (row already re-keyed onto it,
    /// `spawn_next` not yet returned) has its close held too.
    #[tokio::test]
    async fn an_exit_close_inside_the_spawn_gap_is_held() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127)); 3]);
        fx.close_in_spawn = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert!(
            matches!(out, RespawnOutcome::Died { attempts: 3, .. }),
            "{out:?}"
        );
        for o in &fx.exit_close_outcomes {
            assert!(matches!(o, CloseOutcome::HeldInFlight { .. }), "{o:?}");
        }
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.terminal_id.as_str()),
            ("open", "old")
        );
    }

    /// Nit: a failed retry spawn consumes an attempt and the loop goes on.
    #[tokio::test]
    async fn a_failed_retry_spawn_consumes_an_attempt_and_the_retry_continues() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(
            &store,
            vec![LivenessVerdict::Died(Some(127)), LivenessVerdict::Alive],
        );
        fx.spawn_errors = vec![None, Some("claude_cli_unavailable:not_found".into()), None].into();
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Alive {
                terminal_id: "new-2".into(),
                attempts: 3
            }
        );
    }

    /// Suggestion: the rollback restores the old record exactly — a field the
    /// failed respawn stamped is not kept just because the old one was `None`.
    #[tokio::test]
    async fn rollback_restores_the_old_record_exactly() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        struct Stamping<'a, 'b>(&'b mut Fake<'a>);
        impl RespawnEffects for Stamping<'_, '_> {
            fn claude_session_id(&self) -> &str {
                SID
            }
            async fn spawn_next(
                &mut self,
                spawned: &[String],
            ) -> Result<SpawnedPane, SpawnNextError> {
                let pane = self.0.spawn_next(spawned).await?;
                let id = pane.terminal_id.clone();
                let mut rec = record(&id, "/dst");
                rec.account_label = Some("dst-account".into());
                rec.account_wrapper = Some("claude-dst".into());
                rec.session_name = Some("renamed".into());
                self.0.store.record_open(rec);
                Ok(pane)
            }
            async fn await_liveness(&mut self, t: &str) -> LivenessVerdict {
                self.0.await_liveness(t).await
            }
            async fn pause_before_retry(&mut self, _r: usize) {}
            fn panes(&self) -> Arc<dyn PaneOps> {
                self.0.panes()
            }
        }
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127)); 3]);
        confirm_respawn(
            &mut Stamping(&mut fx),
            &store,
            Some(&old),
            MAX_RESPAWN_ATTEMPTS,
        )
        .await;
        let row = store.get(SID).unwrap();
        assert_eq!(row.terminal_id, "old");
        assert_eq!(row.account_label, None);
        assert_eq!(row.account_wrapper, None);
        assert_eq!(row.session_name, None);
    }

    // ---- round 3 -----------------------------------------------------------

    /// Finding 1: the user closes the OLD pane while the first spawn waits
    /// (e.g. out a CLI install). The migration is abandoned: the session stays
    /// closed as the user asked — the spawn's re-key does not resurrect it —
    /// and the pane under proof is closed.
    #[tokio::test]
    async fn a_user_close_of_the_old_pane_mid_migration_ends_the_session() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Alive]);
        fx.close_old_in_spawn = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::OldPaneClosed { attempts: 1 });
        assert_eq!(fx.spawned.len(), 1);
        assert!(
            fx.closed().contains(&"new-1".to_string()),
            "the new pane is closed"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.close_reason.as_deref()),
            ("closed", Some("explicit")),
            "the user's close stands"
        );
        assert_eq!(
            closes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "closed exactly once"
        );
        assert_eq!(store.held_session_count(), 0);
    }

    /// Finding 1, the other half: the old pane is GONE (not by the user) and
    /// every attempt dies — nothing to roll back onto, so the row is closed
    /// for real rather than restored onto a dead terminal.
    #[tokio::test]
    async fn every_attempt_dying_with_the_old_pane_gone_closes_rather_than_restores() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127)); 3]);
        fx.old_vanishes_in_spawn = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert!(
            matches!(out, RespawnOutcome::Died { attempts: 3, .. }),
            "{out:?}"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(row.state, "closed", "never reopened on a dead old terminal");
        assert_ne!(row.terminal_id, "old");
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Finding 2: the user's close of the dead pane lands during the PAUSE
    /// before a retry — after the verdict was read. No retry is spawned.
    #[tokio::test]
    async fn a_user_close_during_the_retry_pause_is_honoured() {
        let (_d, store, closes) = observed_store();
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127)); 3]);
        fx.user_close_in_pause = true;
        let out = confirm_respawn(&mut fx, &store, None, MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::ClosedByUser { attempts: 1 });
        assert_eq!(
            fx.spawned.len(),
            1,
            "no pane is respawned behind the user's close"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.close_reason.as_deref()),
            ("closed", Some("explicit"))
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Finding 2: the user's close of the dead pane lands WHILE the retry
    /// spawns. `retire` takes it, and it ends the respawn — the just-spawned
    /// pane is closed too — instead of being dropped.
    #[tokio::test]
    async fn a_user_close_during_the_retry_spawn_ends_the_respawn() {
        let (_d, store, closes) = observed_store();
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127)); 3]);
        fx.user_close_prev_in_spawn = true;
        let out = confirm_respawn(&mut fx, &store, None, MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::ClosedByUser { attempts: 2 });
        assert_eq!(fx.spawned.len(), 2);
        assert_eq!(fx.closed(), vec!["new-1".to_string(), "new-2".to_string()]);
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.close_reason.as_deref()),
            ("closed", Some("explicit"))
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Nit: an UNCONFIRMED migration whose old pane is already gone leaves no
    /// supersede mark behind — no close of it is coming to consume one.
    #[tokio::test]
    async fn an_unconfirmed_migration_with_the_old_pane_gone_leaves_no_mark() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Unconfirmed]);
        fx.old_vanishes_in_spawn = true;
        confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(store.superseded_terminal_count(), 0);
    }

    // ---- round 4 -----------------------------------------------------------

    /// Finding 2: the old pane was closed BEFORE the respawn's hold existed
    /// (during the caller's usage probe / transcript copy). Its close was
    /// applied; nothing may move, or the spawn's re-key would reopen it.
    #[tokio::test]
    async fn an_old_pane_closed_before_the_hold_moves_nothing() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        store.record_close_checked(SID, Some("old"), "explicit");
        assert_eq!(
            closes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "fixture: applied"
        );
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Alive]);
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::OldPaneClosed { attempts: 0 });
        assert!(fx.spawned.is_empty(), "no pane is spawned");
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.close_reason.as_deref()),
            ("closed", Some("explicit")),
            "the user's close stands"
        );
        assert_eq!(store.held_session_count(), 0);

        // The same when the old pane is simply gone while its row is open.
        let (_d2, store2) = fresh_store();
        let mut fx2 = Fake::new(&store2, vec![LivenessVerdict::Alive]);
        fx2.panes.gone.lock().unwrap().push("old".into());
        let out2 = confirm_respawn(&mut fx2, &store2, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out2, RespawnOutcome::OldPaneClosed { attempts: 0 });
        assert!(fx2.spawned.is_empty());
    }

    /// Finding 3: a pane judged Alive whose exit-close is already held has
    /// exited. It must not be handed the session (closing the healthy old
    /// pane); it is treated as Died and retried.
    #[tokio::test]
    async fn an_alive_verdict_on_a_pane_whose_exit_is_held_is_treated_as_died() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Alive, LivenessVerdict::Alive]);
        fx.exit_on_first_alive = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Alive {
                terminal_id: "new-2".into(),
                attempts: 2
            }
        );
        assert_eq!(fx.closed(), vec!["new-1".to_string(), "old".to_string()]);
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.terminal_id.as_str()),
            ("open", "new-2")
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Note: the top-of-loop old-pane check aborts BEFORE the next 3-minute
    /// proof starts — the pane spawned after the user closed the old pane is
    /// never awaited.
    #[tokio::test]
    async fn an_old_pane_closed_during_a_retry_spawn_aborts_before_the_next_proof() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(
            &store,
            vec![LivenessVerdict::Died(Some(127)), LivenessVerdict::Alive],
        );
        fx.close_old_in_retry_spawn = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::OldPaneClosed { attempts: 2 });
        assert_eq!(
            fx.awaited,
            vec!["new-1".to_string()],
            "new-2 is never proven"
        );
        assert!(fx.closed().contains(&"new-2".to_string()));
        assert_eq!(store.get(SID).unwrap().state, "closed");
    }

    /// The user closes the old pane while the LAST retry spawns, and that
    /// spawn fails: no pause follows, so only the check after the retry loop
    /// sees it. The session ends `explicit` (as the user asked), not with the
    /// dead pane's restorable `pty-exit`, and the outcome is an old-pane close,
    /// not a death.
    #[tokio::test]
    async fn an_old_pane_closed_during_a_failing_last_retry_spawn_is_honoured() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127))]);
        fx.exit_close = true;
        // First spawn succeeds (no error), the second (the last retry) fails.
        fx.spawn_errors = VecDeque::from(vec![None, Some("spawn failed".to_string())]);
        fx.close_old_in_failing_retry_spawn = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), 2).await;
        assert_eq!(out, RespawnOutcome::OldPaneClosed { attempts: 2 });
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.close_reason.as_deref()),
            ("closed", Some("explicit")),
            "the user's close stands, never a restorable pty-exit"
        );
        assert_eq!(
            closes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the row is closed exactly once"
        );
        assert_eq!(
            fx.closed(),
            vec!["new-1".to_string()],
            "the dead pane is closed"
        );
        assert_eq!(store.held_session_count(), 0);
    }

    /// The user closes BOTH the old pane and the dead pane being retired while
    /// one retry spawns: the old-pane close wins (the migration is abandoned,
    /// `OldPaneClosed`, which the migration reports as a refusal), not the
    /// retired pane's `ClosedByUser` (a failure toast that keeps the cap slot).
    #[tokio::test]
    async fn an_old_pane_close_wins_over_a_retired_pane_close_in_the_same_retry_spawn() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(
            &store,
            vec![LivenessVerdict::Died(Some(127)), LivenessVerdict::Alive],
        );
        fx.close_old_in_retry_spawn = true;
        fx.user_close_prev_in_spawn = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::OldPaneClosed { attempts: 2 });
        assert_eq!(
            fx.awaited,
            vec!["new-1".to_string()],
            "new-2 is never proven"
        );
        assert!(fx.closed().contains(&"new-2".to_string()));
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.close_reason.as_deref()),
            ("closed", Some("explicit"))
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(store.held_session_count(), 0);
    }

    /// Note: the old-pane check after the retry PAUSE — no retry is spawned
    /// once the user closed the old pane.
    #[tokio::test]
    async fn an_old_pane_closed_during_the_retry_pause_spawns_no_retry() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127)); 3]);
        fx.close_old_in_pause = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::OldPaneClosed { attempts: 1 });
        assert_eq!(
            fx.spawned.len(),
            1,
            "no retry spawned after the old pane's close"
        );
        assert_eq!(store.get(SID).unwrap().state, "closed");
    }

    /// Note: the `Some(_) => Gone` arm — the old pane's CLI EXITED (a held
    /// pty-exit, the pane still listed) — nothing is restored onto it.
    #[tokio::test]
    async fn an_old_pane_whose_cli_exited_is_never_restored_onto() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127)); 3]);
        fx.old_exits_in_spawn = true;
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert!(
            matches!(out, RespawnOutcome::Died { attempts: 3, .. }),
            "{out:?}"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(row.state, "closed", "not restored onto the exited old CLI");
        assert_ne!(row.terminal_id, "old");
    }

    /// Note: a user close of a pane the respawn already RETIRED (its exit had
    /// been taken, so no supersede mark absorbs it) is read session-wide and
    /// ends the respawn — not lost while the retry pane runs.
    #[tokio::test]
    async fn a_user_close_of_a_retired_pane_ends_the_respawn() {
        let (_d, store, closes) = observed_store();
        let mut fx = Fake::new(
            &store,
            vec![LivenessVerdict::Died(Some(127)), LivenessVerdict::Alive],
        );
        fx.exit_close = true;
        fx.user_close_retired_while_proving = true;
        let out = confirm_respawn(&mut fx, &store, None, MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::ClosedByUser { attempts: 2 });
        assert!(fx.closed().contains(&"new-2".to_string()));
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.close_reason.as_deref()),
            ("closed", Some("explicit"))
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Note: the take and the release of the current pane's close are ONE
    /// store operation. A close of the current pane is injected at the START
    /// of the release (the store's test hook): taken and released in one lock
    /// it is APPLIED; with a separate take before the release it would land in
    /// between, be held, come back with the rest and be dropped — leaving the
    /// row open on a pane that exited.
    #[test]
    fn take_and_release_is_one_store_operation() {
        let (_d, store) = fresh_store();
        store.record_open(record("new-1", "/dst"));
        store.hold_session_closes(SID);
        store.record_close_checked(SID, Some("x"), "explicit");
        store.set_release_hook(|s| {
            s.record_close_checked(SID, Some("new-1"), "pty-exit");
        });
        let applied = finish_replaying(&store, SID, Some("new-1"));
        assert_eq!(
            applied.map(|c| c.terminal_id),
            Some("new-1".to_string()),
            "the close that landed as the release began is applied, not dropped"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.close_reason.as_deref()),
            ("closed", Some("pty-exit"))
        );
        assert_eq!(store.held_session_count(), 0);
    }

    // ---- round 5 -----------------------------------------------------------

    /// Finding 1: the user dismisses a STALE tab (a dead pane still carrying
    /// this session id, owning no open row) while the resumed pane is being
    /// proven. That close is filed under the session, but it names a terminal
    /// this respawn never spawned: it is not the user's answer, and the
    /// healthy resumed pane keeps the session.
    #[tokio::test]
    async fn a_close_of_a_pane_the_respawn_never_spawned_does_not_end_it() {
        for old in [None, Some(record("old", "/src"))] {
            let (_d, store, closes) = observed_store();
            let mut fx = Fake::new(&store, vec![LivenessVerdict::Alive]);
            fx.user_close_stale_while_proving = true;
            let out = confirm_respawn(&mut fx, &store, old.as_ref(), MAX_RESPAWN_ATTEMPTS).await;
            assert_eq!(
                out,
                RespawnOutcome::Alive {
                    terminal_id: "new-1".into(),
                    attempts: 1
                },
                "old = {:?}",
                old.as_ref().map(|o| &o.terminal_id)
            );
            assert!(
                matches!(fx.exit_close_outcomes[0], CloseOutcome::HeldInFlight { .. }),
                "fixture: the stale close is filed under the session"
            );
            assert!(!fx.closed().contains(&"new-1".to_string()));
            let row = store.get(SID).unwrap();
            assert_eq!(
                (row.state.as_str(), row.terminal_id.as_str()),
                ("open", "new-1")
            );
            assert_eq!(
                closes.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "no coord Closed, nonce kept"
            );
            assert_eq!(store.held_session_count(), 0);
        }
    }

    /// Finding 1: the same stale close while a DEAD pane waits for its retry
    /// spawns the retry — the stale close stops nothing.
    #[tokio::test]
    async fn a_stale_tab_close_does_not_stop_a_retry() {
        let (_d, store, closes) = observed_store();
        let mut fx = Fake::new(
            &store,
            vec![LivenessVerdict::Died(Some(127)), LivenessVerdict::Alive],
        );
        fx.exit_close = true;
        fx.user_close_stale_while_proving = true;
        let out = confirm_respawn(&mut fx, &store, None, MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Alive {
                terminal_id: "new-2".into(),
                attempts: 2
            }
        );
        assert_eq!(store.get(SID).unwrap().state, "open");
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Finding 2: the old pane is alive but no longer HOSTS a CLI (a restored
    /// pane is a shell that `claude --resume` was typed into; the CLI exited,
    /// the shell lives). An unconfirmed migration must not roll the session
    /// back onto a bare shell: the new pane keeps the row, and the old pane is
    /// marked superseded so its later close ends nothing.
    #[tokio::test]
    async fn an_unconfirmed_migration_whose_old_pane_hosts_no_cli_keeps_the_new_pane() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Unconfirmed]);
        fx.panes.no_claude.lock().unwrap().push("old".into());
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Unconfirmed {
                terminal_id: "new-1".into()
            }
        );
        assert!(
            !fx.closed().contains(&"new-1".to_string()),
            "the running new CLI is not killed"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(
            (
                row.state.as_str(),
                row.terminal_id.as_str(),
                row.config_dir.as_deref()
            ),
            ("open", "new-1", Some("/dst"))
        );
        assert!(
            superseded(&store, "old"),
            "the old shell's later close ends nothing"
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(store.get(SID).unwrap().state, "open");
        assert_eq!(
            *fx.panes.moved.lock().unwrap(),
            [("old".into(), "new-1".into())]
        );
    }

    // ---- round 6 -----------------------------------------------------------

    /// A process snapshot that could not be taken (under load) is UNKNOWN, not
    /// "the old pane has no CLI": the unconfirmed migration still rolls back
    /// onto the old pane, whose child runs, so the old CLI is never stranded
    /// row-less beside the unpainted pane.
    #[tokio::test]
    async fn an_unreadable_old_pane_subtree_still_rolls_back_onto_it() {
        let (_d, store, closes) = observed_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Unconfirmed]);
        fx.panes.unreadable.lock().unwrap().push("old".into());
        let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::UnconfirmedRolledBack {
                terminal_id: "new-1".into()
            }
        );
        assert_eq!(fx.closed(), vec!["new-1".to_string()]);
        let row = store.get(SID).unwrap();
        assert_eq!(
            (
                row.state.as_str(),
                row.terminal_id.as_str(),
                row.config_dir.as_deref()
            ),
            ("open", "old", Some("/src"))
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            superseded(&store, "new-1"),
            "the unproven pane's close ends nothing"
        );
    }

    // ---- round 7 -----------------------------------------------------------

    /// The NEW pane exits while the old-pane probe awaits (its pty-exit close
    /// is held then), and the probe reads the old pane as a bare shell. The
    /// pane is judged again after the probe: it is DEAD, so it is retried —
    /// not kept as "unconfirmed" with its held exit-close replayed.
    #[tokio::test]
    async fn a_new_pane_exiting_during_the_old_pane_probe_is_retried() {
        let (dir, store) = fresh_store();
        let store: &'static SessionLifecycleStore = Box::leak(Box::new(store));
        let old = record("old", "/src");
        let mut fx = Fake::new(
            store,
            vec![LivenessVerdict::Unconfirmed, LivenessVerdict::Alive],
        );
        fx.panes.no_claude.lock().unwrap().push("old".into());
        *fx.panes.on_probe.lock().unwrap() = Some(Box::new(move || {
            let o = store.record_close_checked(SID, Some("new-1"), "pty-exit");
            assert!(
                matches!(o, CloseOutcome::HeldInFlight { .. }),
                "fixture: held, {o:?}"
            );
        }));
        let out = confirm_respawn(&mut fx, store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Alive {
                terminal_id: "new-2".into(),
                attempts: 2
            },
            "the dead pane is retried, never reported kept"
        );
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.terminal_id.as_str()),
            ("open", "new-2")
        );
        assert_eq!(store.held_session_count(), 0);
        drop(dir);
    }

    // ---- plan 2026-11-10-migration-holds-for-missing-claude-cli -----------

    /// A probe for the migration's CLI hold: scripted looks (the last
    /// repeats); on look number `close_old_at`, the USER closes the old pane.
    struct HoldProbe<'s> {
        store: &'s SessionLifecycleStore,
        looks: VecDeque<crate::terminal::cli_availability::Look>,
        close_old_at: Option<usize>,
        calls: usize,
    }

    impl crate::terminal::cli_availability::CliProbe for HoldProbe<'_> {
        async fn look(&mut self) -> crate::terminal::cli_availability::Look {
            use crate::terminal::cli_availability::{LastSeen, Look};
            self.calls += 1;
            if self.close_old_at == Some(self.calls) {
                let o = self
                    .store
                    .record_close_checked(SID, Some("old"), "explicit");
                assert!(
                    matches!(o, CloseOutcome::HeldInFlight { .. }),
                    "fixture: {o:?}"
                );
            }
            if self.looks.len() > 1 {
                self.looks.pop_front().unwrap()
            } else {
                self.looks
                    .front()
                    .cloned()
                    .unwrap_or(Look::Unlaunchable(LastSeen::Absent))
            }
        }
    }

    /// The migration's `spawn_next` shape — `launch_with_hold` with the OLD
    /// pane's held close or absence as `abort` — over the scripted probe;
    /// liveness and panes from the [`Fake`].
    struct Holding<'a, 'b> {
        fx: &'b mut Fake<'a>,
        hold: crate::terminal::cli_availability::CliHold,
        probe: HoldProbe<'a>,
        spawned: Arc<std::sync::Mutex<Vec<String>>>,
        announced: Vec<crate::terminal::cli_availability::LastSeen>,
        /// The `spawned` list `confirm_respawn` passed to each `spawn_next`.
        seen_spawned: Vec<Vec<String>>,
        /// When set, the OLD pane vanishes on its own (no close) while the
        /// first pane is being proven.
        old_vanishes_in_first_proof: bool,
    }

    impl<'a, 'b> Holding<'a, 'b> {
        fn new(
            fx: &'b mut Fake<'a>,
            looks: Vec<crate::terminal::cli_availability::Look>,
            close_old_at: Option<usize>,
        ) -> Self {
            let store = fx.store;
            Self {
                fx,
                hold: crate::terminal::cli_availability::CliHold::new(
                    Duration::from_secs(30),
                    Duration::from_secs(1),
                ),
                probe: HoldProbe {
                    store,
                    looks: looks.into(),
                    close_old_at,
                    calls: 0,
                },
                spawned: Arc::default(),
                announced: Vec::new(),
                seen_spawned: Vec::new(),
                old_vanishes_in_first_proof: false,
            }
        }
    }

    impl RespawnEffects for Holding<'_, '_> {
        fn claude_session_id(&self) -> &str {
            SID
        }
        async fn spawn_next(&mut self, spawned: &[String]) -> Result<SpawnedPane, SpawnNextError> {
            let store = self.fx.store;
            let panes = self.fx.panes.clone();
            self.seen_spawned.push(spawned.to_vec());
            let close_hold_spawned = spawned.to_vec();
            let spawned = Arc::clone(&self.spawned);
            let announced = &mut self.announced;
            // The migration's own abort (review r6 A3: the production rule,
            // not a copy), over the close hold's list; the fixture's pane
            // table stands in for the terminal manager's liveness.
            let mut abort = || {
                crate::terminal::account_migration::hold_aborts_for(
                    store,
                    SID,
                    "old",
                    panes.alive("old"),
                    &close_hold_spawned,
                )
            };
            crate::terminal::cli_availability::launch_with_hold(
                &mut self.hold,
                &mut self.probe,
                &mut |seen| announced.push(seen),
                &mut abort,
                move |_bin| {
                    let mut s = spawned.lock().unwrap();
                    let id = format!("new-{}", s.len() + 1);
                    store.record_open(record(&id, "/dst"));
                    s.push(id.clone());
                    std::future::ready(Ok(SpawnedPane::bare(id)))
                },
            )
            .await
        }
        async fn await_liveness(&mut self, t: &str) -> LivenessVerdict {
            let v = self.fx.await_liveness(t).await;
            if self.old_vanishes_in_first_proof && t == "new-1" {
                self.fx.panes.gone.lock().unwrap().push("old".into());
            }
            v
        }
        async fn pause_before_retry(&mut self, _r: usize) {}
        fn panes(&self) -> Arc<dyn PaneOps> {
            self.fx.panes()
        }
    }

    /// Review A1: the old pane going away ON ITS OWN after the first spawn
    /// does not abort a retry's hold — the respawn is the session's only
    /// rescue, so the next retry still spawns and can prove alive.
    #[tokio::test(start_paused = true)]
    async fn a_retry_still_spawns_after_the_old_pane_vanishes_on_its_own() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(
            &store,
            vec![LivenessVerdict::Died(Some(127)), LivenessVerdict::Alive],
        );
        let mut h = Holding::new(&mut fx, vec![cli_hit()], None);
        h.old_vanishes_in_first_proof = true;
        let out = confirm_respawn(&mut h, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Alive {
                terminal_id: "new-2".into(),
                attempts: 2
            }
        );
        assert_eq!(*h.spawned.lock().unwrap(), vec!["new-1", "new-2"]);
        // Review r5 A8: the hold reads the close hold's own spawned list — empty
        // for the first spawn, every pane spawned so far for a retry.
        assert_eq!(
            h.seen_spawned,
            vec![Vec::<String>::new(), vec!["new-1".to_string()]]
        );
        assert_eq!(store.get(SID).unwrap().terminal_id, "new-2");
    }

    /// Review r3 A9: the user closing the old pane while a RETRY holds for the
    /// CLI ends the migration as the user asked, and that retry — which never
    /// spawned — is not counted as an attempt.
    #[tokio::test(start_paused = true)]
    async fn a_user_close_during_a_retrys_hold_is_not_counted_as_an_attempt() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Died(Some(127))]);
        // Look 1 (first spawn) hits; look 2 (the retry) sees the user close
        // the old pane and misses, so the next tick aborts the hold.
        let mut h = Holding::new(&mut fx, vec![cli_hit(), cli_miss()], Some(2));
        let out = confirm_respawn(&mut h, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::OldPaneClosed { attempts: 1 });
        assert_eq!(*h.spawned.lock().unwrap(), vec!["new-1"]);
        assert_eq!(
            store.get(SID).unwrap().state,
            "closed",
            "closed as the user asked"
        );
    }

    /// The same rule's other half: before ANY pane exists, an old pane gone
    /// on its own ends the hold — nothing moved, nothing is left to migrate.
    #[test]
    fn the_hold_abort_rule() {
        use crate::terminal::cli_availability::old_pane_aborts_hold;
        assert!(old_pane_aborts_hold(true, true, true));
        assert!(
            old_pane_aborts_hold(true, true, false),
            "a user close always ends it"
        );
        assert!(
            old_pane_aborts_hold(false, true, true),
            "gone before the first spawn"
        );
        assert!(
            !old_pane_aborts_hold(false, true, false),
            "gone on a retry: keep going"
        );
        assert!(!old_pane_aborts_hold(false, false, true));
        assert!(!old_pane_aborts_hold(false, false, false));
    }

    fn cli_hit() -> crate::terminal::cli_availability::Look {
        crate::terminal::cli_availability::Look::Launchable("/opt/claude".into())
    }

    fn cli_miss() -> crate::terminal::cli_availability::Look {
        crate::terminal::cli_availability::Look::Unlaunchable(
            crate::terminal::cli_availability::LastSeen::Absent,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_migration_that_holds_for_the_cli_then_proves_alive() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![LivenessVerdict::Alive]);
        let mut h = Holding::new(&mut fx, vec![cli_miss(), cli_miss(), cli_hit()], None);
        let out = confirm_respawn(&mut h, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(
            out,
            RespawnOutcome::Alive {
                terminal_id: "new-1".into(),
                attempts: 1
            }
        );
        assert_eq!(
            h.announced,
            vec![crate::terminal::cli_availability::LastSeen::Absent],
            "held once"
        );
        assert_eq!(
            fx.closed(),
            vec!["old".to_string()],
            "the old pane closes only now"
        );
        assert_eq!(store.get(SID).unwrap().terminal_id, "new-1");
        assert_eq!(store.held_session_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_hold_ceiling_ends_cli_unavailable_with_the_old_pane_open_and_the_row_on_it() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![]);
        let mut h = Holding::new(&mut fx, vec![cli_miss()], None);
        let out = tokio::time::timeout(
            Duration::from_secs(120),
            confirm_respawn(&mut h, &store, Some(&old), MAX_RESPAWN_ATTEMPTS),
        )
        .await
        .expect("the hold must end at its 30 s ceiling");
        assert_eq!(
            out,
            RespawnOutcome::NotSpawned(FirstSpawnError::CliUnavailable(
                crate::terminal::cli_availability::CliUnavailable {
                    waited: Duration::from_secs(30),
                    last_seen: crate::terminal::cli_availability::LastSeen::Absent,
                }
            ))
        );
        assert!(h.spawned.lock().unwrap().is_empty(), "no pane spawned");
        assert!(fx.closed().is_empty(), "the old pane stays open");
        let row = store.get(SID).unwrap();
        assert_eq!(
            (row.state.as_str(), row.terminal_id.as_str()),
            ("open", "old")
        );
        assert_eq!(store.held_session_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_user_closing_the_old_pane_mid_hold_spawns_nothing_and_closes_the_session() {
        let (_d, store) = fresh_store();
        let old = record("old", "/src");
        let mut fx = Fake::new(&store, vec![]);
        let mut h = Holding::new(&mut fx, vec![cli_miss()], Some(2));
        let out = confirm_respawn(&mut h, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
        assert_eq!(out, RespawnOutcome::OldPaneClosed { attempts: 0 });
        assert_eq!(
            h.probe.calls, 2,
            "the close is seen on the next tick, not at the ceiling"
        );
        assert!(h.spawned.lock().unwrap().is_empty(), "no pane spawned");
        assert_eq!(
            store.get(SID).unwrap().state,
            "closed",
            "the user's close is applied"
        );
        assert_eq!(store.held_session_count(), 0);
    }

    /// D4, per shape: `all_launch_failures` on a respawn whose every attempt
    /// died (literal per row).
    #[tokio::test]
    async fn every_died_shape_reports_whether_any_attempt_launched() {
        struct Row {
            name: &'static str,
            carried_settings: bool,
            started: Vec<usize>,
            stamp_in_grace: Vec<usize>,
            verdicts: Vec<LivenessVerdict>,
            spawn_errors: Vec<Option<String>>,
            want: bool,
        }
        let died3 = || vec![LivenessVerdict::Died(Some(1)); 3];
        let rows = vec![
            Row {
                name: "stub death: exit 1, no stamp, --settings present",
                carried_settings: true,
                started: vec![],
                stamp_in_grace: vec![],
                verdicts: died3(),
                spawn_errors: vec![],
                want: true,
            },
            Row {
                name: "a launch-failure death, then every retry a spawn error",
                carried_settings: true,
                started: vec![],
                stamp_in_grace: vec![],
                verdicts: vec![LivenessVerdict::Died(Some(1))],
                spawn_errors: vec![None, Some("exec failed".into()), Some("exec failed".into())],
                want: true,
            },
            Row {
                name: "mixed: the second pane's CLI started",
                carried_settings: true,
                started: vec![2],
                stamp_in_grace: vec![],
                verdicts: died3(),
                spawn_errors: vec![],
                want: false,
            },
            Row {
                name: "every pane died after a SessionStart stamp",
                carried_settings: true,
                started: vec![1, 2, 3],
                stamp_in_grace: vec![],
                verdicts: died3(),
                spawn_errors: vec![],
                want: false,
            },
            Row {
                name: "each pane's SessionStart stamp lands during the grace",
                carried_settings: true,
                started: vec![],
                stamp_in_grace: vec![1, 2, 3],
                verdicts: died3(),
                spawn_errors: vec![],
                want: false,
            },
            Row {
                name: "empty settings args: hook delivery unknown",
                carried_settings: false,
                started: vec![],
                stamp_in_grace: vec![],
                verdicts: died3(),
                spawn_errors: vec![],
                want: false,
            },
        ];
        for row in rows {
            let (_d, store) = fresh_store();
            let old = record("old", "/src");
            let mut fx = Fake::new(&store, row.verdicts);
            fx.carried_settings = row.carried_settings;
            fx.started = row.started;
            fx.stamp_in_grace = row.stamp_in_grace;
            fx.spawn_errors = row.spawn_errors.into();
            let out = confirm_respawn(&mut fx, &store, Some(&old), MAX_RESPAWN_ATTEMPTS).await;
            let RespawnOutcome::Died {
                all_launch_failures,
                attempts: 3,
                ..
            } = out
            else {
                panic!("{}: expected Died after 3 attempts, got {out:?}", row.name);
            };
            assert_eq!(all_launch_failures, row.want, "{}", row.name);
        }
    }
}
