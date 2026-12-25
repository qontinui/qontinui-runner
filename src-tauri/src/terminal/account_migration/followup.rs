//! The account migration's detached follow-up, run once the resumed pane is
//! up and the old one has been told to close (plan
//! `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`
//! Phases 2 and 2b).
//!
//! One ordering, each step after the one before:
//! 1. **The gate** ([`super::run_after_delta_sync`]): wait, bounded by
//!    [`super::NUDGE_SYNC_WAIT`], for the step-4b delta sync
//!    ([`session_carry::spawn_delta_sync_after_exit`]) to report.
//! 2. **The TAIL rescue** ([`session_carry::tail::rescue_tail`]) — the lines
//!    the old account's `claude` appended after the carry, which on
//!    2026-10-22 included the only record that a background agent had died.
//!    Only when the gate proves the old writer gone
//!    ([`super::SyncGate::writer_proven_gone`]); otherwise the tail is
//!    reported not read.
//! 3. **The continue nudge**, naming the subagents resumable at the
//!    destination after the sync (recomputed, not the carry's list), with
//!    stall recovery. On 2026-10-22 the resumed
//!    CLI wrote no turn for 62 minutes: the nudge gave up after 3 minutes and
//!    nothing followed. Now a give-up captures the pane's screen and logs it,
//!    and either sends ONE `Esc` and retries ONCE (the screen shows the CLI's
//!    limit-wait banner on an account the probe says is NOT exhausted), or
//!    reports the stall — a `session-account-migration-stalled` event and one
//!    best-effort coord finding. Never more than one `Esc` and one retry.
//! 4. **The catch-up**: when the rescued tail holds task notifications or
//!    operator prompts, ONE bounded single-line message through the same idle
//!    watcher, waiting through the nudge's turn rather than standing down on
//!    it — unless `auto_continue_after_migration` is off, or the nudge was
//!    reported stalled, when nothing is typed (the tail is still saved and
//!    reported; a stalled pane is not one to wait 20 minutes on). The wait
//!    also ends at once on a usage-limit stop ([`CATCH_UP_WAIT`]). Then
//!    `session-account-migration-tail` reports the tail.
//! 5. **The rescan**: once the claim is released, the pane is made due for
//!    the usage-limit scanner ([`run_claimed`]), so a limit the destination
//!    hit while the claim refused its hint is acted on.
//!
//! ## The session stays claimed while anything may be typed
//!
//! When the follow-up will type (`auto_continue_after_migration` on), it holds
//! the migration's own in-flight claim ([`super::MigrationInFlight`], handed
//! over by `confirm_migration` with no gap) from before the delta-sync gate
//! until the catch-up has ended ([`spawn_post_migration`]). The catch-up can
//! wait 20 minutes through busy turns: unclaimed, a usage-limit
//! reset-continue (`limit_reset`, whose window is far shorter) or a second
//! migration could type into, or retire, the pane meanwhile, and both
//! prompts would submit at the next idle. Claimed, a reset-continue is
//! refused and re-parks its stop, and a migration, the resume door and the
//! respawn receiver are refused, until the follow-up ends. Every wait here
//! ends when the pane goes away, so a dead pane does not keep the session
//! held.
//!
//! Every screen rule reads the pane's BOTTOM rows only
//! ([`crate::terminal::usage_limit::bottom_rows_text`]): a banner or a spinner
//! quoted higher up the conversation is history, not state. The one `Esc` is
//! sent only after re-reading the screen, and only while the banner still
//! shows and no turn has started (2026-10-23 review fixes 1 and 2). A nudge
//! whose PTY write fails is a stall like a give-up (fix 5).
//!
//! ## The `session-account-migration-tail` event
//!
//! | field | meaning |
//! |---|---|
//! | `transcriptTail` | `rescued` / `empty` / `not-read` / `source-shorter-unknown` / `offset-unknown` |
//! | `transcriptTailLines`, `transcriptTailUnparseable` | counts; `null` when the tail is UNKNOWN (never 0) |
//! | `transcriptTailTruncated` | the read hit its byte bound; `null` when UNKNOWN |
//! | `transcriptTailPath` | where the tail was saved, when it was |
//! | `transcriptTailDelivery` | `none_to_deliver` / `delivered` / `submit_failed` / `gave_up` (the idle watcher stood down without submitting, or the nudge stalled so it was not attempted) / `skipped_auto_continue_off`; `null` when the tail is UNKNOWN |
//! | `transcriptTailDelivered` | `transcriptTailDelivery == "delivered"` |
//!
//! The decisions are pure ([`decide_stall`], [`screen_shows_limit_wait`],
//! [`esc_still_warranted`], [`nudge_step`], [`evidence_line`],
//! [`screen_excerpt`], [`stall_finding_body`], [`catch_up_plan`],
//! [`catch_up_after_nudge`], [`tail_event`]); the rest is wiring.

use serde_json::json;
use tauri::Emitter;
use tracing::{info, warn};

