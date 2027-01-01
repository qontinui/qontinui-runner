//! `resume_same_id` on the PTY lane: respawn a crashed session in place.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::info;

use super::take_slot;
use crate::session::session_lifecycle_store::TerminalSessionRecord;

/// Most automatic crash resumes one session gets within [`RESUME_WINDOW`].
/// Its own budget: the account migration's `MIGRATION_CAP` counts quota hops,
/// and a crash loop must neither spend those nor be allowed more because of
/// them.
pub(super) const RESUME_CAP: usize = 3;
/// The rolling window [`RESUME_CAP`] counts over.
pub(super) const RESUME_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

static RESUME_HISTORY: Mutex<Option<HashMap<String, Vec<Instant>>>> = Mutex::new(None);

/// Claim a crash-resume slot for session `claude_session_id`; `false` when
/// its [`RESUME_CAP`] is spent.
pub(super) fn take_resume_slot(claude_session_id: &str, now: Instant) -> bool {
    take_slot(
        &RESUME_HISTORY,
        claude_session_id,
        now,
        RESUME_CAP,
        RESUME_WINDOW,
    )
    .is_some()
}

/// Whether [`resume_in_place`] can relaunch `record`'s session at all. Its
/// mechanism, `account_migration::spawn_resumed_pane`, launches the CLAUDE
/// binary with Claude's resume flags and pins `CLAUDE_CONFIG_DIR` — it cannot
/// drive another profile, so a record of any other provider is refused here
/// (and the failure stays active with its manual actions) rather than being
/// relaunched as `claude --resume <another CLI's id>`. The record must also
/// carry an account and a working dir, and an id that is safe on a command
/// line ([`qontinui_runner_lib::cli_profile::is_valid_session_id`]).
pub(super) fn resume_in_place_supported(record: &TerminalSessionRecord) -> Result<(), String> {
    if record.provider != qontinui_runner_lib::cli_profile::claude::ID {
        return Err(format!(
            "in-place resume launches the Claude CLI and cannot resume a {} session",
            record.provider
        ));
    }
    if !qontinui_runner_lib::cli_profile::is_valid_session_id(&record.claude_session_id) {
        return Err("the session id is not safe to put on a command line".into());
    }
    if record.config_dir.is_none() {
        return Err("the session's account is unknown".into());
    }
    if record.working_dir.is_none() {
        return Err("the session has no working dir".into());
    }
    Ok(())
}

/// Why a finished session is not brought back after a crash.
pub(super) const SESSION_HAD_FINISHED: &str = "the session had finished";

/// Why a crash resume that waited must not spawn after all: the operator
/// closed the session, it had finished its work, or it already runs in another
/// pane. `None` when its row
/// still describes the pane that died (open on it, or closed by its death).
///
/// `dead_pane_listed`: the dead pane is still in the terminal manager. An
/// exited pane stays listed until something closes it, so its absence IS a
/// close of its tab — and the only trace one leaves, because the row was
/// already closed (`pty-exit`) and a second close does not change its reason.
pub(super) fn resume_overtaken(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    record: &TerminalSessionRecord,
    dead_pane_listed: bool,
) -> Option<&'static str> {
    if !dead_pane_listed {
        return Some("its pane was closed");
    }
    let Some(row) = store.get(&record.claude_session_id) else {
        return Some("the session's record is gone");
    };
    // Nobody waits for a finished session, and its tab was about to be closed.
    // Every other mover leaves it alone too.
    if row.finished_at.is_some() {
        return Some(SESSION_HAD_FINISHED);
    }
    if row.state == "open" {
        return (row.terminal_id != record.terminal_id)
            .then_some("the session already runs in another pane");
    }
    (row.close_reason.as_deref()
        == Some(crate::session::session_lifecycle_store::CLOSE_REASON_EXPLICIT))
    .then_some("the operator closed the session")
}

/// Longest a crash resume waits for its turn (a loaded machine, a pace slot,
/// another mover of the session) before it is declined. Twice the unattended
/// gate's own hold deadline: the gate releases a loaded spawn after one.
const RESUME_WAIT_DEADLINE: Duration =
    Duration::from_secs(2 * crate::unattended_spawn_gate::UNATTENDED_HOLD_DEADLINE.as_secs());
/// How often a crash resume looks again while another mover holds its session.
const RESUME_WAIT_RECHECK: Duration = Duration::from_secs(5);