use super::{prompt_when_idle, IdlePromptOutcome, IdleWait, SyncGate};
use crate::terminal::graceful_exit::ScreenText;
use crate::terminal::output_scan::normalize;
use crate::terminal::session_carry::{self, tail::TailRescue, DeltaSyncOutcome, TranscriptCopy};

/// The catch-up waits THROUGH turns (the nudge's, typically) for an idle
/// prompt, so it gets a longer ceiling than the nudge's 3 minutes. It does NOT
/// wait through a usage-limit stop (the `/rate-limit-options` menu, the
/// limit-wait banner): the follow-up holds the session's in-flight claim, so
/// the usage-limit hint that screen fired was refused, and 20 minutes against
/// it would only keep the session on the exhausted account (round-20 review
/// A1). The claim's release then makes the pane due for a rescan
/// ([`run_claimed`]).
const CATCH_UP_WAIT: IdleWait = IdleWait {
    deadline: std::time::Duration::from_secs(20 * 60),
    stand_down_on_busy: false,
    stand_down_on_limit: true,
};

/// How many bottom rows of the pane the give-up log keeps.
const EXCERPT_ROWS: usize = 15;

/// Character bound on the give-up log's screen excerpt.
const EXCERPT_MAX_CHARS: usize = 1500;

/// Character bound on the evidence line the stalled event and finding carry.
const EVIDENCE_MAX_CHARS: usize = 200;

/// Everything the follow-up needs, moved out of `confirm_migration`.
pub(crate) struct PostMigration {
    pub src_config_dir: String,
    pub dst_config_dir: String,
    pub claude_session_id: String,
    pub new_terminal_id: String,
    /// The session's lifecycle record as read AFTER the respawn (it names
    /// `new_terminal_id`), else as re-read under the migration's guard. The
    /// stall finding files under its owner
    /// ([`crate::session::duplicate_hosts::read_session_owner`]: the tenant
    /// the session-info report expects for it), read when the stall is
    /// reported — never the pin read now.
    pub owner_record: crate::session::session_lifecycle_store::TerminalSessionRecord,
    /// The carry's record: where the tail rescue reads and writes, and the
    /// offset it starts at.
    pub carried: TranscriptCopy,
    /// `auto_continue_after_migration`: whether to type the continue nudge.
    /// Its text is built after the delta-sync gate, naming the subagents
    /// resumable at the destination then ([`super::nudge_text_after_sync`]).
    pub auto_continue: bool,
}

/// Run the follow-up detached, gated on the step-4b delta sync's report
/// (`sync_done`; `None` when no sync runs). Best-effort throughout: nothing
/// here reaches the migration's own result.
///
/// `claim` is the migration's in-flight claim, handed over when the follow-up
/// will type (see the module doc): held for the whole follow-up, released when
/// it ends — or with the task, if it is cancelled.
pub(crate) fn spawn_post_migration(
    p: PostMigration,
    sync_done: Option<tokio::sync::oneshot::Receiver<DeltaSyncOutcome>>,
    claim: Option<super::MigrationInFlight>,
) {
    let terminal_id = p.new_terminal_id.clone();
    tauri::async_runtime::spawn(run_claimed(
        terminal_id,
        sync_done,
        super::NUDGE_SYNC_WAIT,
        claim,
        move |gate| run(p, gate),
        crate::terminal::usage_limit::mark_due,
    ));
}

/// The follow-up's whole future: `then` gated on the delta sync
/// ([`super::run_after_delta_sync`]), with `claim` held from before the gate
/// until `then` has ended. Free of the app so the hold is testable.
///
/// When a claim was held, `on_release` runs with the pane's terminal id AFTER
/// the claim is dropped — production passes
/// [`crate::terminal::usage_limit::mark_due`]. While the claim was held,
/// `handle_usage_limit_hint` refused every hint on this session, and the grid
/// scanner fires a frozen screen's hint only once: a limit the nudge's or the
/// catch-up's turn hit on the DESTINATION account would otherwise never be
/// acted on (round-20 review A1). Marking the pane due re-scans it on the next
/// tick and clears its debounce stamp (the refused firing had set it), so the
/// next scan re-sends the hint at once, and it finds the session free. That
/// production passes `mark_due` here is pinned by the source-text test
/// `the_follow_up_makes_the_pane_due_once_its_claim_is_released` in
/// `account_migration.rs`. The scanner dispatches
/// that hint itself, with no lock and no claim held here, so this cannot
/// recurse into, or deadlock on, the claim.
async fn run_claimed<D, DF>(
    terminal_id: String,
    sync_done: Option<tokio::sync::oneshot::Receiver<DeltaSyncOutcome>>,
    deadline: std::time::Duration,
    claim: Option<super::MigrationInFlight>,
    then: D,
    on_release: impl FnOnce(&str),
) where
    D: FnOnce(SyncGate) -> DF,
    DF: std::future::Future<Output = ()>,
{
    let held = claim.is_some();
    super::run_after_delta_sync(terminal_id.clone(), sync_done, deadline, then).await;
    // Released FIRST, so the rescan's hint is not refused by this claim.
    drop(claim);
    if held {
        on_release(&terminal_id);
    }
}

async fn run(p: PostMigration, gate: SyncGate) {
    let tail = if gate.writer_proven_gone() {
        rescue_tail(&p).await
    } else {
        info!(
            terminal_id = %p.new_terminal_id,
            session = %p.claude_session_id,
            gate = ?gate,
            "session tail rescue: skipped — the old pane's claude is not proven gone, so its transcript may still be growing"
        );
        None
    };
    let mut nudge_stalled = false;
    if p.auto_continue {
        let carried = p.carried.clone();
        let text = super::nudge_text_after_sync(
            &p.new_terminal_id,
            p.carried.subagents.clone(),
            move || super::resumable_subagents_after_sync(carried),
        )
        .await;
        nudge_stalled = nudge_with_stall_recovery(&p, &text).await == NudgeEnd::Stalled;
    }

    let plan = catch_up_after_nudge(catch_up_plan(tail.as_ref(), p.auto_continue), nudge_stalled);
    let delivery = match plan {
        CatchUpPlan::Unknown => None,
        CatchUpPlan::NoneToDeliver => Some(TailDelivery::NoneToDeliver),
        CatchUpPlan::SkipNudgeStalled => {
            warn!(
                terminal_id = %p.new_terminal_id,
                session = %p.claude_session_id,
                "migration tail catch-up NOT typed — the continue nudge was reported stalled, so the pane is not waited on; the rescued lines are on disk under <sid>/migration-tail/"
            );
            Some(TailDelivery::GaveUp)
        }
        CatchUpPlan::SkipAutoContinueOff => {
            info!(
                terminal_id = %p.new_terminal_id,
                session = %p.claude_session_id,
                "migration tail catch-up NOT typed — auto_continue_after_migration is off; the rescued lines are on disk under <sid>/migration-tail/"
            );
            Some(TailDelivery::SkippedAutoContinueOff)
        }
        CatchUpPlan::Deliver(message) => {
            let outcome = loop {
                let outcome = prompt_when_idle(
                    &p.new_terminal_id,
                    &message,
                    "migration-tail-catch-up",
                    CATCH_UP_WAIT,
                )
                .await;
                if outcome != IdlePromptOutcome::BudgetSpent {
                    break outcome;
                }
            };
            if outcome != IdlePromptOutcome::Submitted {
                warn!(
                    terminal_id = %p.new_terminal_id,
                    session = %p.claude_session_id,
                    outcome = ?outcome,
                    "migration tail catch-up NOT delivered — the rescued lines are still on disk under <sid>/migration-tail/"
                );
            }
            Some(tail_delivery(&outcome))
        }
    };
    emit(
        "session-account-migration-tail",
        tail_event(&p, tail.as_ref(), delivery),
    );
}

/// The tail rescue, off the async workers (disk I/O). `None` when it failed —
/// logged, and reported as not read.
async fn rescue_tail(p: &PostMigration) -> Option<TailRescue> {
    let (src_config_dir, sid, carried) = (
        p.src_config_dir.clone(),
        p.claude_session_id.clone(),
        p.carried.clone(),
    );
    let rescued = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        session_carry::tail::rescue_tail(
            &src_config_dir,
            &sid,
            &carried,
            chrono::Utc::now().timestamp_millis(),
        )
    })
    .await
    .map_err(|e| format!("tail rescue task did not complete: {e}"))
    .and_then(|r| r);
    match rescued {
        Ok(rescue) => Some(rescue),
        Err(e) => {
            warn!(
                session = %p.claude_session_id,
                error = %e,
                "session tail rescue: failed (the migration itself is unaffected)"
            );
            None
        }
    }
}

/// What the follow-up does with a rescued tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CatchUpPlan {
    /// The tail is UNKNOWN (not read, source shorter, no offset): nothing to
    /// decide from.
    Unknown,
    /// Read, and nothing in it the session needs to hear.
    NoneToDeliver,
    /// Something to deliver, but `auto_continue_after_migration` is off: the
    /// runner types nothing into the resumed session (2026-10-23 review fix
    /// 13). The tail is still saved and the event still sent.
    SkipAutoContinueOff,
    /// Something to deliver, but the continue nudge was reported stalled:
    /// nothing is typed, and the session is not held for the catch-up's long
    /// wait on a pane that is stuck ([`catch_up_after_nudge`]). Reported as
    /// [`TailDelivery::GaveUp`].
    SkipNudgeStalled,
    /// Type this ONE message once the pane is idle.
    Deliver(String),
}

/// Pure: the catch-up plan for a tail. `auto_continue` is
/// `auto_continue_after_migration` ([`PostMigration::auto_continue`]).
pub(crate) fn catch_up_plan(tail: Option<&TailRescue>, auto_continue: bool) -> CatchUpPlan {
    match tail {
        None | Some(TailRescue::SourceShorter { .. }) | Some(TailRescue::OffsetUnknown) => {
            CatchUpPlan::Unknown
        }
        Some(t) => match t.message() {
            None => CatchUpPlan::NoneToDeliver,
            Some(_) if !auto_continue => CatchUpPlan::SkipAutoContinueOff,
            Some(message) => CatchUpPlan::Deliver(message),
        },
    }
}