/// Respawn an exited PTY session with `--resume <id>` on the account it ran
/// under, by the rules every other mover of a session follows (the resume
/// door, the cross-machine respawn): coord's drain is asked first, the session
/// is claimed in the ONE in-flight registry, the unattended spawn gate paces
/// the PTY — a burst of dying panes must not come back as a burst — and the
/// new pane is PROVEN alive before the dead one is retired. [`super::plan_for`] has
/// already checked [`resume_in_place_supported`] and the resume cap.
///
/// It WAITS for its turn, because no later tick would retry it, but holds
/// nothing while it does: each pass reads the drain, then asks the gate once,
/// so a drain that arms during the wait stops it, and the session is claimed
/// only when the PTY may open, so the resume door is not refused meanwhile.
pub(super) async fn resume_in_place(record: &TerminalSessionRecord) -> Result<String, String> {
    use crate::terminal::respawn_liveness::RespawnOutcome;
    use tauri::Manager;

    resume_in_place_supported(record)?;
    let id = record.claude_session_id.as_str();
    crate::claude_cli_spawn::await_cli_update_quiescent().await;
    let work_key = format!("crash-resume:{id}");
    crate::session::resume_door::nothing_to_resume(
        record.config_dir.as_deref().unwrap_or_default(),
        record.working_dir.as_deref().unwrap_or_default(),
        id,
    )
    .map_or(Ok(()), Err)?;
    let app = crate::tauri_app_handle::current().ok_or("no app handle")?;
    let terminal_manager = app
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .ok_or("TerminalManager not managed")?
        .inner()
        .clone();
    let session_registry = app
        .try_state::<Arc<crate::session::SessionRegistry>>()
        .ok_or("SessionRegistry not managed")?
        .inner()
        .clone();
    let store = app
        .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
        .ok_or("SessionLifecycleStore not managed")?
        .inner()
        .clone();
    // A CLI that stays missing is known before the pace slot is taken.
    let first_bin =
        crate::claude_cli_spawn::resolve_resume_claude_bin(&crate::claude_cli_spawn::RETRY_DELAYS)
            .await?;

    let dead_pane_listed = || terminal_manager.get(&record.terminal_id).is_some();
    let give_up_at = tokio::time::Instant::now() + RESUME_WAIT_DEADLINE;
    let (_in_flight, released) = loop {
        if crate::drain::is_draining() {
            return Err("the runner is draining".to_string());
        }
        if let crate::coord_drain_state::DrainGate::Defer { reason, .. } =
            crate::coord_drain_state::drain_gate_for_work(CRASH_RESUME_ORIGIN, &work_key)
        {
            return Err(reason);
        }
        if let Some(why) = resume_overtaken(&store, record, dead_pane_listed()) {
            return Err(why.to_string());
        }
        // Asked before the gate, so a pass that could not claim takes no slot.
        let (waiting_for, wait) = if crate::session::in_flight::is_in_flight(id) {
            (
                "another move of this session".to_string(),
                RESUME_WAIT_RECHECK,
            )
        } else {
            match crate::unattended_spawn_gate::admit_or_defer(
                CRASH_RESUME_ORIGIN,
                "crash resume",
                &work_key,
                crate::unattended_spawn_gate::UNATTENDED_SPAWN_SPACING,
            )
            .await
            {
                Ok(released) => {
                    match crate::session::in_flight::SessionInFlight::claim(id, CRASH_RESUME_HOLDER)
                    {
                        Ok(claim) => break (claim, released),
                        Err(holder) => {
                            released.refund();
                            (holder.to_string(), RESUME_WAIT_RECHECK)
                        }
                    }
                }
                Err(loaded) => (
                    loaded.reason.clone(),
                    Duration::from_millis(loaded.retry_after_ms)
                        .clamp(Duration::from_millis(250), RESUME_WAIT_RECHECK),
                ),
            }
        };
        if tokio::time::Instant::now() + wait > give_up_at {
            return Err(format!("it waited too long for {waiting_for}"));
        }
        tokio::time::sleep(wait).await;
    };
    // The gate may have waited a slot; the operator may have acted meanwhile.
    // The process read also sees a resume typed into a pane no row names yet.
    let overtaken = match resume_overtaken(&store, record, dead_pane_listed()) {
        Some(why) => Some(why.to_string()),
        None => match crate::session::resume_door::live_holder(id).await {
            Ok(None) => None,
            Ok(Some(pid)) => Some(format!(
                "a live process already runs the session (pid {pid})"
            )),
            Err(why) => Some(format!("no live process could be ruled out: {why}")),
        },
    };
    if let Some(why) = overtaken {
        released.refund();
        return Err(why);
    }

    // Run ledger (plan 2026-10-23-session-duration-by-work-type-and-per-device-
    // session-load, Phase 4): the instant before the first attempt's pane
    // exists. Every attempt's pane opens after it, so the stamp below lands on
    // the record the PROVEN attempt opened (it is keyed by that terminal).
    let spawn_since = crate::session::run_record_emitter::spawn_clock_ms();
    let mut effects = CrashResume {
        first_bin: Some(first_bin),
        app,
        terminal_manager: terminal_manager.clone(),
        session_registry,
        store: store.clone(),
        record,
        current: None,
    };
    let outcome = crate::terminal::respawn_liveness::confirm_respawn(
        &mut effects,
        &store,
        None,
        crate::terminal::respawn_liveness::MAX_RESPAWN_ATTEMPTS,
    )
    .await;
    if matches!(outcome, RespawnOutcome::NotSpawned(_)) {
        released.refund();
    }
    let new_terminal_id = resumed_terminal(outcome)?;
    // Run ledger: a crashed session resumed in place. Its closed record
    // re-opens on the new terminal, so this is its next run (`run_seq + 1`).
    crate::session::run_record_emitter::stamp_spawn_facts(
        // `app` moved into the effects; the proven attempt spawned with it.
        &effects.app,
        &new_terminal_id,
        crate::session::run_record_emitter::SpawnFacts::new(
            crate::coord_drain_state::SpawnOrigin::Respawn,
        )
        .spawn_kind("crash_resume"),
        spawn_since,
    );
    // Only now is the dead pane's row the new terminal's for good: a later
    // close naming the dead one answers `TerminalSuperseded`. Marking it at the
    // spawn would swallow an operator's close of its tab during the proof.
    store.mark_terminal_superseded(&record.terminal_id, &new_terminal_id);
    if let Err(e) = terminal_manager.close(&record.terminal_id) {
        store.unmark_terminal_superseded(&record.terminal_id);
        info!(
            terminal_id = %record.terminal_id,
            error = %e,
            "dead pane already gone after the resume"
        );
    }
    Ok(new_terminal_id)
}