/// Pure: the catch-up plan once the nudge has ended. A stalled nudge turns a
/// `Deliver` into [`CatchUpPlan::SkipNudgeStalled`]: the stall is already
/// reported, the pane sits on a screen the idle watcher would not type into,
/// and waiting [`CATCH_UP_WAIT`] on it would hold the session's in-flight
/// claim — refusing the second migration an exhausted destination needs —
/// for 20 minutes. Every other plan stands.
pub(crate) fn catch_up_after_nudge(plan: CatchUpPlan, nudge_stalled: bool) -> CatchUpPlan {
    match plan {
        CatchUpPlan::Deliver(_) if nudge_stalled => CatchUpPlan::SkipNudgeStalled,
        other => other,
    }
}

/// How the tail's catch-up ended — `transcriptTailDelivery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TailDelivery {
    NoneToDeliver,
    Delivered,
    SubmitFailed,
    /// The idle watcher stood down without submitting (its deadline passed,
    /// or the pane went away), or the catch-up was not attempted because the
    /// continue nudge was reported stalled.
    GaveUp,
    SkippedAutoContinueOff,
}

impl TailDelivery {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NoneToDeliver => "none_to_deliver",
            Self::Delivered => "delivered",
            Self::SubmitFailed => "submit_failed",
            Self::GaveUp => "gave_up",
            Self::SkippedAutoContinueOff => "skipped_auto_continue_off",
        }
    }
}

/// Pure: the delivery an idle-watcher outcome amounts to.
pub(crate) fn tail_delivery(outcome: &IdlePromptOutcome) -> TailDelivery {
    match outcome {
        IdlePromptOutcome::Submitted => TailDelivery::Delivered,
        IdlePromptOutcome::SubmitFailed(_) => TailDelivery::SubmitFailed,
        IdlePromptOutcome::GaveUp { .. }
        | IdlePromptOutcome::BudgetSpent
        | IdlePromptOutcome::TerminalGone
        | IdlePromptOutcome::AlreadyBusy => TailDelivery::GaveUp,
    }
}

/// Pure: the `session-account-migration-tail` payload (fields in the module
/// doc). Counts and `transcriptTailTruncated` are `null` when the tail was not
/// read (writer not proven gone, or a failed read), when the source was
/// shorter than the carry's offset, and when the carry recorded no offset —
/// all UNKNOWN, never zero. `delivery` is `None` exactly then too.
fn tail_event(
    p: &PostMigration,
    tail: Option<&TailRescue>,
    delivery: Option<TailDelivery>,
) -> serde_json::Value {
    let (status, lines, unparseable, truncated, path) = match tail {
        None => ("not-read", None, None, None, None),
        Some(TailRescue::Empty) => ("empty", Some(0), Some(0), Some(false), None),
        Some(TailRescue::SourceShorter { .. }) => {
            ("source-shorter-unknown", None, None, None, None)
        }
        Some(TailRescue::OffsetUnknown) => ("offset-unknown", None, None, None, None),
        Some(TailRescue::Rescued {
            path,
            scan,
            truncated,
            ..
        }) => (
            "rescued",
            Some(scan.lines),
            Some(scan.unparseable),
            Some(*truncated),
            Some(path.display().to_string()),
        ),
    };
    json!({
        "claudeSessionId": p.claude_session_id,
        "newTerminalId": p.new_terminal_id,
        "toConfigDir": p.dst_config_dir,
        "transcriptTail": status,
        "transcriptTailLines": lines,
        "transcriptTailUnparseable": unparseable,
        "transcriptTailTruncated": truncated,
        "transcriptTailPath": path,
        "transcriptTailDelivery": delivery.map(TailDelivery::as_str),
        "transcriptTailDelivered": delivery == Some(TailDelivery::Delivered),
    })
}

// ---- stall recovery -------------------------------------------------------

/// Whether the destination account is exhausted, as a fresh probe says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exhaustion {
    Exhausted,
    NotExhausted,
    /// The probe returned nothing usable for the account.
    Unknown,
}

/// Why the nudge is reported stalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StallReason {
    /// The screen could not be read.
    ScreenUnreadable,
    /// The screen shows something other than the limit-wait banner.
    UnrecognisedScreen,
    /// The limit-wait banner, and the account IS exhausted: the CLI's own
    /// wait is correct, so no `Esc`.
    LimitWaitOnExhaustedAccount,
    /// The limit-wait banner, and the probe could not say: an UNKNOWN never
    /// authorizes cancelling the CLI's wait.
    LimitWaitExhaustionUnknown,
    /// The one `Esc` could not be written.
    EscNotDelivered,
    /// The one retry gave up too.
    RetryGaveUp,
    /// The idle prompt was there, but writing the nudge to the PTY failed
    /// (2026-10-23 review fix 5).
    SubmitFailed,
}

impl StallReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ScreenUnreadable => "screen-unreadable",
            Self::UnrecognisedScreen => "unrecognised-screen",
            Self::LimitWaitOnExhaustedAccount => "limit-wait-on-exhausted-account",
            Self::LimitWaitExhaustionUnknown => "limit-wait-exhaustion-unknown",
            Self::EscNotDelivered => "esc-not-delivered",
            Self::RetryGaveUp => "retry-gave-up",
            Self::SubmitFailed => "submit-failed",
        }
    }
}

/// What follows a nudge give-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StallAction {
    /// Send one `Esc`, wait for idle once more, retry the nudge once.
    EscThenRetry,
    /// Report the stall; nothing more is typed.
    Stalled(StallReason),
}

/// Pure: whether the screen's BOTTOM rows
/// ([`crate::terminal::usage_limit::bottom_rows_text`]) show the CLI's
/// limit-wait banner (`… · continuing automatically at 6pm · esc to cancel`).
/// A banner higher up is history — a dialog or a draft below it is what the
/// CLI is showing now, and an `Esc` would cancel THAT (2026-10-23 review fix
/// 1). A bare `esc to cancel` also labels many ordinary CLI dialogs, so it
/// counts only beside a usage-limit phrase — on the SAME row: a replayed
/// `5-hour limit reached ∙ resets 3am` line sitting above a short dialog that
/// ends `Enter to select · Esc to cancel` is two rows, and is the dialog
/// (round-11 review W3). And when any OTHER bottom row is a numbered choice
/// or dialog chrome ([`DIALOG_CHROME_MARKERS`](qontinui_runner_lib::looping_agent::idle::DIALOG_CHROME_MARKERS)),
/// a dialog is showing beside the banner and the `Esc` would cancel it: not a
/// limit wait.
///
/// Nor is it one while any other bottom row carries an `esc to …` hint: a
/// view that `Esc` would close (`esc to go back`), or a turn under way
/// (`esc to interrupt`) — round-18 review S3.
///
/// Nor is it one unless the IDLE input box is seen, read where the CLI's
/// cursor is ([`row_is_idle_input_at`](crate::terminal::graceful_exit::row_is_idle_input_at)):
/// the cursor row is a `❯` input row, the cursor sits at its input start,
/// nothing but the placeholder follows the marker, and the rows directly
/// above and below it are the box's two rules. An `Esc` could wipe an unsent
/// draft (round-12 review S6), and every way of not seeing that box ends in a
/// reported stall, never a stray `Esc`. The cursor row and the two rules tie
/// the `❯` to the box the operator types in: a `❯` quoted in output, a
/// draft's own last line that is a bare `❯`, or a bash-mode draft under a
/// quoted `❯` all put a `❯` row on screen that is not the input (round-18
/// W1). A typed draft that begins `Try "` reads as the placeholder unless the
/// cursor column is checked (round-18 W2). The single row between two rules
/// rules out a draft's continuation rows (round-17 W1), and a box drawn with no rules or
/// one now reads as not-a-wait too (round 14 admitted those; failing closed
/// costs a reported stall). Where the banner sits does not matter, above the
/// box or under it as a status line, which is unmeasured (round-16 W1). (A
/// banner the CLI wrapped onto two rows reads as not-a-wait as well.)
pub(crate) fn screen_shows_limit_wait(screen: &ScreenText) -> bool {
    use crate::terminal::graceful_exit::{is_box_edge, is_numbered_option, row_is_idle_input_at};
    use qontinui_runner_lib::looping_agent::idle::DIALOG_CHROME_MARKERS;
    let bottom = crate::terminal::usage_limit::bottom_rows_text(&screen_text(screen));
    let rows: Vec<&str> = bottom.lines().collect();
    let Some(banner) = rows.iter().rposition(|row| is_limit_wait_banner(row)) else {
        return false;
    };
    let dialog = rows.iter().enumerate().any(|(i, row)| {
        i != banner && {
            let n = normalize(row);
            is_numbered_option(row)
                || n.contains("esc to ")
                || DIALOG_CHROME_MARKERS.iter().any(|m| n.contains(m))
        }
    });
    if dialog {
        return false;
    }
    let row = usize::from(screen.cursor_row);
    let line = |i: usize| screen.lines.get(i).map(String::as_str);
    let (Some(above), Some(input), Some(below)) =
        (row.checked_sub(1).and_then(line), line(row), line(row + 1))
    else {
        return false;
    };
    is_box_edge(above) && is_box_edge(below) && row_is_idle_input_at(input, screen.cursor_col)
}

/// The screen's rows joined with `\n`, as the text rules read it.
pub(crate) fn screen_text(screen: &ScreenText) -> String {
    screen.lines.join("\n")
}