/// The terminal a crash resume landed on, or why it did not. A pane that runs
/// without having painted yet KEEPS the session: it is not a failed resume.
fn resumed_terminal(
    outcome: crate::terminal::respawn_liveness::RespawnOutcome,
) -> Result<String, String> {
    use crate::terminal::respawn_liveness::RespawnOutcome;
    match outcome {
        RespawnOutcome::Alive { terminal_id, .. } | RespawnOutcome::Unconfirmed { terminal_id } => {
            Ok(terminal_id)
        }
        RespawnOutcome::NotSpawned(e) => Err(format!("the resume could not be spawned: {e}")),
        RespawnOutcome::Died {
            exit_code,
            attempts,
            retry_spawn_error,
            ..
        } => Err(RespawnOutcome::died_detail(
            exit_code,
            attempts,
            retry_spawn_error.as_deref(),
        )),
        RespawnOutcome::ClosedByUser { .. } | RespawnOutcome::OldPaneClosed { .. } => {
            Err("the operator closed the session".to_string())
        }
        RespawnOutcome::UnconfirmedRolledBack { .. } => {
            Err("the resumed CLI never painted".to_string())
        }
    }
}

/// The label a crash resume holds its session under in the in-flight registry.
const CRASH_RESUME_HOLDER: &str = "crash-resume";
/// A crash resume is the runner's own act, never an operator's.
const CRASH_RESUME_ORIGIN: crate::coord_drain_state::SpawnOrigin =
    crate::coord_drain_state::SpawnOrigin::Respawn;

/// The crash resume's side of
/// [`crate::terminal::respawn_liveness::RespawnEffects`]: one pane resuming
/// `record`'s session on its own account, tile and title.
struct CrashResume<'a> {
    /// The binary resolved before the pace slot was taken, for the first spawn.
    first_bin: Option<String>,
    app: tauri::AppHandle,
    terminal_manager: Arc<crate::terminal::TerminalManager>,
    session_registry: Arc<crate::session::SessionRegistry>,
    store: Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
    record: &'a TerminalSessionRecord,
    /// The pane under proof.
    current: Option<String>,
}

/// The dead pane's tab was closed while `current` was being proven: file the
/// operator's close on `current`, where the respawn's close hold reads it as
/// the user's answer and ends the respawn, closing that pane.
pub(super) fn forward_close_of_dead_pane(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    record: &TerminalSessionRecord,
    current: &str,
) {
    info!(
        terminal_id = %record.terminal_id,
        current,
        "the dead pane was closed while its session was being resumed — the resume is abandoned"
    );
    store.record_close_checked(
        &record.claude_session_id,
        Some(current),
        crate::session::session_lifecycle_store::CLOSE_REASON_EXPLICIT,
    );
}