/// Pure: whether one row is the CLI's limit-wait banner
/// (`… · continuing automatically at 6pm · esc to cancel`). A bare
/// `esc to cancel` also labels many ordinary CLI dialogs, so it counts only
/// beside a usage-limit phrase on the same row.
fn is_limit_wait_banner(row: &str) -> bool {
    let n = normalize(row);
    n.contains("continuing automatically at")
        || (n.contains("esc to cancel")
            && crate::terminal::usage_limit::window_indicates_usage_limit(row).is_some())
}

/// Pure: whether the one `Esc` may be sent on `screen`, re-read IMMEDIATELY
/// before it: the limit wait must still be showing over the idle box
/// (2026-10-23 review fix 2). Between the give-up's read and the `Esc` the
/// probe ran for seconds; the CLI's own wait may have ended and a turn begun,
/// which the `Esc` would interrupt — the turn's `esc to interrupt` hint is
/// one of the rows [`screen_shows_limit_wait`] refuses on. `None`
/// (unreadable) never authorizes it.
pub(crate) fn esc_still_warranted(screen: Option<&ScreenText>) -> bool {
    screen.is_some_and(screen_shows_limit_wait)
}

/// What one nudge attempt's outcome leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NudgeStep {
    /// Delivered, or moot (the session picked itself up, or the pane is gone).
    Done,
    /// The idle watcher gave up: decide between `Esc` + retry and a stall.
    GaveUp { last_refusal: String },
    /// Only the wake budget was in the way: watch again. The pane is not
    /// stalled, so no `Esc` and no report.
    Again,
    /// Report this stall now.
    Stalled(StallReason),
}

/// Pure: the step an idle-watcher outcome leads to. A failed PTY write is a
/// stall like a give-up, never a silent end (2026-10-23 review fix 5).
pub(crate) fn nudge_step(outcome: IdlePromptOutcome) -> NudgeStep {
    match outcome {
        IdlePromptOutcome::Submitted
        | IdlePromptOutcome::AlreadyBusy
        | IdlePromptOutcome::TerminalGone => NudgeStep::Done,
        IdlePromptOutcome::SubmitFailed(_) => NudgeStep::Stalled(StallReason::SubmitFailed),
        IdlePromptOutcome::GaveUp { last_refusal } => NudgeStep::GaveUp { last_refusal },
        IdlePromptOutcome::BudgetSpent => NudgeStep::Again,
    }
}

/// Pure: the give-up decision. `screen` is `None` when it could not be read;
/// `retried` is whether this give-up is the retry's. At most one `Esc` and one
/// retry per migration: a retry's give-up is always a stall.
pub(crate) fn decide_stall(
    screen: Option<&ScreenText>,
    exhaustion: Exhaustion,
    retried: bool,
) -> StallAction {
    if retried {
        return StallAction::Stalled(StallReason::RetryGaveUp);
    }
    let Some(screen) = screen else {
        return StallAction::Stalled(StallReason::ScreenUnreadable);
    };
    if !screen_shows_limit_wait(screen) {
        return StallAction::Stalled(StallReason::UnrecognisedScreen);
    }
    match exhaustion {
        Exhaustion::NotExhausted => StallAction::EscThenRetry,
        Exhaustion::Exhausted => StallAction::Stalled(StallReason::LimitWaitOnExhaustedAccount),
        Exhaustion::Unknown => StallAction::Stalled(StallReason::LimitWaitExhaustionUnknown),
    }
}

/// `s` on one line, bounded to `max` characters.
fn bounded_line(s: &str, max: usize) -> String {
    let line = session_carry::tail::one_line(s);
    if line.chars().count() <= max {
        return line;
    }
    let mut out: String = line.chars().take(max).collect();
    out.push('…');
    out
}

/// Pure: the one screen row that says what the pane is doing — the lowest row
/// showing the limit-wait banner, else the lowest non-blank row.
pub(crate) fn evidence_line(screen: &str) -> String {
    let rows: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    let row = rows
        .iter()
        .rev()
        .find(|row| is_limit_wait_banner(row))
        .or_else(|| rows.last())
        .copied()
        .unwrap_or("");
    bounded_line(row, EVIDENCE_MAX_CHARS)
}

/// Pure: the bottom [`EXCERPT_ROWS`] non-blank rows, joined with ` ⏎ `,
/// bounded to [`EXCERPT_MAX_CHARS`] — the give-up log line's screen capture.
pub(crate) fn screen_excerpt(screen: &str) -> String {
    let rows: Vec<String> = screen
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(session_carry::tail::one_line)
        .collect();
    let bottom = rows
        .get(rows.len().saturating_sub(EXCERPT_ROWS)..)
        .unwrap_or(&[]);
    let joined = bottom.join(" ⏎ ");
    if joined.chars().count() <= EXCERPT_MAX_CHARS {
        return joined;
    }
    // Keep the END: the prompt area and any banner sit at the bottom.
    let skip = joined.chars().count() - EXCERPT_MAX_CHARS;
    format!("…{}", joined.chars().skip(skip).collect::<String>())
}

/// Pure: what happened, in words, for one stall reason — the finding says
/// exactly what the runner did and did not type (2026-10-23 review fix 10).
/// `esc_sent` is whether the one `Esc` was written (it matters for
/// [`StallReason::RetryGaveUp`] only: the `Esc` is withheld when the banner
/// had cleared by the re-read).
fn stall_what_happened(reason: StallReason, esc_sent: bool) -> &'static str {
    match reason {
        StallReason::ScreenUnreadable => {
            "the continue nudge gave up (the resumed CLI never painted an idle prompt) and the \
             pane's screen could not be read, so nothing was decided from it. The runner typed \
             nothing further"
        }
        StallReason::UnrecognisedScreen => {
            "the continue nudge gave up: the resumed CLI never painted an idle prompt, and the \
             screen shows neither that prompt nor the CLI's limit-wait banner. The runner typed \
             nothing further"
        }
        StallReason::LimitWaitOnExhaustedAccount => {
            "the continue nudge gave up: the pane sits in the CLI's limit-wait, and a fresh probe \
             says this account IS exhausted, so the wait is correct and no Esc was sent. The \
             runner typed nothing further"
        }
        StallReason::LimitWaitExhaustionUnknown => {
            "the continue nudge gave up: the pane sits in the CLI's limit-wait, and the probe \
             could not say whether this account is exhausted; an unknown never authorizes \
             cancelling the wait, so no Esc was sent. The runner typed nothing further"
        }
        StallReason::EscNotDelivered => {
            "the continue nudge gave up with the pane in the CLI's limit-wait on an account a \
             fresh probe says is NOT exhausted; the runner attempted ONE Esc to cancel the wait, \
             and writing it failed. Nothing else was typed"
        }
        StallReason::RetryGaveUp if esc_sent => {
            "the continue nudge gave up with the pane in the CLI's limit-wait on an account a \
             fresh probe says is NOT exhausted; the runner sent ONE Esc to cancel the wait and \
             retried the nudge once, and the retry gave up too. Nothing else was typed"
        }
        StallReason::RetryGaveUp => {
            "the continue nudge gave up with the pane in the CLI's limit-wait on an account a \
             fresh probe says is NOT exhausted; by the re-read just before the Esc the banner had \
             cleared (or a turn had started), so none was sent; the runner retried the nudge \
             once, and the retry gave up too. Nothing else was typed"
        }
        StallReason::SubmitFailed => {
            "the resumed CLI painted its idle prompt, but writing the continue nudge to the pane \
             failed. The runner typed nothing further"
        }
    }
}

/// Pure: the stall's coord finding — the shape
/// [`crate::session::duplicate_hosts::post_session_finding`] posts.
pub(crate) fn stall_finding_body(
    claude_session_id: &str,
    terminal_id: &str,
    to_config_dir: &str,
    reason: StallReason,
    screen_line: &str,
    esc_sent: bool,
) -> serde_json::Value {
    json!({
        "title": format!(
            "resumed session {claude_session_id} stalled after an account migration ({})",
            reason.as_str()
        ),
        "body": format!(
            "The runner migrated session {claude_session_id} to {to_config_dir} (pane \
             {terminal_id}), and {} ({}). The pane's screen read: \"{screen_line}\". The session \
             sits on that screen until someone acts on the pane. Reported once per migration by \
             the account migration's follow-up.",
            stall_what_happened(reason, esc_sent),
            reason.as_str()
        ),
        "kind": "investigation",
        "topic": "session-identity",
        "resource_keys": [format!("session:{claude_session_id}")],
    })
}

/// The pane's rendered screen with its cursor — the same `text_snapshot`
/// read the usage-limit watcher scans. `None` when the app or the terminal is
/// gone.
fn pane_screen(terminal_id: &str) -> Option<ScreenText> {
    use tauri::Manager;
    let app = crate::tauri_app_handle::current()?;
    let tm = app.try_state::<std::sync::Arc<crate::terminal::TerminalManager>>()?;
    Some(tm.get(terminal_id)?.grid_screen())
}

/// One `Esc` to the pane.
fn send_esc(terminal_id: &str) -> Result<(), String> {
    use tauri::Manager;
    let app = crate::tauri_app_handle::current().ok_or("no app handle")?;
    let tm = app
        .try_state::<std::sync::Arc<crate::terminal::TerminalManager>>()
        .ok_or("TerminalManager not managed")?;
    let session = tm.get(terminal_id).ok_or("terminal gone")?;
    session.write(
        b"\x1b",
        crate::terminal::session::PtyWriteCaller::AccountMigration,
    )
}

/// A fresh usage probe's verdict on `config_dir`.
async fn probe_exhaustion(config_dir: &str) -> Exhaustion {
    let usage = crate::commands::ai_settings::refresh_account_usage_snapshot().await;
    let probed = usage
        .iter()
        .any(|i| i.config_dir == config_dir && i.error.is_none());
    if !probed {
        Exhaustion::Unknown
    } else if crate::ai_provider::account_known_exhausted(config_dir) {
        Exhaustion::Exhausted
    } else {
        Exhaustion::NotExhausted
    }
}