/// `proof`'s verdict, ended early (`Pending`) once the dead pane is no longer
/// listed. Whichever came first, a dead pane gone by then is an operator's
/// close, and `on_closed` files it.
pub(super) async fn proof_while_dead_pane_listed(
    proof: impl std::future::Future<Output = crate::terminal::respawn_liveness::LivenessVerdict>,
    dead_pane_listed: impl Fn() -> bool,
    poll: Duration,
    on_closed: impl FnOnce(),
) -> crate::terminal::respawn_liveness::LivenessVerdict {
    let dead_pane_closed = async {
        while dead_pane_listed() {
            tokio::time::sleep(poll).await;
        }
    };
    let verdict = tokio::select! {
        verdict = proof => verdict,
        () = dead_pane_closed => crate::terminal::respawn_liveness::LivenessVerdict::Pending,
    };
    if !dead_pane_listed() {
        on_closed();
    }
    verdict
}

impl CrashResume<'_> {
    fn dead_pane_listed(&self) -> bool {
        self.terminal_manager
            .get(&self.record.terminal_id)
            .is_some()
    }
}

impl crate::terminal::respawn_liveness::RespawnEffects for CrashResume<'_> {
    fn claude_session_id(&self) -> &str {
        &self.record.claude_session_id
    }

    async fn spawn_next(
        &mut self,
        _spawned: &[String],
    ) -> Result<
        crate::terminal::respawn_launch::SpawnedPane,
        crate::terminal::respawn_launch::SpawnNextError,
    > {
        use crate::terminal::respawn_launch::SpawnNextError;
        let record = self.record;
        let config_dir = record
            .config_dir
            .as_deref()
            .ok_or_else(|| SpawnNextError::Spawn("the session's account is unknown".into()))?;
        let working_dir = record
            .working_dir
            .as_deref()
            .ok_or_else(|| SpawnNextError::Spawn("the session has no working dir".into()))?;
        // The async pre-steps the synchronous seam requires of every caller:
        // the ABSOLUTE binary, the model the session's own transcript names
        // (`--resume` alone falls back to the account's default), and the
        // tenant whose policy body the system-prompt file carries.
        let claude_bin = match self.first_bin.take() {
            Some(bin) => bin,
            None => crate::claude_cli_spawn::resolve_resume_claude_bin(
                &crate::claude_cli_spawn::RETRY_DELAYS,
            )
            .await
            .map_err(SpawnNextError::Spawn)?,
        };
        let model = crate::terminal::account_migration::sniff_transcript_model(
            crate::terminal::transcript::session_transcript_path(
                std::path::Path::new(config_dir),
                working_dir,
                &record.claude_session_id,
            ),
        )
        .await;
        let policy_tenant =
            crate::mcp::policy_tenant::new_session_policy_tenant(std::path::Path::new(working_dir))
                .await;
        let pane = crate::terminal::account_migration::spawn_resumed_pane(
            &self.app,
            &self.terminal_manager,
            &self.session_registry,
            crate::terminal::account_migration::ResumeSpawn {
                claude_bin,
                claude_session_id: &record.claude_session_id,
                working_dir,
                model,
                config_dir,
                title: record
                    .title
                    .clone()
                    .unwrap_or_else(|| "Resumed session".to_string()),
                page_id: record.page_id.clone(),
                zone_index: record.zone_index,
                // The same session continuing: no new work unit, topic, repo
                // or lineage claim.
                work_unit_slug: None,
                correlation_topic: None,
                intent_repo: None,
                coord_lineage: None,
                // The source already exited, so this is something genuinely
                // new on the box: the resource gate may refuse it.
                resource_override: false,
                // Never a continuation's pane (`super::plan_for` declines those).
                gate_identity: None,
                origin: CRASH_RESUME_ORIGIN,
                policy_tenant,
            },
        )
        .map_err(SpawnNextError::Spawn)?;
        self.current = Some(pane.terminal_id.clone());
        Ok(pane)
    }

    async fn await_liveness(
        &mut self,
        terminal_id: &str,
    ) -> crate::terminal::respawn_liveness::LivenessVerdict {
        let proof = crate::terminal::respawn_liveness::await_resumed_cli(
            &self.terminal_manager,
            terminal_id,
            crate::terminal::respawn_liveness::RESUME_LIVENESS_DEADLINE,
        );
        proof_while_dead_pane_listed(
            proof,
            || self.dead_pane_listed(),
            Duration::from_millis(500),
            || forward_close_of_dead_pane(&self.store, self.record, terminal_id),
        )
        .await
    }

    async fn pause_before_retry(&mut self, retry: usize) {
        tokio::time::sleep(crate::terminal::respawn_liveness::retry_delay(retry)).await;
        if let (Some(current), false) = (&self.current, self.dead_pane_listed()) {
            forward_close_of_dead_pane(&self.store, self.record, current);
        }
    }

    fn panes(&self) -> Arc<dyn crate::terminal::respawn_liveness::PaneOps> {
        Arc::new(crate::terminal::respawn_liveness::ManagerPanes(Arc::clone(
            &self.terminal_manager,
        )))
    }
}