/// How the continue nudge ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NudgeEnd {
    /// Delivered, or moot (the session picked itself up, or the pane is gone).
    Done,
    /// Reported stalled ([`report_stalled`]).
    Stalled,
}

/// Deliver the nudge; on a give-up, capture and log the screen, then either
/// `Esc` + retry once or report the stall.
async fn nudge_with_stall_recovery(p: &PostMigration, nudge: &str) -> NudgeEnd {
    let mut retried = false;
    let mut esc_sent = false;
    loop {
        let label = if retried {
            "continue-nudge-retry"
        } else {
            "continue-nudge"
        };
        let outcome = prompt_when_idle(&p.new_terminal_id, nudge, label, IdleWait::NUDGE).await;
        let last_refusal = match nudge_step(outcome) {
            NudgeStep::Done => return NudgeEnd::Done,
            NudgeStep::Stalled(reason) => {
                let screen = pane_screen(&p.new_terminal_id);
                report_stalled(p, reason, screen.as_ref(), esc_sent).await;
                return NudgeEnd::Stalled;
            }
            NudgeStep::Again => continue,
            NudgeStep::GaveUp { last_refusal } => last_refusal,
        };
        let screen = pane_screen(&p.new_terminal_id);
        warn!(
            terminal_id = %p.new_terminal_id,
            session = %p.claude_session_id,
            label,
            last_refusal = %last_refusal,
            screen = %screen.as_ref().map_or_else(|| "<unreadable>".to_string(), |s| screen_excerpt(&screen_text(s))),
            "continue nudge gave up — what the resumed pane shows"
        );
        // Probe only when the decision depends on it.
        let exhaustion = if !retried && screen.as_ref().is_some_and(screen_shows_limit_wait) {
            probe_exhaustion(&p.dst_config_dir).await
        } else {
            Exhaustion::Unknown
        };
        match decide_stall(screen.as_ref(), exhaustion, retried) {
            StallAction::EscThenRetry => {
                // The probe took seconds: re-read right before the Esc.
                let fresh = pane_screen(&p.new_terminal_id);
                if esc_still_warranted(fresh.as_ref()) {
                    if let Err(e) = send_esc(&p.new_terminal_id) {
                        warn!(terminal_id = %p.new_terminal_id, error = %e, "continue nudge: the one Esc could not be written");
                        report_stalled(p, StallReason::EscNotDelivered, fresh.as_ref(), false)
                            .await;
                        return NudgeEnd::Stalled;
                    }
                    esc_sent = true;
                    info!(
                        terminal_id = %p.new_terminal_id,
                        session = %p.claude_session_id,
                        account = %p.dst_config_dir,
                        "continue nudge: the pane sits in the CLI's limit-wait on an account the probe says is NOT exhausted — sent one Esc, retrying the nudge once"
                    );
                } else {
                    info!(
                        terminal_id = %p.new_terminal_id,
                        session = %p.claude_session_id,
                        "continue nudge: by the re-read the limit-wait banner had cleared (or a turn started) — no Esc sent, retrying the nudge once"
                    );
                }
                retried = true;
            }
            StallAction::Stalled(reason) => {
                report_stalled(p, reason, screen.as_ref(), esc_sent).await;
                return NudgeEnd::Stalled;
            }
        }
    }
}

/// The stalled event plus one best-effort coord finding through the
/// duplicate-host reporter's door.
async fn report_stalled(
    p: &PostMigration,
    reason: StallReason,
    screen: Option<&ScreenText>,
    esc_sent: bool,
) {
    let line = screen.map_or_else(
        || "<screen unreadable>".to_string(),
        |s| evidence_line(&screen_text(s)),
    );
    warn!(
        terminal_id = %p.new_terminal_id,
        session = %p.claude_session_id,
        reason = reason.as_str(),
        screen_line = %line,
        "account migration: the resumed session is STALLED — the nudge was not delivered; reported"
    );
    emit(
        "session-account-migration-stalled",
        json!({
            "claudeSessionId": p.claude_session_id,
            "terminalId": p.new_terminal_id,
            "toConfigDir": p.dst_config_dir,
            "reason": reason.as_str(),
            "escSent": esc_sent,
            "screenLine": line,
        }),
    );
    crate::session::duplicate_hosts::post_session_finding(
        stall_finding_body(
            &p.claude_session_id,
            &p.new_terminal_id,
            &p.dst_config_dir,
            reason,
            &line,
            esc_sent,
        ),
        p.claude_session_id.clone(),
        Some(p.owner_record.clone()),
        "account migration stall",
    )
    .await;
}

fn emit(event: &str, payload: serde_json::Value) {
    let Some(app) = crate::tauri_app_handle::current() else {
        return;
    };
    if let Err(e) = app.emit(event, payload) {
        warn!(error = %e, event, "failed to emit an account-migration follow-up event");
    }
}

#[cfg(test)]
#[path = "followup_tests.rs"]
mod tests;
