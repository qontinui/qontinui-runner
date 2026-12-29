//! `DaemonPaneIo` — a [`PaneIo`] whose PTY is owned by an out-of-process
//! holder (`qontinui-pty-holder`), so the pane's child can outlive this runner.
//!
//! Plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
//! Phase 2. D2: the holder is the THIRD `PaneIo` impl, not a new subsystem —
//! the reader thread, grid, scrollback ring, emission gate and waiter thread
//! above it are the code a `LocalPty` drives. D13: one holder per pane. Shipped
//! behind `terminal.pty_holder` (default ON on Linux since Phase 5, which made
//! `/restart-readiness` count holder panes; OFF on Windows and macOS —
//! `settings::TerminalSettings`);
//! [`pane_backend_for`] is the one place that switch is read.
//!
//! # What is reused, and what is new
//!
//! - **Reused wholesale (D2):** the offset-anchored output channel, its
//!   gap-honest splice and in-band loss marker, and the exit slot `wait` parks
//!   on — [`super::pane_output::PaneOutput`], the machinery `RemotePaneIo`
//!   was built on, extracted so both panes hold one. Every output frame is
//!   spliced at the absolute offset the holder stamped on it, so a gap (the
//!   holder's ring rolled past bytes before this connection read them) is
//!   written into the pane as a marker, never silently.
//! - **A new per-pane link** ([`HolderLink`] / [`HolderConn`]) in place of
//!   `RemoteFrameSink`, which is `try_send` onto a PROCESS-WIDE singleton
//!   (`OnceLock<RemoteAttachClient>`) drained by the relay's pump, and which
//!   carries JSON with base64 input. The pane talks only to the link, and a
//!   test hands it a recorder. The production link holds this pane's OWN
//!   connections to its holder: the ATTACHED one (output plus
//!   `resize`/`pause`/`resume`/`detach`, re-established by the pump after a
//!   drop) and a separate INPUT one (`open_input`, raw bytes — plan Phase 1:
//!   raw bytes on hot paths — reopened on demand). Input never rides the
//!   attached connection, so a child slow to read its stdin cannot stall the
//!   control verbs; `kill` goes on a fresh connection of its own.
//! - **The local correlation key** is the pane id (the terminal id): it keys
//!   the holder's lock/endpoint/spec files, the [`PaneOutput`] log
//!   attribution, and every log line here — the positions `RemotePaneIo` keys
//!   by `grant_jti`.
//!
//! # Exit-code mapping (`wait`)
//!
//! | what happened | `wait` |
//! |---|---|
//! | `exit {code: Some(c)}` | `Ok(c)` — the real code |
//! | `exit {code: None, signal: Some(_)}` | `Ok(1)` — `LocalPty`'s convention for any non-success, which is what a signal death is there |
//! | `exit {code: None, signal: None}` | `Err(..)` — UNKNOWN; the session records `None`, never a number |
//! | the holder connection ends with no `exit` (holder SIGKILLed / crashed) | `Err(..)` naming the holder pid, plus an in-band notice in the tab — never `DETACH_EXIT_CODE`, never a fabricated child exit |
//! | local detach (`release` without `kill`) | `Ok(DETACH_EXIT_CODE)` — the child is still running, as for `RemotePaneIo` |
//! | `kill` landed, then `release` before the holder reported the exit | the real code if it is reported within [`KILL_SETTLE_MAX`] (the reader ends at release); else `Err(..)` — killed, exit unobserved: UNKNOWN |
//! | `kill` did NOT land (holder unanswering and not terminable), then `release` | `Err("kill failed; … left running")` plus an in-band notice — never `DETACH_EXIT_CODE`; `release` itself returns `Err` |
//! | the holder answers but speaks no protocol version this runner drives | `Err(..)` plus an in-band notice; the holder is LEFT RUNNING (plan D15), never killed |
//! | the holder holds its lock but cannot be reached for [`RECONNECT_WINDOW`] | `Err(..)` naming what was done — its child killed via `kill`, or the verified holder terminated — plus an in-band notice |
//!
//! A connection that ends without an `exit` is NOT taken as holder death by
//! itself: the pump probes the holder (handshake, then lock). A dead holder
//! (lock free) settles at once; a live one is reattached at the last offset.
//!
//! # Reattaching a fresh consumer (Phase 2b, plan D14)
//!
//! [`DaemonPaneIo::attach_existing`] is the attach of a consumer with NO mode
//! state of its own — a restarted runner's new `Grid` and xterm, which derive
//! every mode only from the bytes they are fed, and the replay is a capped
//! ring tail. It asks the holder for the restore envelope: a synthetic
//! PREAMBLE (screen buffer, title) before the tail and a POSTAMBLE (input
//! modes, keypad, kitty flags, cursor visibility) at the attach-time end of the
//! stream, so a `?2004h` that left the ring an hour ago still reaches the new
//! `Grid`. Synthetic bytes go in through [`PaneOutput::push_local`] — they are
//! displayed, but they never advance the stream offset and so never touch the
//! splice's gap arithmetic. The reply's `cwd` and `title` metadata are kept
//! ([`DaemonPaneIo::restored`]) for the session record
//! ([`DaemonPaneIo::session_identity`]). Then the size NUDGE: the consumer has
//! already fit itself and passed its size, and the pane sends the PTY rows+1 ×
//! cols+1 and, [`NUDGE_DELAY`] later, the true size — a resize to the size the
//! PTY already has raises no `SIGWINCH`, and a restart reattaches at exactly
//! that size, so without the detour a TUI would not repaint until a keystroke.
//! The pump's own reattaches (a dropped connection) and a fresh spawn's first
//! attach ask for none of this: their consumer's state is continuous, or sees
//! the stream from its first byte.
//!
//! # Close semantics
//!
//! `kill` sends `kill`: closing a tab still ends its process tree, exactly as
//! for `LocalPty` (the holder kills its own child and reports the exit).
//! `release` WITHOUT a prior `kill` sends `detach` — the child keeps running in
//! its holder and a later [`DaemonPaneIo::attach_existing`] can reattach.
//! An ordinary runner SHUTDOWN (the window X, a close-request with no
//! intent) still routes through `TerminalManager::close_all(_, Kill)` →
//! `kill`, so quitting ends every holder pane. A RESTART that asks for it
//! (`close-request` body `{"handoff":"holders"}`) runs
//! `close_all(_, Handoff)`, which releases a holder pane WITHOUT a kill —
//! the detach above — and the next start's boot sweep
//! (`super::holder_boot_sweep`) adopts it back, exactly as after a crash
//! (plan `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`).
//! [`PaneIo::holder_handoff`] is what that close reads to tell a holder pane
//! from an in-process one.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use qontinui_pty_holder::client::{
    connect, probe, ConnectError, Event, FailureDisposition, InputStream, Probe, ShutdownHandle,
    StreamReader, StreamWriter,
};
use qontinui_pty_holder::frame::SyntheticPart;
use qontinui_pty_holder::protocol::{ExitReply, Reply, Request, RestoreMeta};
use qontinui_pty_holder::terminate::{terminate_verified_holder, Termination};
use qontinui_runner_lib::pty_holder::spawn::{
    holder_shares_runner_unit_cgroup, pane_dir_in, resolve_holder_exe, spawn_pane_holder, PaneId,
    SpawnError, Unprotected, NEW_TAB_SPAWN_BUDGET,
};
use tracing::{debug, info, warn};

use super::pane_io::{CredentialScrub, HolderLoss, PaneIo, ScrubbedCommand};
use super::pane_output::{PaneChunks, PaneOutput};
use super::remote_pane_io::{DetachOutcome, DETACH_EXIT_CODE};
use crate::settings::TerminalSettings;

/// Why a fallback to an in-process PTY is refused: the pane's command would
/// run twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoFallback {
    /// A holder for this pane is (or may be) still running the command
    /// (`SpawnError::LiveHolderUnreachable`).
    HolderStillRunning,
    /// A holder already RAN the command and is gone
    /// (`SpawnError::RanUnheld`).
    CommandAlreadyRan,
}

/// Why [`DaemonPaneIo::spawn`] produced no pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderPaneError {
    pub reason: String,
    /// `Some` when the caller must NOT fall back to an in-process PTY.
    pub no_fallback: Option<NoFallback>,
    /// The machine-readable failure kind a fallback pane is reported under
    /// ([`NotUpgradeSafe::HolderSpawnFailed`]`.kind`); see
    /// [`holder_spawn_failure_kind`] for the vocabulary.
    pub kind: String,
}

impl HolderPaneError {
    fn with_kind(kind: &str, reason: String) -> Self {
        HolderPaneError {
            reason,
            no_fallback: None,
            kind: kind.to_string(),
        }
    }
}

impl From<String> for HolderPaneError {
    fn from(reason: String) -> Self {
        HolderPaneError::with_kind("other", reason)
    }
}

/// The failure kind of a holder spawn, as one token (plan
/// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`
/// D7). The vocabulary:
///
/// - `child_<cause>` — the holder started but could not spawn the pane's
///   child; `<cause>` is the holder's `cause=` token
///   ([`qontinui_pty_holder::transient::failure_cause`]): `enoent`, `eacces`,
///   `enoexec`, `etxtbsy` (a CLI reinstall window the holder's retry did not
///   outlast), `emfile` (descriptor exhaustion — never retried, D7 (2b)) or
///   `other`; plain `child` from a holder that names no cause;
/// - `holder_error_<kind>` — any other `holder_error=<kind>` report
///   (`lock_held`, `spec`, `detach`, `start`, `usage`);
/// - `holder_process_spawn` / `holder_process_emfile` — the OS refused to
///   start the holder process itself (the second when it said
///   `Too many open files`);
/// - `holder_silent`, `holder_route`, `holder_spec_write`, `not_our_holder`,
///   `live_holder_unreachable`, `ran_unheld` — the other [`SpawnError`] arms;
/// - set elsewhere: `holder_binary_unavailable`, `pane_dir_unusable`,
///   `invalid_pane_id`, `attach_failed`.
pub fn holder_spawn_failure_kind(e: &SpawnError) -> String {
    match e {
        SpawnError::Route(_) => "holder_route".into(),
        SpawnError::Spec(_) => "holder_spec_write".into(),
        SpawnError::Spawn(m) if is_fd_exhaustion_text(m) => "holder_process_emfile".into(),
        SpawnError::Spawn(_) => "holder_process_spawn".into(),
        SpawnError::Silent { .. } => "holder_silent".into(),
        SpawnError::HolderFailed { line, .. } => match e.holder_error_kind() {
            Some("child") => match qontinui_pty_holder::transient::cause_in_report(line) {
                Some(cause) => format!("child_{cause}"),
                None => "child".into(),
            },
            Some(kind) => format!("holder_error_{kind}"),
            None => "holder_error".into(),
        },
        SpawnError::NotOurHolder { .. } => "not_our_holder".into(),
        SpawnError::LiveHolderUnreachable(_) => "live_holder_unreachable".into(),
        SpawnError::RanUnheld(_) => "ran_unheld".into(),
    }
}

/// `SpawnError::Spawn` carries only text: the OS's own wording for EMFILE.
fn is_fd_exhaustion_text(m: &str) -> bool {
    m.contains("Too many open files") || m.contains("os error 24")
}

/// Why a LOCAL pane would not survive a runner upgrade (plan
/// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`
/// D7): the machine-readable half of what [`fallback_notice`] and
/// [`unprotected_notice`] say in-band.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum NotUpgradeSafe {
    /// `terminal.pty_holder` is off: every new pane is in-process by
    /// configuration. A holder retry does not apply.
    HolderDisabled,
    /// The switch is on, but this pane's holder could not be started, and the
    /// pane FELL BACK to an in-process PTY. `kind` is
    /// [`holder_spawn_failure_kind`]'s token; `detail` the full reason.
    HolderSpawnFailed { kind: String, detail: String },
    /// A holder owns the PTY, but it shares the runner's systemd unit cgroup
    /// and dies when that unit stops or restarts.
    UnprotectedCgroup { detail: String },
    /// A holder owns the PTY, but this runner adopted it and could not read
    /// its cgroup, so whether it dies with the runner's unit is UNKNOWN --
    /// never reported as safe.
    CgroupUnknown { detail: String },
}

impl NotUpgradeSafe {
    /// The reason as one token (`holder_disabled`, `holder_spawn_failed`,
    /// `unprotected_cgroup`, `cgroup_unknown`), for counts.
    pub fn as_str(&self) -> &'static str {
        match self {
            NotUpgradeSafe::HolderDisabled => "holder_disabled",
            NotUpgradeSafe::HolderSpawnFailed { .. } => "holder_spawn_failed",
            NotUpgradeSafe::UnprotectedCgroup { .. } => "unprotected_cgroup",
            NotUpgradeSafe::CgroupUnknown { .. } => "cgroup_unknown",
        }
    }
}

/// What backs a LOCAL pane's PTY, recorded when the pane is built and served
/// on the terminal row (`GET /terminals`, `terminal_holder_states`) and in
/// `/restart-readiness`. A remote mirror tab has none: the holder question is
/// about the session's own device, not this one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HolderState {
    /// A `qontinui-pty-holder` owns this pane's PTY.
    pub holder: bool,
    /// The pane's session survives a runner upgrade: a holder owns it and the
    /// holder is outside the runner's cgroup. `false` exactly when
    /// `not_upgrade_safe` is `Some`.
    pub upgrade_safe: bool,
    /// Why not, when not.
    pub not_upgrade_safe: Option<NotUpgradeSafe>,
}

impl HolderState {
    /// A holder pane, unprotected when `unprotected` says so.
    pub fn holder(unprotected: Option<&Unprotected>) -> Self {
        let why = unprotected.map(|u| NotUpgradeSafe::UnprotectedCgroup {
            detail: u.to_string(),
        });
        HolderState {
            holder: true,
            upgrade_safe: why.is_none(),
            not_upgrade_safe: why,
        }
    }

    /// An ADOPTED holder pane: `shares` is the cgroup measurement
    /// ([`holder_shares_runner_unit_cgroup`]) taken at adoption. `None` (the
    /// cgroup could not be read) is not upgrade-safe: unknown, not safe.
    pub fn adopted(unprotected: Option<&Unprotected>, cgroup_measured: bool) -> Self {
        if unprotected.is_none() && !cgroup_measured {
            return HolderState {
                holder: true,
                upgrade_safe: false,
                not_upgrade_safe: Some(NotUpgradeSafe::CgroupUnknown {
                    detail: "the adopted holder's cgroup could not be read, so whether it dies \
                             with the runner's unit is unknown"
                        .to_string(),
                }),
            };
        }
        Self::holder(unprotected)
    }

    /// An in-process pane, for `why`.
    pub fn in_process(why: NotUpgradeSafe) -> Self {
        HolderState {
            holder: false,
            upgrade_safe: false,
            not_upgrade_safe: Some(why),
        }
    }

    /// An in-process pane whose holder could not be started: a FALLBACK pane,
    /// the kind a later holder retry would move into a holder.
    pub fn is_fallback(&self) -> bool {
        matches!(
            self.not_upgrade_safe,
            Some(NotUpgradeSafe::HolderSpawnFailed { .. })
        )
    }
}

/// A pane [`spawn_holder_pane_or_fallback`] built, and what backs it.
pub struct SpawnedPane {
    pub io: Arc<dyn PaneIo>,
    pub state: HolderState,
}

impl std::fmt::Display for HolderPaneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// Why an attach to a holder produced no pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachError {
    pub reason: String,
    /// What an adopter should do about it (`ConnectError::disposition`):
    /// END the holder only on a final answer (no common version, peer not
    /// authorized, a verb its negotiated version lacks), LEAVE ALONE a holder
    /// below the data path (plan D15), RETRY anything else — a timeout, an IO
    /// error, a busy holder, an unknown reason, a runner bug (review rounds 3
    /// and 4, R1/H1).
    pub disposition: FailureDisposition,
    /// The holder rejected a request this runner malformed: a runner bug, to
    /// be logged loudly.
    pub runner_bug: bool,
}

impl AttachError {
    fn transient(reason: String) -> Self {
        AttachError {
            reason,
            disposition: FailureDisposition::Retry,
            runner_bug: false,
        }
    }
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl From<AttachError> for HolderPaneError {
    fn from(e: AttachError) -> Self {
        HolderPaneError::with_kind("attach_failed", e.reason)
    }
}

/// Bound on connecting to a freshly spawned (or existing) holder and reading
/// its `attached` reply.
pub const ATTACH_DEADLINE: Duration = Duration::from_secs(10);

/// Bound on one control write (`resize`, `pause`, `resume`) by the pane's
/// control thread. Input never rides the attached connection and the holder's
/// dispatch for it never waits on the PTY, so this long means a wedged holder.
pub const WRITE_DEADLINE: Duration = Duration::from_secs(10);

/// Bound on one input write. Input waits as long as the CHILD is slow to read
/// (backpressure, as for a local PTY), but not forever: past this the write
/// fails and the INPUT connection is ended; the next write opens a fresh one,
/// which supersedes it in the holder (whatever of the old connection's bytes
/// were not yet queued is discarded, never delivered after the new one's).
///
/// A failed write is NOT "none of these bytes arrived": frames the holder had
/// already queued, and bytes already in the socket that it reads before the
/// next connection supersedes this one, still reach the child. So the
/// failure means "an unknown PREFIX of these bytes was delivered" — a blind
/// retry of the whole write can duplicate part of it (review follow-up).
pub const INPUT_DEADLINE: Duration = Duration::from_secs(60);

/// How long one input write waits for the pane's input connection to open
/// (or reopen) before it is refused.
pub const INPUT_OPEN_WAIT: Duration = Duration::from_secs(10);

/// How long `release` tries the `detach` frame before ending the connection
/// instead (which the holder treats the same way).
pub const DETACH_FRAME_BUDGET: Duration = Duration::from_millis(500);

/// The control thread's backoff after a control write failed.
const CONTROL_POLL: Duration = Duration::from_millis(250);

/// How long the pump keeps trying to reach a holder that still holds its
/// lock after the connection ended, before it terminates it. Long, because
/// ending a live session is the destructive answer: a loaded box has answered
/// a `/health` probe in 10 s, and a holder busy for a minute is not a dead
/// one. Short enough that a wedged holder is not an invisible orphan forever.
pub const RECONNECT_WINDOW: Duration = Duration::from_secs(120);

/// Bound on one liveness probe while reconnecting.
const PROBE_DEADLINE: Duration = Duration::from_secs(5);

/// First pause between reconnect attempts of one outage; doubles per attempt.
const RECONNECT_BACKOFF: Duration = Duration::from_millis(250);

/// Longest pause between reconnect attempts.
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(8);

/// A reattached connection that stays up this long ends its outage: the next
/// drop starts a fresh one (fresh give-up clock, no backoff).
const STABLE_AFTER: Duration = Duration::from_secs(10);

/// Bound on the `kill` the pump sends when it gives up on a holder.
const GIVE_UP_KILL_BUDGET: Duration = Duration::from_secs(5);

/// Output chunks (each at most the holder's 64 KiB frame) queued between the
/// pump and the session's reader thread. Bounded, so an output flood the
/// reader cannot keep up with backs up into the HOLDER's ring — which reports
/// what it can no longer hold as `output_lost` — instead of into this
/// process's memory.
pub const OUTPUT_QUEUE_CHUNKS: usize = 256;

/// Where the first attach to a freshly spawned holder starts: the stream's
/// first byte. The holder's default for a fresh consumer (`None`) is the ring's
/// last 64 KiB, right for a late viewer and wrong here — a child that writes
/// more than that between its spawn and this attach (the scope route can take
/// tens of seconds to report ready) would lose its first output with no marker.
pub const FRESH_SPAWN_FROM_OFFSET: Option<u64> = Some(0);

/// Largest input chunk per data frame — far under the frame cap, small enough
/// that one paste never holds the writer lock for long.
pub const MAX_INPUT_CHUNK: usize = 64 * 1024;

/// Longest `release` waits for the exit that a preceding `kill` asked for
/// before it detaches and settles the exit as unknown: the holder's worst case
/// is `SIGHUP` → [`KILL_GRACE`](qontinui_pty_holder::pty::KILL_GRACE) →
/// `SIGKILL`, then up to [`EXIT_DRAIN_GRACE`](qontinui_pty_holder::pty::EXIT_DRAIN_GRACE)
/// for the output to drain before the `exit` frame, plus delivery margin.
pub const KILL_SETTLE_MAX: Duration = Duration::from_secs(
    qontinui_pty_holder::pty::KILL_GRACE.as_secs()
        + qontinui_pty_holder::pty::EXIT_DRAIN_GRACE.as_secs()
        + 2,
);

/// Bound on the kill a `Drop` without `release` sends, and on its wait for the
/// exit report.
pub const DROP_KILL_BUDGET: Duration = Duration::from_secs(2);

/// How long after the oversize step of a reattach's size nudge the true size
/// follows: long enough that the child is sent two size changes rather than
/// one coalesced no-op.
pub const NUDGE_DELAY: Duration = Duration::from_millis(50);

/// The oversize step of a size nudge: one more row and column, or one fewer
/// where one more does not fit in a `u16`.
pub fn nudge_size(cols: u16, rows: u16) -> (u16, u16) {
    let bump = |n: u16| n.checked_add(1).unwrap_or(n - 1);
    (bump(cols), bump(rows))
}

/// `wait`'s answer for a signal death: `LocalPty`'s "non-success is 1".
pub const SIGNAL_EXIT_CODE: i32 = 1;

/// Which byte source a new LOCAL pane gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneBackend {
    /// In-process `portable_pty` ([`super::pane_io::LocalPty`]).
    LocalPty,
    /// An out-of-process `qontinui-pty-holder` ([`DaemonPaneIo`]).
    Holder,
}

/// The `terminal.pty_holder` switch, read at the one place a local pane's
/// backend is chosen (`TerminalSession::spawn`). OFF → `LocalPty`.
pub fn pane_backend_for(settings: &TerminalSettings) -> PaneBackend {
    if settings.pty_holder {
        PaneBackend::Holder
    } else {
        PaneBackend::LocalPty
    }
}

/// The holder executable, resolved ONCE per process (beside the runner's own
/// exe) and reused for every spawn — `current_exe()` at spawn time breaks
/// after an in-place rebuild (Phase 0 hand-off). A failed resolution is cached
/// too: a holder missing at the first spawn is missing for this process.
pub fn holder_exe() -> Result<&'static Path, String> {
    static EXE: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    match EXE.get_or_init(resolve_holder_exe) {
        Ok(p) => Ok(p.as_path()),
        Err(e) => Err(e.clone()),
    }
}

/// This runner instance's pane directory:
/// `instance::scope_path(<runner dir>)/pty-panes` (plan D13 — namespaced per
/// instance, resolved by the runner and passed to the holder whole).
pub fn runner_pane_dir() -> Result<PathBuf, String> {
    let runner_dir = qontinui_runner_lib::ambient::runner_dir()
        .ok_or_else(|| "no runner data dir (no home directory?)".to_string())?;
    Ok(pane_dir_in(&crate::instance::scope_path(&runner_dir)))
}

/// In-band notice for a pane that asked for a holder and got an in-process
/// PTY instead.
pub fn fallback_notice(reason: &str) -> Vec<u8> {
    format!(
        "\x1b[1;33m[qontinui] terminal.pty_holder is on, but this pane's PTY holder could \
         not be started ({reason}) — it runs inside the runner and will NOT survive a \
         runner exit\x1b[0m\r\n"
    )
    .into_bytes()
}

/// Build a holder pane for terminal `terminal_id`, or — when the holder cannot
/// be started — an in-process `LocalPty` that SAYS so in-band.
///
/// **Fallback policy: fall back, visibly.** With `terminal.pty_holder` on, a
/// holder that cannot start (binary missing from this build, pane dir
/// unusable, spawn or attach refused) could either fail the tab or give the
/// operator today's in-process terminal. Capability ranks first: refusing the
/// tab removes a working terminal to protect a survival property the operator
/// can be told they do not have, and every backend spawn surface (agent
/// sessions, gate continuations) would turn a holder fault into a session that
/// never starts. So the pane falls back to `LocalPty` — never silently: a
/// `warn!` names the reason, and the reason is the first thing the pane itself
/// prints. Only the fallback's own `openpty`/spawn failure fails the tab, with
/// both reasons.
pub fn spawn_holder_pane_or_fallback(
    terminal_id: &str,
    cmd: ScrubbedCommand,
    cols: u16,
    rows: u16,
) -> Result<SpawnedPane, String> {
    spawn_holder_pane_or_fallback_in(
        holder_exe(),
        runner_pane_dir(),
        terminal_id,
        cmd,
        cols,
        rows,
    )
}

/// Run `f` — which can block for the holder's ready line, its attach and a
/// fallback spawn — without parking a tokio worker. Most spawn doors already
/// call in from a blocking thread (`terminal_create` uses
/// `spawn_blocking_tracked`); several HTTP/relay doors reach
/// `TerminalManager::create` straight from an async task, and
/// `block_in_place` hands that worker's queue to another thread for the
/// duration. Off a runtime (or on a current-thread one, where
/// `block_in_place` would panic) it runs inline.
fn off_the_async_workers<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// [`spawn_holder_pane_or_fallback`] with the holder executable and pane
/// directory supplied — the seam a test uses so it never resolves the
/// operator's real `~/.qontinui/runner`.
///
/// Everything that can block — the holder's ready line, its attach, the
/// fallback spawn — runs through [`off_the_async_workers`] HERE, at the seam a
/// test drives, so a regression that drops it fails
/// `pty_holder_spawn_door_does_not_park_a_tokio_worker`.
fn spawn_holder_pane_or_fallback_in(
    exe: Result<&Path, String>,
    pane_dir: Result<PathBuf, String>,
    terminal_id: &str,
    cmd: ScrubbedCommand,
    cols: u16,
    rows: u16,
) -> Result<SpawnedPane, String> {
    off_the_async_workers(|| {
        spawn_holder_pane_or_fallback_blocking(exe, pane_dir, terminal_id, cmd, cols, rows)
    })
}

fn spawn_holder_pane_or_fallback_blocking(
    exe: Result<&Path, String>,
    pane_dir: Result<PathBuf, String>,
    terminal_id: &str,
    cmd: ScrubbedCommand,
    cols: u16,
    rows: u16,
) -> Result<SpawnedPane, String> {
    let attempt = (|| {
        let exe = exe.map_err(|e| HolderPaneError::with_kind("holder_binary_unavailable", e))?;
        let pane_dir = pane_dir.map_err(|e| HolderPaneError::with_kind("pane_dir_unusable", e))?;
        let pane_id = PaneId::new(terminal_id)
            .map_err(|e| HolderPaneError::with_kind("invalid_pane_id", e.to_string()))?;
        DaemonPaneIo::spawn(exe, &pane_dir, &pane_id, &cmd, cols, rows)
    })();
    let (reason, kind) = match attempt {
        Ok(pane) => {
            let state = HolderState::holder(pane.unprotected());
            return Ok(SpawnedPane {
                io: Arc::new(pane),
                state,
            });
        }
        // A holder for this pane may still be running its command: an
        // in-process fallback would run it a second time.
        Err(HolderPaneError {
            reason,
            no_fallback: Some(why),
            ..
        }) => {
            let (log, user) = match why {
                NoFallback::HolderStillRunning => (
                    "pty holder: a live holder could be neither held nor ended — NOT falling back",
                    "a PTY holder for this tab is still running its command and could not be \
                     reached",
                ),
                NoFallback::CommandAlreadyRan => (
                    "pty holder: a holder ran the command and is gone — NOT falling back",
                    "a PTY holder already ran this tab's command and exited before it could be \
                     attached",
                ),
            };
            warn!(terminal_id, reason = %reason, "{log}");
            return Err(format!(
                "{user} ({reason}); no in-process fallback, which would run the command a \
                 second time"
            ));
        }
        Err(e) => (e.reason, e.kind),
    };
    // D7 (2b): descriptor exhaustion is a hard error that no retry fixes —
    // surfaced at ERROR, so it is not read as one more reinstall window.
    if kind.ends_with("emfile") {
        tracing::error!(
            terminal_id,
            kind = %kind,
            reason = %reason,
            "pty holder: descriptor exhaustion (EMFILE) — the holder could not be started; \
             FALLING BACK to an in-process PTY"
        );
    }
    warn!(
        terminal_id,
        kind = %kind,
        reason = %reason,
        "pty holder: terminal.pty_holder is on but the holder could not be started — \
         FALLING BACK to an in-process PTY; this pane will not survive a runner exit"
    );
    let local = super::pane_io::LocalPty::open(terminal_id, cols, rows)
        .and_then(|opened| opened.spawn(cmd))
        // The fallback's own error goes FIRST: it is the failure that decided
        // the outcome, and coord's spawn-failure classifier reads an anchored
        // prefix of a detail capped at 200 characters
        // (`continuation_spawn_retry.rs`, `UNABLE_TO_SPAWN_PREFIX`). With the
        // holder's reason in front, a transient missing-`claude` failure read as
        // deterministic and its continuation was never re-driven (plan
        // 2026-11-04-devops-a-claude-reinstall-through-the-pty-holder-reads-as-deterministic-so-the-continuation-is-never-re-driven).
        .map_err(|e| {
            format!("{e} (in-process fallback, after PTY holder unavailable: {reason})")
        })?;
    Ok(SpawnedPane {
        io: Arc::new(WithNotice {
            notice: fallback_notice(&reason),
            inner: local,
        }),
        state: HolderState::in_process(NotUpgradeSafe::HolderSpawnFailed {
            kind,
            detail: reason,
        }),
    })
}

/// A [`PaneIo`] that prints `notice` before the inner pane's first byte and
/// otherwise IS the inner pane.
pub struct WithNotice<P> {
    notice: Vec<u8>,
    inner: P,
}

impl<P: PaneIo> PaneIo for WithNotice<P> {
    fn output(&self) -> Result<PaneChunks, String> {
        Ok(self.inner.output()?.with_prefix(self.notice.clone()))
    }
    fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
        self.inner.writer()
    }
    fn note_writer(&self, tag: &str) {
        self.inner.note_writer(tag)
    }
    fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        self.inner.resize(cols, rows)
    }
    fn wait(&self) -> Result<i32, String> {
        self.inner.wait()
    }
    fn kill(&self, budget: Duration) -> Result<(), String> {
        self.inner.kill(budget)
    }
    fn set_paused(&self, paused: bool) -> Result<(), String> {
        self.inner.set_paused(paused)
    }
    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }
    fn job_enroll_pid(&self) -> Option<u32> {
        self.inner.job_enroll_pid()
    }
    fn unwatched_pauses_source(&self) -> bool {
        self.inner.unwatched_pauses_source()
    }
    fn holder_loss(&self) -> Option<HolderLoss> {
        self.inner.holder_loss()
    }
    fn credential_scrub(&self) -> CredentialScrub {
        self.inner.credential_scrub()
    }
    fn holder_handoff(&self) -> Option<super::pane_io::HolderHandoff> {
        self.inner.holder_handoff()
    }
    fn release(&self, budget: Duration) -> Result<(), String> {
        self.inner.release(budget)
    }
}

/// In-band loss notice, the holder's wording of `remote_pane_io`'s marker.
pub fn holder_lost_output_marker(lost_bytes: u64) -> Vec<u8> {
    format!(
        "\r\n\x1b[1;33m[qontinui] {lost_bytes} bytes of output were lost here — the PTY \
         holder's ring rolled past them before this tab read them\x1b[0m\r\n"
    )
    .into_bytes()
}

/// In-band notice for a holder that went away without reporting its child's
/// exit (SIGKILL, crash). Names the holder: the tab must say WHAT died.
pub fn holder_gone_notice(holder_pid: u32, child_pid: u32) -> Vec<u8> {
    format!(
        "\r\n\x1b[1;31m[qontinui] the PTY holder for this pane (pid {holder_pid}) is gone — \
         its connection closed without reporting how pane process {child_pid} exited, so \
         the exit code is unknown\x1b[0m\r\n"
    )
    .into_bytes()
}

/// How [`PumpCtx::give_up`] lost the holder: [`HolderLoss::Ended`] when its
/// child was killed through it or the verified holder was terminated,
/// [`HolderLoss::Unreachable`] when NEITHER landed — the holder and its
/// `claude` may still be alive, so nothing may relaunch that session over it
/// (review r1, M3). Pure, so the mapping is tested on its own.
pub fn loss_after_give_up(kill_landed: bool, terminated: bool) -> HolderLoss {
    if kill_landed || terminated {
        HolderLoss::Ended
    } else {
        HolderLoss::Unreachable
    }
}

/// The pump's record of a holder loss, read by the waiter after `wait`
/// returns. Written BEFORE the pane settles, so the read after `wait` sees it.
#[derive(Default)]
pub struct LossSlot(std::sync::atomic::AtomicU8);

impl LossSlot {
    const NONE: u8 = 0;
    const ENDED: u8 = 1;
    const UNREACHABLE: u8 = 2;

    fn set(&self, loss: HolderLoss) {
        let v = match loss {
            HolderLoss::Ended => Self::ENDED,
            HolderLoss::Unreachable => Self::UNREACHABLE,
        };
        self.0.store(v, Ordering::Release);
    }

    fn get(&self) -> Option<HolderLoss> {
        match self.0.load(Ordering::Acquire) {
            Self::ENDED => Some(HolderLoss::Ended),
            Self::UNREACHABLE => Some(HolderLoss::Unreachable),
            _ => None,
        }
    }
}

/// In-band notice for a holder that stopped answering and could be neither
/// killed through nor terminated: its `claude` may still be running.
pub fn holder_unreachable_notice(holder_pid: u32, how: &str) -> Vec<u8> {
    format!(
        "\r\n\x1b[1;31m[qontinui] the PTY holder for this pane (pid {holder_pid}) stopped \
         answering and could not be ended ({how}). The session in it MAY STILL BE RUNNING, \
         unreachable — it is not relaunched automatically.\x1b[0m\r\n"
    )
    .into_bytes()
}

/// In-band notice for a holder that held its lock but stopped answering for
/// the whole reconnect window and was terminated.
pub fn holder_terminated_notice(holder_pid: u32, how: &str) -> Vec<u8> {
    format!(
        "\r\n\x1b[1;31m[qontinui] the PTY holder for this pane (pid {holder_pid}) could not \
         be reached, and this tab gave up on it — {how}. The pane has ended here and its exit \
         code is unknown\x1b[0m\r\n"
    )
    .into_bytes()
}

/// In-band notice for a holder that is alive but speaks no protocol version
/// this runner drives (plan D15): it is left running, never killed.
pub fn holder_incompatible_notice(holder_pid: u32, holder_versions: &[u32]) -> Vec<u8> {
    format!(
        "\r\n\x1b[1;33m[qontinui] this pane's PTY holder (pid {holder_pid}) speaks protocol \
         versions {holder_versions:?}, which this runner cannot drive — it was left running, \
         and this tab can no longer show it\x1b[0m\r\n"
    )
    .into_bytes()
}

/// What `attach` knows of a pane's protection from its unit cgroup.
enum Protection {
    /// The spawner saw the route: unprotected or not.
    Known(Option<Unprotected>),
    /// An adopted holder: `attach` measures its cgroup against this process
    /// before the pump starts.
    MeasureAdopted,
}

/// In-band notice for a pane whose holder will NOT survive the runner's
/// systemd unit stopping (`Unprotected::Cgroup`).
pub fn unprotected_notice(why: &Unprotected) -> Vec<u8> {
    format!(
        "\x1b[1;33m[qontinui] this pane's PTY holder shares the runner's systemd unit \
         ({why}) — it will NOT survive that unit stopping or restarting\x1b[0m\r\n"
    )
    .into_bytes()
}

/// A control request to a pane's holder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolderControl {
    Resize { cols: u16, rows: u16 },
    Pause,
    Resume,
    Kill,
    Detach,
}

/// Where a holder pane's outbound traffic goes: its holder in production, a
/// recorder in a test. The per-pane replacement for `RemoteFrameSink` (see the
/// module docs).
pub trait HolderLink: Send + Sync {
    /// Raw input bytes for the child, on the pane's INPUT connection — never
    /// the attached one (the holder refuses input there, so a child slow to
    /// read its stdin cannot queue the attached connection's control verbs).
    /// The input connection is opened on demand and reopened after any
    /// failure, waiting up to [`INPUT_OPEN_WAIT`] for the holder, so input is
    /// not refused while the ATTACHED connection is between reattaches.
    fn input(&self, bytes: &[u8]) -> Result<(), String>;
    /// One control request on the attached connection (`resize`, `pause`,
    /// `resume`, `detach`), bounded by `budget`. Its `ok` arrives on the
    /// reading half and is not waited for.
    fn control(&self, op: HolderControl, budget: Duration) -> Result<(), String>;
    /// `kill`, on a FRESH connection of its own, bounded by `budget` — so a
    /// kill works whatever state the attached and input connections are in.
    /// `Ok` means the holder answered `ok {kill}`.
    fn kill(&self, budget: Duration) -> Result<(), String>;
    /// End the attached connection without a frame (it may be wedged
    /// mid-write). The input connection is untouched; the pump decides what
    /// follows.
    fn abort_connection(&self);
    /// End every connection this link holds (attached and input) and refuse
    /// further input. After a detach or a settled exit.
    fn close(&self);
    /// End the holder process itself, only once it is verified to be the
    /// holder `holder_pid` this pane attached to
    /// (`qontinui_pty_holder::terminate`).
    fn terminate(&self, holder_pid: u32) -> Termination;
}

/// The production link: the writing half of THIS pane's current attached
/// connection (replaced on every reattach), the pane's input connection
/// (reopened on demand), and the address to open fresh connections to. A
/// failed write leaves that connection's stream position unknown, so the
/// first failure ENDS that connection — for the attached one the pump then
/// finds the holder alive and reattaches at the last offset, or finds it gone;
/// the input one is reopened by the next write.
pub struct HolderConn {
    key: String,
    pane_dir: PathBuf,
    pane_id: PaneId,
    writer: Mutex<Option<StreamWriter>>,
    shutdown: Mutex<Option<ShutdownHandle>>,
    input: Mutex<Option<InputStream>>,
    input_shutdown: Mutex<Option<ShutdownHandle>>,
    closed: AtomicBool,
}

fn lock_slot<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl HolderConn {
    fn new(pane_dir: &Path, pane_id: &PaneId) -> Self {
        Self {
            key: pane_id.to_string(),
            pane_dir: pane_dir.to_path_buf(),
            pane_id: pane_id.clone(),
            writer: Mutex::new(None),
            shutdown: Mutex::new(None),
            input: Mutex::new(None),
            input_shutdown: Mutex::new(None),
            closed: AtomicBool::new(false),
        }
    }

    /// Install a newly attached connection's writing half.
    fn install(&self, writer: StreamWriter) {
        let handle = writer.shutdown_handle().ok();
        *lock_slot(&self.shutdown) = handle;
        *lock_slot(&self.writer) = Some(writer);
    }

    fn with_writer(
        &self,
        lock_budget: Duration,
        write_budget: Duration,
        f: impl FnOnce(&mut StreamWriter, Instant) -> Result<(), ConnectError>,
    ) -> Result<(), String> {
        let Some(mut slot) =
            crate::safe_lock::lock_with_deadline(&self.writer, "pty holder writer", lock_budget)
        else {
            return Err(format!(
                "pty holder {}: writer busy for longer than {lock_budget:?}",
                self.key
            ));
        };
        let Some(writer) = slot.as_mut() else {
            return Err(format!(
                "pty holder {}: no live connection (reattaching or ended)",
                self.key
            ));
        };
        match f(writer, Instant::now() + write_budget) {
            Ok(()) => Ok(()),
            Err(e) => {
                *slot = None;
                drop(slot);
                self.abort_connection();
                Err(format!(
                    "pty holder {}: write failed ({e}); connection ended for a reattach",
                    self.key
                ))
            }
        }
    }

    /// Open the input connection, retrying until `deadline` — the holder may
    /// be busy, or briefly unreachable while the attached connection is being
    /// re-established.
    fn open_input(&self, deadline: Instant) -> Result<InputStream, String> {
        let mut backoff = Duration::from_millis(50);
        loop {
            let attempt = Instant::now() + ATTACH_DEADLINE.min(INPUT_OPEN_WAIT);
            match connect(&self.pane_dir, &self.pane_id, attempt.min(deadline))
                .and_then(|c| c.open_input(attempt.min(deadline)))
            {
                Ok(stream) => return Ok(stream),
                Err(e) => {
                    if self.closed.load(Ordering::Acquire) || Instant::now() + backoff >= deadline {
                        return Err(format!(
                            "pty holder {}: input connection could not be opened: {e}",
                            self.key
                        ));
                    }
                }
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(Duration::from_secs(1));
        }
    }

    fn drop_input(&self) {
        if let Some(h) = lock_slot(&self.input_shutdown).take() {
            h.shutdown();
        }
        if let Ok(mut slot) = self.input.try_lock() {
            slot.take();
        }
    }
}

impl HolderLink for HolderConn {
    fn input(&self, bytes: &[u8]) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err(format!("pty holder {}: pane released", self.key));
        }
        // Waits as long as the CHILD takes to read (the holder queues input to
        // its own PTY writer thread and pushes back only when that queue is
        // full) — the same contract as a local PTY write — but bounded.
        let deadline = Instant::now() + INPUT_DEADLINE;
        let Some(mut slot) =
            crate::safe_lock::lock_with_deadline(&self.input, "pty holder input", INPUT_DEADLINE)
        else {
            return Err(format!(
                "pty holder {}: input busy for longer than {INPUT_DEADLINE:?}",
                self.key
            ));
        };
        if slot.is_none() {
            let stream = self.open_input(deadline.min(Instant::now() + INPUT_OPEN_WAIT))?;
            *lock_slot(&self.input_shutdown) = stream.shutdown_handle().ok();
            *slot = Some(stream);
            // Round 3, L1: a `close` that ran while this connection was being
            // opened could not reach it (it was not installed yet, and this
            // call holds the slot). Re-check AFTER installing, as the pump
            // does for a reattach, and end it rather than leak it.
            if self.closed.load(Ordering::Acquire) {
                slot.take();
                if let Some(h) = lock_slot(&self.input_shutdown).take() {
                    h.shutdown();
                }
                return Err(format!("pty holder {}: pane released", self.key));
            }
        }
        let Some(stream) = slot.as_mut() else {
            return Err(format!("pty holder {}: no input connection", self.key));
        };
        let written = bytes
            .chunks(MAX_INPUT_CHUNK)
            .try_for_each(|chunk| stream.input(chunk, deadline));
        if let Err(e) = written {
            // Position unknown: drop it; the next write opens a fresh one.
            *slot = None;
            drop(slot);
            if let Some(h) = lock_slot(&self.input_shutdown).take() {
                h.shutdown();
            }
            return Err(format!(
                "pty holder {}: input write failed ({e}); an unknown prefix of these {} bytes \
                 may still reach the pane process, so do not resend them blindly; the next \
                 write reopens the input connection",
                self.key,
                bytes.len()
            ));
        }
        Ok(())
    }

    fn control(&self, op: HolderControl, budget: Duration) -> Result<(), String> {
        self.with_writer(budget, budget, |w, deadline| match op {
            HolderControl::Resize { cols, rows } => w.resize(cols, rows, deadline),
            HolderControl::Pause => w.pause(deadline),
            HolderControl::Resume => w.resume(deadline),
            HolderControl::Kill => w.kill(deadline),
            HolderControl::Detach => w.detach(deadline),
        })
    }

    fn kill(&self, budget: Duration) -> Result<(), String> {
        let deadline = Instant::now() + budget;
        let mut client = connect(&self.pane_dir, &self.pane_id, deadline)
            .map_err(|e| format!("pty holder {}: kill connection failed: {e}", self.key))?;
        match client.request(&Request::Kill, deadline) {
            Ok(Reply::Ok { .. }) => Ok(()),
            Ok(other) => Err(format!("pty holder {}: kill answered {other:?}", self.key)),
            Err(e) => Err(format!("pty holder {}: kill failed: {e}", self.key)),
        }
    }

    /// Unix: `shutdown(SHUT_RDWR)` ends the connection for every handle.
    /// Windows: a client cannot disconnect a pipe, and the pipe lives while
    /// ANY handle on it is open — so cancel the I/O pending on it (which
    /// returns the pump's blocked read and any blocked write) AND drop the
    /// handles this link holds; the pump drops the reader when its read fails.
    fn abort_connection(&self) {
        if let Some(h) = lock_slot(&self.shutdown).take() {
            h.shutdown();
        }
        // A writer blocked mid-write holds this lock; the cancel above fails
        // its write, and its own error path empties the slot.
        if let Ok(mut slot) = self.writer.try_lock() {
            slot.take();
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.abort_connection();
        self.drop_input();
    }

    fn terminate(&self, holder_pid: u32) -> Termination {
        terminate_verified_holder(&self.pane_dir, &self.pane_id, holder_pid)
    }
}

/// What the per-pane control thread still has to send. Coalesced: only the
/// latest size and the latest pause state matter.
#[derive(Debug, Default)]
struct ControlPending {
    /// A size nudge to perform first: (true cols, true rows).
    nudge: Option<(u16, u16)>,
    resize: Option<(u16, u16)>,
    paused: Option<bool>,
    closed: bool,
}

/// Fire-and-forget `resize` / `pause` / `resume` (finding: a Tauri command or
/// a reader thread must never block on a holder write). One thread per pane
/// sends the latest wanted state; `resize`/`set_paused` only record it.
struct ControlQueue {
    pending: Mutex<ControlPending>,
    cv: Condvar,
}

impl ControlQueue {
    fn new() -> Self {
        Self {
            pending: Mutex::new(ControlPending::default()),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ControlPending> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn resize(&self, cols: u16, rows: u16) {
        self.lock().resize = Some((cols, rows));
        self.cv.notify_all();
    }

    fn paused(&self, paused: bool) {
        self.lock().paused = Some(paused);
        self.cv.notify_all();
    }

    /// Queue a size nudge ending at `cols` × `rows` (see the module docs).
    fn nudge(&self, cols: u16, rows: u16) {
        self.lock().nudge = Some((cols, rows));
        self.cv.notify_all();
    }

    /// Sleep `d`, cut short when the queue is closed.
    fn pause_unless_closed(&self, d: Duration) {
        let end = Instant::now() + d;
        let mut p = self.lock();
        while !p.closed {
            let now = Instant::now();
            if now >= end {
                return;
            }
            p = match self.cv.wait_timeout(p, end - now) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
    }

    fn close(&self) {
        self.lock().closed = true;
        self.cv.notify_all();
    }

    /// The control thread: send whatever is pending, newest wins, until the
    /// queue is closed or the pane has settled.
    fn run(&self, link: &dyn HolderLink, out: &PaneOutput, key: &str) {
        loop {
            let (nudge, resize, paused) = {
                let mut p = self.lock();
                loop {
                    if p.closed || out.is_finished() {
                        return;
                    }
                    if p.nudge.is_some() || p.resize.is_some() || p.paused.is_some() {
                        break;
                    }
                    // No timeout: every path that settles the pane also closes
                    // this queue (the pump on exit / holder gone, `release`,
                    // the post-kill settle, `Drop`), which wakes this wait.
                    p = match self.cv.wait(p) {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                }
                // A nudge goes alone: whatever else is pending is sent after
                // it, on the next turn.
                match p.nudge.take() {
                    Some(n) => (Some(n), None, None),
                    None => (None, p.resize.take(), p.paused.take()),
                }
            };
            if let Some((cols, rows)) = nudge {
                let (over_cols, over_rows) = nudge_size(cols, rows);
                let over = HolderControl::Resize {
                    cols: over_cols,
                    rows: over_rows,
                };
                match link.control(over, WRITE_DEADLINE) {
                    Ok(()) => {
                        self.pause_unless_closed(NUDGE_DELAY);
                        // The true size — unless a newer resize was asked for
                        // meanwhile, which wins (and still differs from the
                        // oversize, so the child sees a change either way).
                        self.lock().resize.get_or_insert((cols, rows));
                    }
                    Err(e) => {
                        debug!(pane = %key, error = %e, "pty holder: size nudge not delivered; retrying");
                        self.lock().nudge.get_or_insert((cols, rows));
                        std::thread::sleep(CONTROL_POLL);
                    }
                }
                continue;
            }
            let mut failed = false;
            if let Some((cols, rows)) = resize {
                if let Err(e) = link.control(HolderControl::Resize { cols, rows }, WRITE_DEADLINE) {
                    debug!(pane = %key, error = %e, "pty holder: resize not delivered; retrying");
                    self.lock().resize.get_or_insert((cols, rows));
                    failed = true;
                }
            }
            if let Some(paused) = paused {
                let op = if paused {
                    HolderControl::Pause
                } else {
                    HolderControl::Resume
                };
                if let Err(e) = link.control(op, WRITE_DEADLINE) {
                    debug!(pane = %key, error = %e, "pty holder: flow not delivered; retrying");
                    self.lock().paused.get_or_insert(paused);
                    failed = true;
                }
            }
            if failed {
                // A newer request (already in the slot) wins over the retry;
                // the pump's reattach re-queues the current state anyway.
                std::thread::sleep(CONTROL_POLL);
            }
        }
    }
}

/// A [`PaneIo`] over one pane's PTY holder. See the module docs.
pub struct DaemonPaneIo {
    pane_id: PaneId,
    /// Shared with the pump, which refreshes it from every reattach's
    /// `hello_ack`: after an in-place holder upgrade (plan Phase 8) the
    /// SUCCESSOR serves the pane, and a verified terminate or a notice must
    /// name it, not the predecessor (review r1, finding 5).
    holder_pid: Arc<AtomicU32>,
    child_pid: u32,
    out: Arc<PaneOutput>,
    link: Arc<dyn HolderLink>,
    control: Arc<ControlQueue>,
    /// The holder answered a `kill` (or was verifiably terminated): an exit
    /// that is not reported before `release` is UNKNOWN, not a detach. Set
    /// only once the kill landed.
    killed: AtomicBool,
    /// A `kill` was ASKED for, landed or not. A release after a kill that did
    /// not land is never a detach with code 0: the holder and its child are
    /// still running, and the pane says so.
    kill_requested: AtomicBool,
    /// `release` ran. `Drop` without it kills (see `Drop`).
    released: AtomicBool,
    /// Set BEFORE the detach goes out, so the pump reads the holder closing
    /// the connection as the detach it is, never as a holder death, and never
    /// reattaches.
    detached: Arc<AtomicBool>,
    /// Set by the pump BEFORE it settles the pane over a lost holder — dead
    /// (lock released) or ended after it stayed unreachable
    /// ([`HolderLoss::Ended`]), or unreachable and NOT endable
    /// ([`HolderLoss::Unreachable`]) — so the waiter, which reads it after
    /// `wait` returns, sees it ([`PaneIo::holder_loss`], plan Phase 6).
    holder_lost: Arc<LossSlot>,
    detach: Arc<Mutex<DetachOutcome>>,
    /// The holder TOOK the `detach` frame within its budget (rather than the
    /// connection being ended under it) — what a handoff close reports as a
    /// confirmed detach ([`PaneIo::holder_handoff`]).
    detach_frame_taken: Arc<AtomicBool>,
    cols: Arc<AtomicU16>,
    rows: Arc<AtomicU16>,
    /// The pause state last asked for, re-sent on a reattach (a new
    /// connection starts unpaused).
    paused: Arc<AtomicBool>,
    unprotected: Option<Unprotected>,
    /// `false` when this pane was adopted ([`Self::attach_existing`]) and its
    /// holder's cgroup could not be read; `true` otherwise.
    cgroup_measured: bool,
    /// The holder's restore metadata, when this pane attached with a restore
    /// ([`Self::attach_existing`]) and the holder could answer one.
    restored: Option<RestoreMeta>,
    /// How long after a `kill` the pane keeps its connection open for the
    /// holder's `exit` report before it detaches and records the exit as
    /// unknown. [`KILL_SETTLE_MAX`] in production; a test shortens it.
    kill_settle: Duration,
}

/// Everything the pump thread needs to reattach.
struct PumpCtx {
    pane_dir: PathBuf,
    pane_id: PaneId,
    key: String,
    holder_pid: Arc<AtomicU32>,
    child_pid: u32,
    out: Arc<PaneOutput>,
    conn: Arc<HolderConn>,
    control: Arc<ControlQueue>,
    detached: Arc<AtomicBool>,
    holder_lost: Arc<LossSlot>,
    cols: Arc<AtomicU16>,
    rows: Arc<AtomicU16>,
    paused: Arc<AtomicBool>,
    /// `Some` when the first attach asked for the restore envelope and the
    /// holder answered it; the pump carries it across reattaches.
    restore: Option<RestoreProgress>,
}

/// Where a restoring attach's envelope stands (plan D14).
///
/// The postamble is the holder's PER-CONNECTION state: a connection that drops
/// before the stream reaches its anchor takes it along. So while one is owed
/// the pump reattaches WITH a restore — the new connection's postamble then
/// describes the newer end, which is still right for this consumer. That
/// attach's preamble, though, is shown only if this pane has displayed nothing
/// of the first one's yet: re-applying a `?1049h` would clear an alternate
/// screen that already holds the tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RestoreProgress {
    postamble_owed: bool,
    /// Neither a preamble nor any output delivered yet.
    awaiting_preamble: bool,
}

impl RestoreProgress {
    fn new() -> Self {
        RestoreProgress {
            postamble_owed: true,
            awaiting_preamble: true,
        }
    }

    /// Whether a preamble that just arrived is the one this consumer needs.
    fn take_preamble(&mut self) -> bool {
        std::mem::replace(&mut self.awaiting_preamble, false)
    }

    fn saw_output(&mut self) {
        self.awaiting_preamble = false;
    }

    fn saw_postamble(&mut self) {
        self.postamble_owed = false;
    }

    /// A loss marker already breaks this consumer's continuity, so the NEXT
    /// preamble (a reattach's, describing where the stream now resumes) is
    /// the one it needs — not one to drop as a duplicate.
    fn saw_loss(&mut self) {
        self.awaiting_preamble = true;
    }
}

/// Whether the pump's reattach asks for a restore: only while a restoring
/// attach's postamble is still owed.
fn reattach_restoring(restore: Option<RestoreProgress>) -> bool {
    restore.is_some_and(|r| r.postamble_owed)
}

/// How the pump's connection ended.
enum Reconnect {
    /// Reattached: keep pumping from this reader.
    Again(StreamReader),
    /// Nothing more to pump (detached, settled).
    Done,
}

impl DaemonPaneIo {
    /// Spawn a holder for `pane_id` running `cmd` and attach to it.
    ///
    /// `cmd` is a [`ScrubbedCommand`], and the holder's spec is built from it
    /// by [`ScrubbedCommand::to_holder_spec`] — the only constructor of a
    /// holder spec from a runner command (plan D6). A failure after the
    /// holder reported ready tears it down (child included); nothing is left
    /// behind. The attach asks for offset 0: a fresh pane's every byte so far
    /// is in the ring, and the default fresh-consumer tail (the last 64 KiB)
    /// would silently drop the start of a chatty child's output.
    pub fn spawn(
        holder_exe: &Path,
        pane_dir: &Path,
        pane_id: &PaneId,
        cmd: &ScrubbedCommand,
        cols: u16,
        rows: u16,
    ) -> Result<Self, HolderPaneError> {
        let spec = cmd.to_holder_spec(cols, rows);
        let spawned = spawn_pane_holder(holder_exe, pane_dir, pane_id, &spec).map_err(|e| {
            HolderPaneError {
                no_fallback: match e {
                    SpawnError::LiveHolderUnreachable(_) => Some(NoFallback::HolderStillRunning),
                    SpawnError::RanUnheld(_) => Some(NoFallback::CommandAlreadyRan),
                    _ => None,
                },
                kind: holder_spawn_failure_kind(&e),
                reason: format!("PTY holder spawn failed: {e}"),
            }
        })?;
        // Plan Phase 3: the holder's spawn is on every new tab's path, and the
        // WMI route is slow — measured per spawn, held against the budget.
        if spawned.over_new_tab_budget() {
            warn!(
                pane = %pane_id,
                route = spawned.route_name(),
                ready_after_ms = spawned.ready_after.as_millis() as u64,
                budget_ms = NEW_TAB_SPAWN_BUDGET.as_millis() as u64,
                "pty holder: spawn exceeded the new-tab budget"
            );
        }
        let unprotected = spawned.unprotected.clone();
        match Self::attach_fresh(pane_dir, pane_id, unprotected) {
            Ok(pane) => {
                info!(
                    pane = %pane_id,
                    holder_pid = pane.holder_pid(),
                    child_pid = pane.child_pid,
                    route = spawned.route_name(),
                    ready_after_ms = spawned.ready_after.as_millis() as u64,
                    "pty holder: pane spawned and attached"
                );
                spawned.reap_in_background();
                Ok(pane)
            }
            Err(e) => {
                spawned.teardown();
                Err(e.into())
            }
        }
    }

    /// The first attach to a holder this runner just spawned: from
    /// [`FRESH_SPAWN_FROM_OFFSET`], so everything the child wrote between its
    /// spawn and this attach is delivered — or, if the ring already rolled
    /// past it, reported as `output_lost` — never silently skipped.
    fn attach_fresh(
        pane_dir: &Path,
        pane_id: &PaneId,
        unprotected: Option<Unprotected>,
    ) -> Result<Self, AttachError> {
        Self::attach(
            pane_dir,
            pane_id,
            FRESH_SPAWN_FROM_OFFSET,
            Protection::Known(unprotected),
            None,
        )
    }

    /// Reattach a FRESH consumer to a holder that is already serving
    /// `pane_id` — after a runner restart (the boot sweep,
    /// `super::holder_boot_sweep`), or any attach whose consumer starts with
    /// no mode state. `from_offset` is the first byte the caller has not seen
    /// (`None`: the ring's tail). `size` is the consumer's size, ALREADY FIT
    /// (D10's "fit, then ask"), or `None` for a consumer that has not been fit
    /// yet — a runner adopting panes at boot, before any webview — which keeps
    /// the PTY's own size (the attach reply's). The attach asks for the
    /// restore envelope, and the size is then nudged (see the module docs) so
    /// the child repaints even when it did not change.
    ///
    /// This side did not watch that holder's spawn; its child spec was built,
    /// like every holder spec, through [`ScrubbedCommand::to_holder_spec`] by
    /// the runner that spawned it, which is why
    /// [`CredentialScrub::ScrubbedOutOfProcess`] is still the honest answer.
    pub fn attach_existing(
        pane_dir: &Path,
        pane_id: &PaneId,
        from_offset: Option<u64>,
        size: Option<(u16, u16)>,
    ) -> Result<Self, AttachError> {
        let restore = match size {
            Some((cols, rows)) => RestoreAt::Fitted(cols, rows),
            None => RestoreAt::PtySize,
        };
        // This side did not see the spawn's route, so `attach` measures it
        // (before any replayed byte is delivered, so its notice comes first).
        Self::attach(
            pane_dir,
            pane_id,
            from_offset,
            Protection::MeasureAdopted,
            Some(restore),
        )
    }

    /// `restore_at`: `Some` for a fresh consumer — ask for the restore
    /// envelope and nudge to that size; `None` for one that needs neither (a
    /// fresh spawn's first attach sees the stream from byte 0).
    fn attach(
        pane_dir: &Path,
        pane_id: &PaneId,
        from_offset: Option<u64>,
        protection: Protection,
        restore_at: Option<RestoreAt>,
    ) -> Result<Self, AttachError> {
        let deadline = Instant::now() + ATTACH_DEADLINE;
        let stream = connect(pane_dir, pane_id, deadline)
            .and_then(|c| match restore_at {
                Some(_) => c.attach_restoring(from_offset, deadline),
                None => c.attach(from_offset, deadline),
            })
            .map_err(|e| AttachError {
                disposition: e.disposition(),
                runner_bug: e.is_runner_bug(),
                reason: format!("PTY holder {pane_id}: attach failed: {e}"),
            })?;
        let info = stream.info.clone();
        let (unprotected, cgroup_measured) = match protection {
            Protection::Known(u) => (u, true),
            // A holder still in the runner's own unit cgroup (a self-managed
            // upgrade replaces the runner without stopping the unit) dies when
            // the unit stops, exactly as a fresh plain spawn would.
            Protection::MeasureAdopted => {
                match holder_shares_runner_unit_cgroup(stream.hello_ack.holder_pid) {
                    Some(true) => (
                        Some(Unprotected::Cgroup {
                            fallback_reason: None,
                        }),
                        true,
                    ),
                    Some(false) => (None, true),
                    None => {
                        warn!(
                            pane = %pane_id,
                            holder_pid = stream.hello_ack.holder_pid,
                            "terminal: an adopted holder's cgroup could not be read; it is reported not upgrade-safe (unknown)"
                        );
                        (None, false)
                    }
                }
            }
        };
        if restore_at.is_some() && info.restore.is_none() {
            // An older holder (protocol < 3): the tail is replayed bare, so a
            // mode it set before the tail is unknown to this consumer.
            warn!(
                pane = %pane_id,
                version = stream.hello_ack.version,
                "pty holder: the holder cannot send a restore envelope at this protocol \
                 version — modes set before the replayed tail (bracketed paste, alternate \
                 screen, mouse) are not restored"
            );
        }
        if let Some(asked) = from_offset {
            if info.start_offset != asked {
                warn!(
                    pane = %pane_id,
                    asked,
                    start_offset = info.start_offset,
                    ring_start = info.ring_start_offset,
                    "pty holder: attach starts at a different offset than requested"
                );
            }
        }
        let key = pane_id.to_string();
        let out = Arc::new(PaneOutput::new_bounded(
            key.clone(),
            info.start_offset,
            holder_lost_output_marker,
            OUTPUT_QUEUE_CHUNKS,
        ));
        if let Some(why) = &unprotected {
            warn!(
                pane = %pane_id,
                holder_pid = stream.hello_ack.holder_pid,
                "pty holder: {why} — this pane will NOT survive the runner's systemd unit stopping"
            );
            out.push_local(&unprotected_notice(why));
        }
        let holder_pid = Arc::new(AtomicU32::new(stream.hello_ack.holder_pid));
        let child_pid = info.child_pid;
        let conn = Arc::new(HolderConn::new(pane_dir, pane_id));
        conn.install(stream.writer);
        let control = Arc::new(ControlQueue::new());
        let detached = Arc::new(AtomicBool::new(false));
        let holder_lost = Arc::new(LossSlot::default());
        let (want_cols, want_rows) = match restore_at {
            Some(RestoreAt::Fitted(cols, rows)) => (cols, rows),
            Some(RestoreAt::PtySize) | None => (info.cols, info.rows),
        };
        let cols = Arc::new(AtomicU16::new(want_cols.max(1)));
        let rows = Arc::new(AtomicU16::new(want_rows.max(1)));
        let paused = Arc::new(AtomicBool::new(false));
        {
            let (control, link, out, key) =
                (control.clone(), conn.clone(), out.clone(), key.clone());
            std::thread::Builder::new()
                .name(format!("pty-holder-ctl-{key}"))
                .spawn(move || control.run(link.as_ref(), &out, &key))
                .map_err(|e| {
                    AttachError::transient(format!(
                        "Failed to spawn pty holder control thread: {e}"
                    ))
                })?;
        }
        let ctx = PumpCtx {
            pane_dir: pane_dir.to_path_buf(),
            pane_id: pane_id.clone(),
            key,
            holder_pid: holder_pid.clone(),
            child_pid,
            out: out.clone(),
            conn: conn.clone(),
            control: control.clone(),
            detached: detached.clone(),
            holder_lost: holder_lost.clone(),
            cols: cols.clone(),
            rows: rows.clone(),
            paused: paused.clone(),
            restore: (restore_at.is_some() && info.restore.is_some()).then(RestoreProgress::new),
        };
        if let Err(e) = std::thread::Builder::new()
            .name(format!("pty-holder-pump-{}", ctx.key))
            .spawn(move || ctx.pump(stream.reader))
        {
            control.close();
            return Err(AttachError::transient(format!(
                "Failed to spawn pty holder pump thread: {e}"
            )));
        }
        if restore_at.is_some() {
            control.nudge(cols.load(Ordering::Relaxed), rows.load(Ordering::Relaxed));
        }
        Ok(Self {
            pane_id: pane_id.clone(),
            holder_pid,
            child_pid,
            out,
            link: conn,
            control,
            killed: AtomicBool::new(false),
            kill_requested: AtomicBool::new(false),
            released: AtomicBool::new(false),
            detached,
            holder_lost,
            detach: Arc::new(Mutex::new(DetachOutcome::NotAttempted)),
            detach_frame_taken: Arc::new(AtomicBool::new(false)),
            cols,
            rows,
            paused,
            unprotected,
            cgroup_measured,
            restored: info.restore,
            kill_settle: KILL_SETTLE_MAX,
        })
    }

    pub fn pane_id(&self) -> &PaneId {
        &self.pane_id
    }

    /// The pid of the holder serving this pane NOW — refreshed on every
    /// reattach, so it follows an in-place holder upgrade (plan Phase 8).
    pub fn holder_pid(&self) -> u32 {
        self.holder_pid.load(Ordering::Acquire)
    }

    pub fn child_pid(&self) -> u32 {
        self.child_pid
    }

    /// Absolute holder-stream offset of the next byte this pane expects — what
    /// a reattach passes as `from_offset`.
    pub fn stream_offset(&self) -> u64 {
        self.out.offset()
    }

    /// `Some` when this pane will NOT survive something a caller might assume
    /// it survives (the holder shares the runner's systemd unit cgroup).
    pub fn unprotected(&self) -> Option<&Unprotected> {
        self.unprotected.as_ref()
    }

    /// `false` when this adopted pane's holder cgroup could not be read.
    pub fn cgroup_measured(&self) -> bool {
        self.cgroup_measured
    }

    /// The holder's restore metadata (`cwd`, `title`), when this pane was
    /// attached with [`Self::attach_existing`] and the holder could answer.
    pub fn restored(&self) -> Option<&RestoreMeta> {
        self.restored.as_ref()
    }

    /// The `(title, cwd)` a session built around this pane records
    /// (`TerminalSession::spawn_with_io`): the holder's restore metadata where
    /// it has it. A missing title is the pane id — the one name this pane
    /// certainly has; a missing cwd is `""`, the session layer's "unknown",
    /// never a guessed directory.
    pub fn session_identity(&self) -> (String, String) {
        session_identity_from(self.restored.as_ref(), &self.pane_id)
    }

    pub fn dims(&self) -> (u16, u16) {
        (
            self.cols.load(Ordering::Relaxed),
            self.rows.load(Ordering::Relaxed),
        )
    }

    pub fn detach_outcome(&self) -> DetachOutcome {
        match self.detach.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// The parts of this pane a deferred post-kill settle needs (see
    /// [`PaneIo::release`] below), detached from `&self`.
    fn detacher(&self) -> Detacher {
        Detacher {
            key: self.pane_id.to_string(),
            slot: self.detach.clone(),
            frame_taken: self.detach_frame_taken.clone(),
            detached: self.detached.clone(),
            control: self.control.clone(),
            link: self.link.clone(),
        }
    }
}

/// The size a fresh consumer's attach nudges the PTY to (see
/// [`DaemonPaneIo::attach_existing`]).
#[derive(Debug, Clone, Copy)]
enum RestoreAt {
    /// The consumer's own size, already fit.
    Fitted(u16, u16),
    /// No consumer has been fit yet: keep the PTY's size, from the attach
    /// reply.
    PtySize,
}

/// [`DaemonPaneIo::session_identity`], over its inputs.
fn session_identity_from(restored: Option<&RestoreMeta>, pane_id: &PaneId) -> (String, String) {
    let title = restored
        .and_then(|r| r.title.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| pane_id.to_string());
    let cwd = restored.and_then(|r| r.cwd.clone()).unwrap_or_default();
    (title, cwd)
}

/// Reattach a FRESH consumer to the holder already serving terminal
/// `terminal_id` in this runner instance's pane directory — the
/// [`DaemonPaneIo::attach_existing`] a session-building door calls
/// (`TerminalManager::adopt_holder_pane`). Blocking work stays off the async
/// workers, as for a spawn.
pub fn reattach_holder_pane(
    terminal_id: &str,
    from_offset: Option<u64>,
    size: Option<(u16, u16)>,
) -> Result<DaemonPaneIo, AttachError> {
    let pane_dir = runner_pane_dir().map_err(AttachError::transient)?;
    let pane_id = PaneId::new(terminal_id).map_err(|e| AttachError::transient(e.to_string()))?;
    off_the_async_workers(|| DaemonPaneIo::attach_existing(&pane_dir, &pane_id, from_offset, size))
}

/// Everything a detach touches, cloneable onto another thread.
struct Detacher {
    key: String,
    slot: Arc<Mutex<DetachOutcome>>,
    frame_taken: Arc<AtomicBool>,
    detached: Arc<AtomicBool>,
    control: Arc<ControlQueue>,
    link: Arc<dyn HolderLink>,
}

impl Detacher {
    /// Detach unless that already happened: the `detach` frame when the
    /// connection takes it within `budget`, else END the connection — which
    /// is the same thing to the holder (it keeps the child). `detached` is
    /// raised first so the pump neither reads the close as a holder death nor
    /// reattaches.
    fn detach_once(&self, budget: Duration) {
        let mut slot = match self.slot.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if *slot == DetachOutcome::Queued {
            return;
        }
        self.detached.store(true, Ordering::Release);
        self.control.close();
        let sent = self
            .link
            .control(HolderControl::Detach, budget.min(DETACH_FRAME_BUDGET));
        match &sent {
            Ok(()) => self.frame_taken.store(true, Ordering::Release),
            Err(e) => {
                debug!(pane = %self.key, error = %e, "pty holder: detach frame not sent; ending the connection instead")
            }
        }
        // Either way the connections end here: the frame makes the holder
        // close the attached one, a wedged writer is closed under it, and the
        // input connection goes with them.
        self.link.close();
        *slot = DetachOutcome::Queued;
    }
}

/// After a `kill` whose exit was not reported within `release`'s budget: keep
/// the connection open until the holder reports the exit or `left` runs out —
/// so the REAL exit code reaches `wait` and the holder, its `exit` delivered,
/// leaves at once instead of lingering — then detach and record the exit as
/// unknown. Runs on the caller's thread; `release` puts it on its own.
fn settle_after_kill(
    out: &PaneOutput,
    detacher: &Detacher,
    left: Duration,
    holder_pid: u32,
    child_pid: u32,
) {
    if out.wait_for(left).is_some() {
        detacher.control.close();
        detacher.link.close();
        return;
    }
    detacher.detach_once(DETACH_FRAME_BUDGET);
    out.settle(Err(format!(
        "kill sent to PTY holder pid {holder_pid} but the exit of pane process {child_pid} \
         was not reported within {left:?} of the pane's release — exit code unknown"
    )));
}

/// One outage of the attached connection: from the first drop until a
/// reattach that STAYS up for [`STABLE_AFTER`]. A reattach that drops again
/// sooner continues the same outage, so its give-up clock is never reset by a
/// flapping connection and its retries back off.
struct Outage {
    since: Instant,
    attempts: u32,
}

impl Outage {
    fn new() -> Self {
        Outage {
            since: Instant::now(),
            attempts: 0,
        }
    }

    /// The pause before the next attempt: none for the first, then
    /// [`RECONNECT_BACKOFF`] doubling up to [`RECONNECT_BACKOFF_MAX`].
    fn backoff(&self) -> Duration {
        if self.attempts == 0 {
            return Duration::ZERO;
        }
        let shift = (self.attempts - 1).min(8);
        RECONNECT_BACKOFF
            .saturating_mul(1u32 << shift)
            .min(RECONNECT_BACKOFF_MAX)
    }
}

impl PumpCtx {
    /// The reading half: holder events → [`PaneOutput`], across reattaches.
    /// Ends at the child's `exit`, at our own detach, or when the holder is
    /// verifiably gone. A connection that ends while the holder is still
    /// alive is NEVER read as the holder's death (finding: a rejected frame
    /// closes the connection, not the pane): the pump reattaches at the last
    /// offset it delivered.
    fn pump(self, mut reader: StreamReader) {
        let mut outage: Option<Outage> = None;
        let mut attached_at = Instant::now();
        let mut restore = self.restore;
        loop {
            let ended = loop {
                match reader.next_event(None) {
                    Ok(Some(event)) => {
                        if self.on_event(event, &mut restore) {
                            return;
                        }
                    }
                    Ok(None) => break "end of stream".to_string(),
                    Err(e) => break e.to_string(),
                }
            };
            drop(reader);
            if attached_at.elapsed() >= STABLE_AFTER {
                outage = None;
            }
            let current = outage.get_or_insert_with(Outage::new);
            match self.reconnect(&ended, current, &mut restore) {
                Reconnect::Again(r) => {
                    reader = r;
                    attached_at = Instant::now();
                }
                Reconnect::Done => {
                    self.control.close();
                    return;
                }
            }
        }
    }

    /// One holder event into the pane. `true` when the pane has settled and
    /// the pump is done.
    fn on_event(&self, event: Event, restore: &mut Option<RestoreProgress>) -> bool {
        match event {
            Event::Output { offset, bytes } => {
                if let Some(r) = restore.as_mut() {
                    r.saw_output();
                }
                self.out.splice(offset, &bytes);
            }
            Event::Lost {
                from_offset,
                to_offset,
            } => {
                if let Some(r) = restore.as_mut() {
                    r.saw_loss();
                }
                self.out.note_lost(from_offset, to_offset);
            }
            // The restore envelope: displayed, never counted — the stream
            // offset stays the holder's (plan D14).
            Event::Synthetic { part, bytes, .. } => {
                let show = match (part, restore.as_mut()) {
                    (SyntheticPart::Preamble, Some(r)) => r.take_preamble(),
                    (SyntheticPart::Postamble, Some(r)) => {
                        r.saw_postamble();
                        true
                    }
                    // The client refuses synthetic frames on a connection
                    // that did not ask; a restoring one always has progress.
                    (_, None) => false,
                };
                if show {
                    self.out.push_local(&bytes);
                } else {
                    debug!(pane = %self.key, ?part, "pty holder: a reattach's preamble dropped — this pane already shows the first one's");
                }
            }
            Event::Exit(exit) => {
                info!(pane = %self.key, holder_pid = self.holder_pid(), child_pid = self.child_pid, ?exit, "pty holder: pane process exited");
                self.out.settle(exit_result(exit));
                self.control.close();
                self.conn.close();
                return true;
            }
            Event::Reply(Reply::Rejected { reason, detail }) => {
                warn!(pane = %self.key, ?reason, %detail, "pty holder: request rejected; the holder closes this connection");
            }
            Event::Reply(_) => {}
        }
        false
    }

    /// The holder serving the pane now (see [`DaemonPaneIo::holder_pid`]).
    fn holder_pid(&self) -> u32 {
        self.holder_pid.load(Ordering::Acquire)
    }

    fn done(&self) -> bool {
        self.detached.load(Ordering::Acquire) || self.out.is_finished()
    }

    /// The connection ended with no `exit`. Decide from the holder's own
    /// liveness — the answered handshake and the lock (`client::probe`) —
    /// never from the closed socket alone.
    fn reconnect(
        &self,
        ended: &str,
        outage: &mut Outage,
        restore: &mut Option<RestoreProgress>,
    ) -> Reconnect {
        let mut last = String::new();
        loop {
            let pause = outage.backoff();
            if !pause.is_zero() {
                std::thread::sleep(pause);
            }
            outage.attempts = outage.attempts.saturating_add(1);
            if self.done() {
                return Reconnect::Done;
            }
            match probe(
                &self.pane_dir,
                &self.pane_id,
                Instant::now() + PROBE_DEADLINE,
            ) {
                Probe::Healthy { .. } => {
                    let deadline = Instant::now() + ATTACH_DEADLINE;
                    let from = self.out.offset();
                    let restoring = reattach_restoring(*restore);
                    if restoring {
                        info!(pane = %self.key, holder_pid = self.holder_pid(), from, "pty holder: the connection dropped before the restore postamble arrived — reattaching WITH a restore");
                    }
                    match connect(&self.pane_dir, &self.pane_id, deadline).and_then(|c| {
                        if restoring {
                            c.attach_restoring(Some(from), deadline)
                        } else {
                            c.attach(Some(from), deadline)
                        }
                    }) {
                        Ok(stream) => {
                            if restoring && stream.info.restore.is_none() {
                                warn!(pane = %self.key, holder_pid = self.holder_pid(), "pty holder: the reattach could not ask for a restore — the owed postamble is lost; modes set before the replayed tail may be wrong");
                                *restore = None;
                            }
                            let now_pid = stream.hello_ack.holder_pid;
                            let was_pid = self.holder_pid.swap(now_pid, Ordering::AcqRel);
                            if was_pid != now_pid {
                                info!(pane = %self.key, was_pid, now_pid, "pty holder: another holder serves this pane now (an in-place holder upgrade)");
                            }
                            self.conn.install(stream.writer);
                            // N4: a detach that raced this reattach must not
                            // leave the new connection open. Checked AFTER
                            // the install: a detach before it is seen here,
                            // one after it closes what was installed.
                            if self.done() {
                                self.conn.abort_connection();
                                return Reconnect::Done;
                            }
                            info!(pane = %self.key, holder_pid = self.holder_pid(), from, reason = %ended, attempt = outage.attempts, "pty holder: connection ended with the holder alive — reattached");
                            // A new connection starts unpaused at the holder's
                            // size: re-send what this pane last asked for.
                            self.control.resize(
                                self.cols.load(Ordering::Relaxed),
                                self.rows.load(Ordering::Relaxed),
                            );
                            if self.paused.load(Ordering::Acquire) {
                                self.control.paused(true);
                            }
                            return Reconnect::Again(stream.reader);
                        }
                        Err(e) => last = format!("reattach failed: {e}"),
                    }
                }
                Probe::Dead { .. } | Probe::Absent => {
                    self.settle_gone(ended, "its lock is released — the holder is dead");
                    return Reconnect::Done;
                }
                Probe::Incompatible { holder_versions } => {
                    // N12 / D15: alive, answering, and speaking none of our
                    // versions. Reported, never killed.
                    let why = format!(
                        "PTY holder pid {} for pane {} answers but speaks protocol versions \
                         {holder_versions:?}, none of which this runner drives; it was LEFT \
                         RUNNING with pane process {}",
                        self.holder_pid(),
                        self.key,
                        self.child_pid
                    );
                    warn!(pane = %self.key, holder_pid = self.holder_pid(), "pty holder: {why}");
                    self.out.push_local(&holder_incompatible_notice(
                        self.holder_pid(),
                        &holder_versions,
                    ));
                    self.out.settle(Err(why));
                    self.conn.close();
                    return Reconnect::Done;
                }
                Probe::Unknown { reason, .. } => last = reason,
            }
            if outage.since.elapsed() >= RECONNECT_WINDOW {
                self.give_up(&last);
                return Reconnect::Done;
            }
        }
    }

    /// The holder is alive (it holds its lock) but this pane could not get a
    /// working connection to it for the whole [`RECONNECT_WINDOW`]. Ask it to
    /// kill its child on a fresh connection; if it will not answer even that,
    /// end the verified holder itself. Then say exactly what happened.
    fn give_up(&self, last: &str) {
        let (how, loss) = match self.conn.kill(GIVE_UP_KILL_BUDGET) {
            Ok(()) => (
                "its child was killed through the holder's `kill`".to_string(),
                loss_after_give_up(true, false),
            ),
            Err(asked) => {
                let t = self.conn.terminate(self.holder_pid());
                (
                    format!("`kill` not answered ({asked}); {}", t.detail),
                    loss_after_give_up(false, t.signalled),
                )
            }
        };
        warn!(pane = %self.key, holder_pid = self.holder_pid(), last = %last, how = %how, ?loss, "pty holder: unreachable for the reconnect window — ending it");
        self.holder_lost.set(loss);
        let notice = match loss {
            HolderLoss::Ended => holder_terminated_notice(self.holder_pid(), &how),
            HolderLoss::Unreachable => holder_unreachable_notice(self.holder_pid(), &how),
        };
        self.out.push_local(&notice);
        self.out.settle(Err(format!(
            "PTY holder pid {} for pane {} could not be reached for {:?} ({last}); ending it: \
             {how} — exit code of pane process {} unknown",
            self.holder_pid(),
            self.key,
            RECONNECT_WINDOW,
            self.child_pid
        )));
        self.conn.close();
    }

    fn settle_gone(&self, ended: &str, why: &str) {
        warn!(
            pane = %self.key,
            holder_pid = self.holder_pid(),
            child_pid = self.child_pid,
            reason = %ended,
            "pty holder: connection ended without an exit report and {why}; exit code unknown"
        );
        self.holder_lost.set(HolderLoss::Ended);
        self.out
            .push_local(&holder_gone_notice(self.holder_pid(), self.child_pid));
        self.out.settle(Err(format!(
            "PTY holder pid {} for pane {} ended ({ended}; {why}) without reporting how \
             pane process {} exited — exit code unknown",
            self.holder_pid(),
            self.key,
            self.child_pid
        )));
        self.conn.close();
    }
}

/// `wait`'s answer for an `exit` frame. See the module docs' table.
pub fn exit_result(exit: ExitReply) -> Result<i32, String> {
    match (exit.code, exit.signal) {
        (Some(code), _) => Ok(code),
        (None, Some(_)) => Ok(SIGNAL_EXIT_CODE),
        (None, None) => Err(
            "the pane process exited and its holder could not observe the \
             exit code — exit code unknown"
                .to_string(),
        ),
    }
}

/// `Write` that ships each write as raw input through the link.
struct HolderInputWriter {
    link: Arc<dyn HolderLink>,
}

impl Write for HolderInputWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.link.input(buf).map_err(std::io::Error::other)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl PaneIo for DaemonPaneIo {
    fn output(&self) -> Result<PaneChunks, String> {
        self.out.take_chunks()
    }

    fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
        Ok(Box::new(HolderInputWriter {
            link: self.link.clone(),
        }))
    }

    /// Fire-and-forget: recorded and sent by the pane's control thread, so a
    /// synchronous `terminal_resize` never waits on the holder. Clamped to
    /// 1×1 — a PTY has no zero dimension, and the holder answers a zero with
    /// `rejected {malformed}` and closes the connection.
    fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let (cols, rows) = (cols.max(1), rows.max(1));
        self.cols.store(cols, Ordering::Relaxed);
        self.rows.store(rows, Ordering::Relaxed);
        if !self.out.is_finished() {
            self.control.resize(cols, rows);
        }
        Ok(())
    }

    fn wait(&self) -> Result<i32, String> {
        self.out.wait()
    }

    /// `kill` on a fresh connection, bounded by `budget`. `killed` is set only
    /// once the kill landed — a kill that never landed must not turn a later
    /// release into "killed, exit unknown" — but `kill_requested` is set
    /// first, so that release can never call it a detach either.
    fn kill(&self, budget: Duration) -> Result<(), String> {
        if self.out.is_finished() {
            return Ok(());
        }
        self.kill_requested.store(true, Ordering::Release);
        kill_through(self.link.as_ref(), &self.pane_id, &self.holder_pid, budget)?;
        self.killed.store(true, Ordering::Release);
        Ok(())
    }

    /// Projects the consumer's single hysteresis machine (`WireFlow` over the
    /// `EmissionGate`) onto the holder's per-connection `pause`/`resume`,
    /// fire-and-forget through the control thread. The holder never pauses its
    /// PTY read; it withholds SENDING and resumes from this connection's own
    /// offset, so a resume needs no resync.
    fn set_paused(&self, paused: bool) -> Result<(), String> {
        self.paused.store(paused, Ordering::Release);
        if !self.out.is_finished() {
            self.control.paused(paused);
        }
        Ok(())
    }

    fn pid(&self) -> Option<u32> {
        Some(self.child_pid)
    }

    /// Never enrolled in the runner's crash-safety Job Object: that job is
    /// `KILL_ON_JOB_CLOSE`, so enrolling would end the child exactly when the
    /// runner exits — the event the holder exists to survive. Reaping is the
    /// holder's (plan D8).
    fn job_enroll_pid(&self) -> Option<u32> {
        None
    }

    /// The runner is where this pane's state tracking happens (grid,
    /// auto-response, needs-input), so an UNWATCHED tier must keep the bytes
    /// flowing — unlike a remote pane, whose state is tracked on its target.
    fn unwatched_pauses_source(&self) -> bool {
        false
    }

    /// The holder died (its lock released) or was ended for staying
    /// unreachable — never a child exit, a `kill`, an incompatible holder left
    /// running, or a detach.
    fn holder_loss(&self) -> Option<HolderLoss> {
        self.holder_lost.get()
    }

    fn credential_scrub(&self) -> CredentialScrub {
        CredentialScrub::ScrubbedOutOfProcess
    }

    /// `None` once a kill was asked for, or the pane's exit is settled by
    /// anything but this pane's own detach (the child exited, the holder
    /// died): there is no live process left to hand off.
    fn holder_handoff(&self) -> Option<super::pane_io::HolderHandoff> {
        if self.kill_requested.load(Ordering::Acquire) {
            return None;
        }
        let detached = self.detach_outcome() == DetachOutcome::Queued;
        if self.out.is_finished() && !detached {
            return None;
        }
        Some(super::pane_io::HolderHandoff {
            holder_pid: self.holder_pid(),
            child_pid: self.child_pid,
            detach_confirmed: self.detach_frame_taken.load(Ordering::Acquire),
        })
    }

    fn release(&self, budget: Duration) -> Result<(), String> {
        self.released.store(true, Ordering::Release);
        if self.out.is_finished() {
            self.control.close();
            self.out.close_output();
            self.link.close();
            return Ok(());
        }
        if self.killed.load(Ordering::Acquire) {
            let waited = budget.min(self.kill_settle);
            if self.out.wait_for(waited).is_some() {
                self.control.close();
                return Ok(());
            }
            // `budget` is the caller's LOCK budget (2 s interactive, less at
            // shutdown) and is shorter than the holder's worst case for a
            // kill (`KILL_GRACE` + `EXIT_DRAIN_GRACE`). Do not let it decide
            // the exit code: end the reader now (release's contract) and
            // settle the exit in the background — the real code if the
            // holder reports it within `kill_settle`, else unknown.
            self.out.close_output();
            let (out, detacher) = (self.out.clone(), self.detacher());
            let left = self.kill_settle.saturating_sub(waited);
            let (holder_pid, child_pid) = (self.holder_pid(), self.child_pid);
            let spawned = std::thread::Builder::new()
                .name(format!("pty-holder-settle-{}", self.pane_id))
                .spawn(move || settle_after_kill(&out, &detacher, left, holder_pid, child_pid));
            if spawned.is_err() {
                settle_after_kill(
                    &self.out,
                    &self.detacher(),
                    Duration::ZERO,
                    self.holder_pid(),
                    self.child_pid,
                );
            }
            return Ok(());
        }
        if self.kill_requested.load(Ordering::Acquire) {
            // The kill was asked for and did NOT land (neither the holder nor
            // an out-of-band termination took it). The holder and its child
            // are still running: say so in the pane and in `wait` — never a
            // detach with code 0, which would read as "left running on
            // purpose".
            let why = format!(
                "kill failed; PTY holder pid {} and pane process {} were left running",
                self.holder_pid(),
                self.child_pid
            );
            warn!(pane = %self.pane_id, holder_pid = self.holder_pid(), "pty holder: {why}");
            self.out
                .push_local(&kill_failed_notice(self.holder_pid(), self.child_pid));
            self.detacher().detach_once(budget);
            self.out.settle(Err(why));
            return Err(format!(
                "pty holder {}: released after a kill that did not land",
                self.pane_id
            ));
        }
        self.detacher().detach_once(budget);
        self.out.settle(Ok(DETACH_EXIT_CODE));
        Ok(())
    }
}

/// `kill` through `link`, bounded by `budget`: `Ok` once the child's end is
/// in motion — the holder answered the kill, the verified holder was
/// terminated out of band, or the holder is provably already gone (its death
/// ended the child; the pump reports it).
fn kill_through(
    link: &dyn HolderLink,
    pane_id: &PaneId,
    holder_pid: &AtomicU32,
    budget: Duration,
) -> Result<(), String> {
    // The holder kills its own child's tree and reports the real exit,
    // which settles `wait`; nothing is fabricated here.
    let Err(asked) = link.kill(budget) else {
        return Ok(());
    };
    // The holder did not answer a kill on a fresh connection of its own.
    // Leaving it would orphan the child behind a closed tab, so end the holder
    // itself — only once it is verified to be the holder this pane attached to
    // — which hangs up the child's PTY (Unix) or closes the job holding its
    // tree (Windows).
    // Read the pid only now: a holder upgraded while the kill was pending
    // is the one to verify against (`DaemonPaneIo::holder_pid`).
    let holder_pid = holder_pid.load(Ordering::Acquire);
    let how = link.terminate(holder_pid);
    warn!(
        pane = %pane_id,
        holder_pid,
        error = %asked,
        how = %how.detail,
        "pty holder: kill not answered — terminating the holder out of band"
    );
    if how.signalled {
        return Ok(());
    }
    if how.holder_gone {
        // Review follow-up L4: the holder died between the unanswered kill
        // and the termination. That death ended the child, so this is a kill
        // that landed — never "may still be running".
        info!(
            pane = %pane_id,
            holder_pid,
            "pty holder: already gone when terminated — its exit ended the pane process"
        );
        return Ok(());
    }
    Err(format!("{asked}; holder not terminated: {}", how.detail))
}

/// Review round 2, N3: a pane dropped WITHOUT `release` — a `spawn_with_io`
/// step that failed after the pane was built (`output()?`, a thread spawn) —
/// must not orphan its holder and child. It is killed (bounded; out of band
/// if the holder does not answer), then every connection is closed.
///
/// Review follow-up L3: that kill and the wait for its exit report can take
/// up to twice [`DROP_KILL_BUDGET`], and `drop` runs on whatever thread
/// failed the spawn (a Tauri command). So they run on a thread of their own;
/// only when that thread cannot be spawned do they run here.
///
/// The cost: `drop` returning no longer means the holder is gone. For up to
/// twice [`DROP_KILL_BUDGET`] afterwards it may still hold its pane lock, and
/// if this process exits inside that window the kill may never be sent —
/// which leaves the holder exactly where Phase 3's boot sweep (the orphan
/// ledger) finds it. A new pane takes a fresh terminal id (a v4 uuid,
/// `TerminalManager`), so no respawn waits on that lock.
impl Drop for DaemonPaneIo {
    fn drop(&mut self) {
        if self.released.load(Ordering::Acquire) || self.out.is_finished() {
            self.control.close();
            self.link.close();
            return;
        }
        warn!(
            pane = %self.pane_id,
            holder_pid = self.holder_pid(),
            "pty holder: pane dropped without release — killing its holder's child rather \
             than orphaning it"
        );
        let (link, out, control) = (self.link.clone(), self.out.clone(), self.control.clone());
        let (pane_id, holder_pid) = (self.pane_id.clone(), self.holder_pid.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("pty-holder-drop-{}", self.pane_id))
            .spawn(move || kill_on_drop(link.as_ref(), &out, &control, &pane_id, &holder_pid));
        if spawned.is_err() {
            kill_on_drop(
                self.link.as_ref(),
                &self.out,
                &self.control,
                &self.pane_id,
                &self.holder_pid,
            );
        }
    }
}

/// The body of [`DaemonPaneIo`]'s `drop` for an unreleased live pane.
fn kill_on_drop(
    link: &dyn HolderLink,
    out: &PaneOutput,
    control: &ControlQueue,
    pane_id: &PaneId,
    holder_pid: &AtomicU32,
) {
    if let Err(e) = kill_through(link, pane_id, holder_pid, DROP_KILL_BUDGET) {
        warn!(pane = %pane_id, error = %e, "pty holder: kill on drop failed");
    } else {
        // Let the exit report arrive so the holder, its exit delivered,
        // leaves now instead of lingering.
        let _ = out.wait_for(DROP_KILL_BUDGET);
    }
    control.close();
    link.close();
}

/// In-band notice for a pane whose `kill` did not land.
pub fn kill_failed_notice(holder_pid: u32, child_pid: u32) -> Vec<u8> {
    format!(
        "\r\n\x1b[1;31m[qontinui] closing this tab could not end its process: the PTY \
         holder (pid {holder_pid}) did not answer the kill and could not be terminated — pane \
         process {child_pid} may still be running\x1b[0m\r\n"
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_adopted_holder_whose_cgroup_was_not_read_is_not_upgrade_safe() {
        let unknown = HolderState::adopted(None, false);
        assert!(unknown.holder);
        assert!(!unknown.upgrade_safe);
        assert_eq!(
            unknown
                .not_upgrade_safe
                .as_ref()
                .map(NotUpgradeSafe::as_str),
            Some("cgroup_unknown")
        );
        // Measured outside the unit: safe. Measured inside: unprotected.
        assert!(HolderState::adopted(None, true).upgrade_safe);
        let inside = Unprotected::Cgroup {
            fallback_reason: None,
        };
        let st = HolderState::adopted(Some(&inside), true);
        assert_eq!(
            st.not_upgrade_safe.as_ref().map(NotUpgradeSafe::as_str),
            Some("unprotected_cgroup")
        );
    }

    use super::*;
    use std::io::Read;

    /// Records everything a pane sends.
    #[derive(Default)]
    struct RecordingLink {
        input: Mutex<Vec<u8>>,
        controls: Mutex<Vec<HolderControl>>,
        aborts: std::sync::atomic::AtomicUsize,
        closes: std::sync::atomic::AtomicUsize,
        terminations: std::sync::atomic::AtomicUsize,
        fail_kill: AtomicBool,
        /// `terminate` reports the holder already gone.
        holder_gone: AtomicBool,
        /// While set, `kill` does not answer (bounded at 5 s) — a holder slow
        /// to answer. Cleared by the test to let it through.
        kill_held: AtomicBool,
    }

    impl HolderLink for RecordingLink {
        fn input(&self, bytes: &[u8]) -> Result<(), String> {
            self.input.lock().unwrap().extend_from_slice(bytes);
            Ok(())
        }
        fn control(&self, op: HolderControl, _budget: Duration) -> Result<(), String> {
            self.controls.lock().unwrap().push(op);
            Ok(())
        }
        fn kill(&self, _budget: Duration) -> Result<(), String> {
            let end = Instant::now() + Duration::from_secs(5);
            while self.kill_held.load(Ordering::SeqCst) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            if self.fail_kill.load(Ordering::SeqCst) {
                return Err("holder unreachable".into());
            }
            self.controls.lock().unwrap().push(HolderControl::Kill);
            Ok(())
        }
        fn abort_connection(&self) {
            self.aborts.fetch_add(1, Ordering::SeqCst);
        }
        fn close(&self) {
            self.closes.fetch_add(1, Ordering::SeqCst);
        }
        fn terminate(&self, _holder_pid: u32) -> Termination {
            self.terminations.fetch_add(1, Ordering::SeqCst);
            Termination {
                signalled: false,
                holder_gone: self.holder_gone.load(Ordering::SeqCst),
                detail: "not signalled: no holder in this test".into(),
            }
        }
    }

    impl RecordingLink {
        fn controls(&self) -> Vec<HolderControl> {
            self.controls.lock().unwrap().clone()
        }
        /// Wait (bounded) until the control thread has sent `op`.
        fn saw(&self, op: HolderControl) {
            let end = Instant::now() + Duration::from_secs(5);
            while !self.controls().contains(&op) {
                assert!(
                    Instant::now() < end,
                    "{op:?} never sent: {:?}",
                    self.controls()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn recorded_pane() -> (Arc<RecordingLink>, DaemonPaneIo) {
        let link = Arc::new(RecordingLink::default());
        let pane = pane_with_link(link.clone());
        (link, pane)
    }

    /// A pane over `link`, with its control thread running and no holder.
    fn pane_with_link(link: Arc<dyn HolderLink>) -> DaemonPaneIo {
        let out = Arc::new(PaneOutput::new(
            "t-1",
            Vec::new(),
            0,
            holder_lost_output_marker,
        ));
        let control = Arc::new(ControlQueue::new());
        {
            let (control, link, out) = (control.clone(), link.clone(), out.clone());
            std::thread::spawn(move || control.run(link.as_ref(), &out, "t-1"));
        }
        DaemonPaneIo {
            pane_id: PaneId::new("t-1").unwrap(),
            holder_pid: Arc::new(AtomicU32::new(100)),
            child_pid: 101,
            out,
            link,
            control,
            killed: AtomicBool::new(false),
            kill_requested: AtomicBool::new(false),
            released: AtomicBool::new(false),
            detached: Arc::new(AtomicBool::new(false)),
            holder_lost: Arc::new(LossSlot::default()),
            detach: Arc::new(Mutex::new(DetachOutcome::NotAttempted)),
            detach_frame_taken: Arc::new(AtomicBool::new(false)),
            cols: Arc::new(AtomicU16::new(80)),
            rows: Arc::new(AtomicU16::new(24)),
            paused: Arc::new(AtomicBool::new(false)),
            unprotected: None,
            cgroup_measured: true,
            restored: None,
            kill_settle: KILL_SETTLE_MAX,
        }
    }

    /// Phase 2b test (5), runner half: a size nudge sends the PTY one row and
    /// column more, then — after [`NUDGE_DELAY`] — the true size, so a
    /// reattach at an UNCHANGED size still changes the child's size twice.
    #[test]
    fn pty_holder_attach_nudge_oversizes_then_restores_the_true_size() {
        let (link, pane) = recorded_pane();
        let started = Instant::now();
        pane.control.nudge(80, 24);
        let true_size = HolderControl::Resize { cols: 80, rows: 24 };
        link.saw(true_size);
        assert!(
            started.elapsed() >= NUDGE_DELAY,
            "the true size follows the oversize after the delay, not at once"
        );
        assert_eq!(
            link.controls(),
            vec![HolderControl::Resize { cols: 81, rows: 25 }, true_size]
        );
        assert_eq!(nudge_size(u16::MAX, 1), (u16::MAX - 1, 2));
        pane.release(Duration::from_millis(50)).unwrap();
    }

    /// A resize asked for during the nudge's delay wins over the true size the
    /// nudge would have restored (it is newer), and is still a change.
    #[test]
    fn pty_holder_attach_resize_during_a_nudge_wins() {
        let (link, pane) = recorded_pane();
        pane.control.nudge(80, 24);
        link.saw(HolderControl::Resize { cols: 81, rows: 25 });
        pane.resize(120, 40).unwrap();
        link.saw(HolderControl::Resize {
            cols: 120,
            rows: 40,
        });
        std::thread::sleep(NUDGE_DELAY * 3);
        assert!(
            !link
                .controls()
                .contains(&HolderControl::Resize { cols: 80, rows: 24 }),
            "a stale true size never overrides a newer resize: {:?}",
            link.controls()
        );
        pane.release(Duration::from_millis(50)).unwrap();
    }

    /// A pump over nothing (no holder, no stream) for `on_event` tests.
    fn bare_pump(out: Arc<PaneOutput>, restore: Option<RestoreProgress>) -> PumpCtx {
        let pane_id = PaneId::new("t-pump").unwrap();
        PumpCtx {
            pane_dir: PathBuf::from("/nonexistent-pane-dir"),
            conn: Arc::new(HolderConn::new(
                Path::new("/nonexistent-pane-dir"),
                &pane_id,
            )),
            pane_id,
            key: "t-pump".into(),
            holder_pid: Arc::new(AtomicU32::new(100)),
            child_pid: 101,
            out,
            control: Arc::new(ControlQueue::new()),
            detached: Arc::new(AtomicBool::new(false)),
            holder_lost: Arc::new(LossSlot::default()),
            cols: Arc::new(AtomicU16::new(80)),
            rows: Arc::new(AtomicU16::new(24)),
            paused: Arc::new(AtomicBool::new(false)),
            restore,
        }
    }

    /// Review r1 (M3, L3): `give_up` records a holder loss — `Ended` when its
    /// kill or termination landed, `Unreachable` when neither did, so a holder
    /// that may still host a live `claude` is never relaunched over.
    #[test]
    fn pty_holder_give_up_records_the_loss_and_never_claims_an_unreachable_holder_ended() {
        assert_eq!(loss_after_give_up(true, false), HolderLoss::Ended);
        assert_eq!(loss_after_give_up(false, true), HolderLoss::Ended);
        assert_eq!(loss_after_give_up(false, false), HolderLoss::Unreachable);

        // The real `give_up` over a holder that answers nothing: no socket
        // (`kill` fails) and pid 0 (`terminate` refuses before any signal).
        let out = Arc::new(PaneOutput::new(
            "t-giveup",
            Vec::new(),
            0,
            holder_lost_output_marker,
        ));
        let mut pump = bare_pump(out.clone(), None);
        pump.holder_pid.store(0, Ordering::Release);
        pump.give_up("test");
        assert_eq!(pump.holder_lost.get(), Some(HolderLoss::Unreachable));
        assert!(out.is_finished(), "the pane settles");
    }

    fn synthetic(part: SyntheticPart, bytes: &[u8]) -> Event {
        Event::Synthetic {
            part,
            anchor: 0,
            bytes: bytes.to_vec(),
        }
    }

    /// Review defect 2: a restoring connection that drops before its
    /// postamble leaves one OWED, so the pump's reattach asks for a restore
    /// again — and that reattach's preamble is dropped once this pane already
    /// shows the first one's (a second `?1049h` would clear the alternate
    /// screen holding the tail). Synthetic bytes never move the offset.
    #[test]
    fn pty_holder_attach_owed_postamble_survives_a_dropped_connection() {
        let out = Arc::new(PaneOutput::new(
            "t-pump",
            Vec::new(),
            0,
            holder_lost_output_marker,
        ));
        let pump = bare_pump(out.clone(), Some(RestoreProgress::new()));
        let mut restore = pump.restore;
        // First connection: preamble, some tail — then it drops.
        assert!(!pump.on_event(
            synthetic(SyntheticPart::Preamble, b"\x1b[?1049h"),
            &mut restore
        ));
        pump.on_event(
            Event::Output {
                offset: 0,
                bytes: b"tail".to_vec(),
            },
            &mut restore,
        );
        assert!(
            restore.is_some_and(|r| r.postamble_owed),
            "dropped before the postamble: the reattach must ask for a restore"
        );
        // The reattach's envelope: its preamble is dropped, its postamble shown.
        pump.on_event(
            synthetic(SyntheticPart::Preamble, b"\x1b[?1049h"),
            &mut restore,
        );
        pump.on_event(
            synthetic(SyntheticPart::Postamble, b"\x1b[?2004h"),
            &mut restore,
        );
        assert!(
            !restore.is_some_and(|r| r.postamble_owed),
            "delivered: nothing owed"
        );
        assert_eq!(out.offset(), 4, "only stream bytes move the offset");
        out.settle(Ok(0));
        let mut got = Vec::new();
        out.take_chunks().unwrap().read_to_end(&mut got).unwrap();
        assert_eq!(got, b"\x1b[?1049htail\x1b[?2004h".to_vec());
    }

    /// The reattach asks for a restore exactly while a postamble is owed.
    #[test]
    fn pty_holder_attach_reattach_restores_only_while_a_postamble_is_owed() {
        let owed = RestoreProgress::new();
        assert!(reattach_restoring(Some(owed)), "owed: restoring");
        let mut delivered = RestoreProgress::new();
        delivered.saw_postamble();
        assert!(!reattach_restoring(Some(delivered)), "delivered: plain");
        assert!(!reattach_restoring(None), "no restore asked: plain");
    }

    /// Round-2 edge C: after a reported loss the reattach's preamble — which
    /// describes where the stream now resumes — is SHOWN, even though the
    /// first connection's preamble was shown too: the loss marker already
    /// broke continuity, and dropping it would leave the consumer on stale
    /// state.
    #[test]
    fn pty_holder_attach_preamble_after_a_loss_is_shown() {
        let out = Arc::new(PaneOutput::new(
            "t-pump",
            Vec::new(),
            0,
            holder_lost_output_marker,
        ));
        let pump = bare_pump(out.clone(), Some(RestoreProgress::new()));
        let mut restore = pump.restore;
        pump.on_event(synthetic(SyntheticPart::Preamble, b"P1"), &mut restore);
        // The connection dropped; the reattach finds the ring rolled past.
        pump.on_event(
            Event::Lost {
                from_offset: 0,
                to_offset: 10,
            },
            &mut restore,
        );
        pump.on_event(synthetic(SyntheticPart::Preamble, b"P2"), &mut restore);
        out.settle(Ok(0));
        let mut got = Vec::new();
        out.take_chunks().unwrap().read_to_end(&mut got).unwrap();
        let mut want = b"P1".to_vec();
        want.extend_from_slice(&holder_lost_output_marker(10));
        want.extend_from_slice(b"P2");
        assert_eq!(got, want);
    }

    /// A reattach that arrives before ANYTHING of the first connection was
    /// shown keeps its preamble — that is the one this consumer needs.
    #[test]
    fn pty_holder_attach_reattach_before_anything_shown_keeps_its_preamble() {
        let mut p = RestoreProgress::new();
        assert!(p.take_preamble());
        let mut p = RestoreProgress::new();
        p.saw_output();
        assert!(!p.take_preamble());
    }

    /// The session record of a reattached pane: the holder's metadata where it
    /// has it; the pane id and `""` (unknown) where it does not.
    #[test]
    fn pty_holder_attach_session_identity_uses_the_restore_metadata() {
        let id = PaneId::new("pane-7").unwrap();
        let meta = RestoreMeta {
            cwd: Some("/work".into()),
            title: Some("\u{2733} Claude Code".into()),
        };
        assert_eq!(
            session_identity_from(Some(&meta), &id),
            ("\u{2733} Claude Code".to_string(), "/work".to_string())
        );
        let empty = RestoreMeta {
            cwd: None,
            title: Some(String::new()),
        };
        assert_eq!(
            session_identity_from(Some(&empty), &id),
            ("pane-7".to_string(), String::new())
        );
        assert_eq!(
            session_identity_from(None, &id),
            ("pane-7".to_string(), String::new())
        );
    }

    /// ON yields the holder, OFF yields `LocalPty`; the DEFAULT is ON on
    /// Linux only (plan Phase 5 as amended 2026-10-15).
    #[test]
    fn pty_holder_backend_default_is_the_holder_on_linux_only() {
        assert_eq!(
            pane_backend_for(&TerminalSettings::default()),
            if cfg!(target_os = "linux") {
                PaneBackend::Holder
            } else {
                PaneBackend::LocalPty
            }
        );
        assert_eq!(
            pane_backend_for(&TerminalSettings { pty_holder: true }),
            PaneBackend::Holder
        );
        assert_eq!(
            pane_backend_for(&TerminalSettings { pty_holder: false }),
            PaneBackend::LocalPty
        );
    }

    /// Exit frames map to the real code; a signal to `LocalPty`'s 1; an
    /// unknown code to `Err` — never 0.
    #[test]
    fn pty_holder_exit_frame_mapping() {
        assert_eq!(
            exit_result(ExitReply {
                code: Some(3),
                signal: None
            }),
            Ok(3)
        );
        assert_eq!(
            exit_result(ExitReply {
                code: Some(0),
                signal: None
            }),
            Ok(0)
        );
        assert_eq!(
            exit_result(ExitReply {
                code: None,
                signal: Some(9)
            }),
            Ok(SIGNAL_EXIT_CODE)
        );
        assert!(exit_result(ExitReply {
            code: None,
            signal: None
        })
        .is_err());
    }

    /// Every control call maps to its frame, sent by the control thread
    /// (fire-and-forget: the call itself returns at once); `release` without
    /// `kill` is a detach that also ends the connection and settles `wait`
    /// with the detach code.
    #[test]
    fn pty_holder_control_calls_map_to_holder_frames() {
        let (link, pane) = recorded_pane();
        let mut w = pane.writer().unwrap();
        w.write_all(b"ls\r").unwrap();
        pane.resize(132, 50).unwrap();
        link.saw(HolderControl::Resize {
            cols: 132,
            rows: 50,
        });
        pane.set_paused(true).unwrap();
        link.saw(HolderControl::Pause);
        pane.set_paused(false).unwrap();
        link.saw(HolderControl::Resume);
        pane.release(Duration::from_millis(10)).unwrap();
        pane.release(Duration::from_millis(10)).unwrap();
        assert_eq!(link.input.lock().unwrap().as_slice(), b"ls\r");
        assert_eq!(
            link.controls()
                .iter()
                .filter(|c| **c == HolderControl::Detach)
                .count(),
            1,
            "one detach"
        );
        assert!(
            link.closes.load(Ordering::SeqCst) >= 1,
            "the detach ends every connection (attached and input); `close` is idempotent"
        );
        assert_eq!(pane.dims(), (132, 50));
        assert_eq!(pane.wait(), Ok(DETACH_EXIT_CODE));
        assert_eq!(pane.detach_outcome(), DetachOutcome::Queued);
        assert_eq!(
            pane.credential_scrub(),
            CredentialScrub::ScrubbedOutOfProcess
        );
        assert_eq!(pane.job_enroll_pid(), None);
        assert_eq!(pane.pid(), Some(101));
        assert!(!pane.unwatched_pauses_source());
    }

    /// Review finding 1: a zero dimension (the webview can report one) is
    /// clamped to 1, never sent — the holder rejects a zero and closes.
    #[test]
    fn pty_holder_zero_resize_is_clamped_to_one() {
        let (link, pane) = recorded_pane();
        pane.resize(0, 0).unwrap();
        link.saw(HolderControl::Resize { cols: 1, rows: 1 });
        assert_eq!(pane.dims(), (1, 1));
        pane.release(Duration::from_millis(10)).unwrap();
    }

    /// `kill` asks the holder and fabricates nothing; once the settle window
    /// passes after a `release` with no exit reported, the pane detaches and
    /// settles the exit as UNKNOWN, not 0.
    #[test]
    fn pty_holder_kill_then_release_without_exit_is_unknown_not_detach() {
        let (link, mut pane) = recorded_pane();
        pane.kill_settle = Duration::from_millis(200);
        pane.kill(Duration::from_millis(10)).unwrap();
        assert!(
            !pane.out.is_finished(),
            "kill must not settle the exit itself"
        );
        pane.release(Duration::from_millis(20)).unwrap();
        let exit = pane.wait();
        assert!(exit.is_err(), "{exit:?}");
        assert_eq!(
            link.controls(),
            vec![HolderControl::Kill, HolderControl::Detach]
        );
    }

    /// The settle window is far longer than any delay of a busy machine, so the
    /// clock tells a `release` that returns at once from one that waits it out.
    #[test]
    fn pty_holder_release_after_a_kill_does_not_wait_out_the_settle_window() {
        let (_link, mut pane) = recorded_pane();
        pane.kill_settle = Duration::from_secs(60);
        pane.kill(Duration::from_millis(10)).unwrap();
        let started = Instant::now();
        pane.release(Duration::from_millis(20)).unwrap();
        assert!(started.elapsed() < pane.kill_settle / 2);
        // The exit report ends the thread that waits for it.
        pane.out.settle(Ok(0));
    }

    /// Review finding 7: the exit a holder reports AFTER `release`'s (short,
    /// lock-sized) budget but within the settle window still reaches `wait`
    /// as the real code — the pane neither detaches early nor records an
    /// unknown exit — and the reader is ended at release, not later.
    #[test]
    fn pty_holder_exit_reported_after_release_budget_is_the_real_code() {
        let (link, pane) = recorded_pane();
        let pane = Arc::new(pane);
        let mut reader = pane.output().unwrap();
        pane.kill(Duration::from_millis(10)).unwrap();
        let reporter = {
            let pane = pane.clone();
            std::thread::spawn(move || {
                // Later than release's budget, as a holder's SIGHUP grace is.
                std::thread::sleep(Duration::from_millis(300));
                pane.out.settle(exit_result(ExitReply {
                    code: None,
                    signal: Some(9),
                }));
            })
        };
        pane.release(Duration::from_millis(20)).unwrap();
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(
            pane.wait(),
            Ok(SIGNAL_EXIT_CODE),
            "the real exit, not unknown"
        );
        reporter.join().unwrap();
        assert_eq!(
            link.controls(),
            vec![HolderControl::Kill],
            "no detach: the connection stays up for the exit report"
        );
    }

    /// Review finding 5: `resize` and `set_paused` never wait on the holder —
    /// a link whose writes hang (a wedged holder) does not hold the caller
    /// (`terminal_resize` runs on the Tauri main thread).
    #[test]
    fn pty_holder_resize_and_pause_do_not_block_on_a_wedged_link() {
        struct WedgedLink {
            gate: Mutex<()>,
            entered: AtomicBool,
        }
        impl HolderLink for WedgedLink {
            fn input(&self, _bytes: &[u8]) -> Result<(), String> {
                Ok(())
            }
            fn control(&self, _op: HolderControl, _budget: Duration) -> Result<(), String> {
                self.entered.store(true, Ordering::SeqCst);
                drop(self.gate.lock().unwrap());
                Ok(())
            }
            fn kill(&self, _budget: Duration) -> Result<(), String> {
                Ok(())
            }
            fn abort_connection(&self) {}
            fn close(&self) {}
            fn terminate(&self, _holder_pid: u32) -> Termination {
                Termination {
                    signalled: false,
                    holder_gone: false,
                    detail: "test".into(),
                }
            }
        }
        let link = Arc::new(WedgedLink {
            gate: Mutex::new(()),
            entered: AtomicBool::new(false),
        });
        let held = link.gate.lock().unwrap();
        let pane = pane_with_link(link.clone());
        let started = Instant::now();
        pane.resize(100, 40).unwrap();
        // Wait until the control thread is inside the wedged write.
        let end = Instant::now() + Duration::from_secs(5);
        while !link.entered.load(Ordering::SeqCst) {
            assert!(Instant::now() < end, "control thread never sent");
            std::thread::sleep(Duration::from_millis(5));
        }
        let during = Instant::now();
        pane.resize(120, 50).unwrap();
        pane.set_paused(true).unwrap();
        pane.set_paused(false).unwrap();
        assert!(
            during.elapsed() < Duration::from_millis(100),
            "resize/pause waited on a wedged holder: {:?}",
            during.elapsed()
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(pane.dims(), (120, 50));
        drop(held);
        pane.release(Duration::from_millis(10)).unwrap();
    }

    /// Review finding 5: a holder spawn reached from an async task does not
    /// park the tokio worker — another task on a ONE-worker runtime still
    /// runs while the blocking spawn is in progress. Off a runtime, and on a
    /// current-thread one (where `block_in_place` would panic), it runs inline.
    #[test]
    fn pty_holder_spawn_does_not_park_a_tokio_worker() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let ran_meanwhile = rt.block_on(async {
            let flag = Arc::new(AtomicBool::new(false));
            let started = Arc::new(AtomicBool::new(false));
            let (seen, began) = (flag.clone(), started.clone());
            let blocking = tokio::spawn(async move {
                off_the_async_workers(|| {
                    began.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(400));
                    seen.load(Ordering::SeqCst)
                })
            });
            // `block_on` runs this future on the test thread, not on the one
            // worker, so this wait cannot itself hold the worker.
            while !started.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let other = tokio::spawn(async move {
                flag.store(true, Ordering::SeqCst);
            });
            other.await.unwrap();
            blocking.await.unwrap()
        });
        assert!(
            ran_meanwhile,
            "the other task waited for the blocking spawn"
        );
        assert_eq!(off_the_async_workers(|| 7), 7);
        let current = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(current.block_on(async { off_the_async_workers(|| 8) }), 8);
    }

    /// Review round 2, F5 — the CALL SITE: the holder spawn door itself
    /// (`spawn_holder_pane_or_fallback_in`, which the public door is a thin
    /// wrapper over) does not park a tokio worker. Its "holder" is a script
    /// that sleeps and never reports ready, so the door blocks for a while
    /// before falling back to an in-process PTY; on a ONE-worker runtime another
    /// task must still run meanwhile. Remove the `off_the_async_workers` call
    /// and this fails.
    #[cfg(target_os = "linux")]
    #[test]
    fn pty_holder_spawn_door_does_not_park_a_tokio_worker() {
        use std::os::unix::fs::PermissionsExt;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let dir = std::env::temp_dir().join(format!("ptyf5-{}-{nanos:x}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("slow-holder");
        std::fs::write(&fake, "#!/bin/sh\nsleep 0.6\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let panes = dir.join("panes");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (ran_meanwhile, fell_back) = rt.block_on(async {
            let flag = Arc::new(AtomicBool::new(false));
            let started = Arc::new(AtomicBool::new(false));
            let (seen, began) = (flag.clone(), started.clone());
            let (fake2, panes2) = (fake.clone(), panes.clone());
            let door = tokio::spawn(async move {
                began.store(true, Ordering::SeqCst);
                let mut cmd = portable_pty::CommandBuilder::new("sh");
                cmd.args(["-c", "true"]);
                // An explicit cwd: without one portable-pty runs the child in
                // the builder's captured `$HOME`, which a concurrently running
                // `IsolatedAmbient` test points at a temp dir it then deletes
                // — the fallback spawn then fails ENOENT and this test reads
                // that as "never fell back".
                cmd.cwd(std::env::temp_dir());
                let pane = spawn_holder_pane_or_fallback_in(
                    Ok(fake2.as_path()),
                    Ok(panes2),
                    "f5-pane",
                    ScrubbedCommand::seal(cmd),
                    80,
                    24,
                )
                .map(|spawned| spawned.io);
                let fell_back = pane
                    .as_ref()
                    .is_ok_and(|p| p.credential_scrub() == CredentialScrub::InProcessEnv);
                if let Ok(p) = pane {
                    let _ = p.kill(Duration::from_secs(1));
                    let _ = p.release(Duration::from_secs(1));
                }
                (seen.load(Ordering::SeqCst), fell_back)
            });
            // `block_on` runs this on the test thread, not the one worker.
            while !started.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(50));
            let other = tokio::spawn(async move {
                flag.store(true, Ordering::SeqCst);
            });
            other.await.unwrap();
            door.await.unwrap()
        });
        assert!(
            fell_back,
            "the slow fake holder never reported ready, so the door fell back"
        );
        assert!(ran_meanwhile, "the spawn door parked the only tokio worker");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review round 2, N5: one outage's retries back off — none before the
    /// first attempt, then 250 ms doubling, capped at 8 s.
    #[test]
    fn pty_holder_outage_backoff_grows_and_is_capped() {
        let mut o = Outage::new();
        let mut seen = Vec::new();
        for _ in 0..10 {
            seen.push(o.backoff());
            o.attempts += 1;
        }
        assert_eq!(seen[0], Duration::ZERO);
        assert_eq!(seen[1], Duration::from_millis(250));
        assert_eq!(seen[2], Duration::from_millis(500));
        assert_eq!(seen[3], Duration::from_secs(1));
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
        assert_eq!(*seen.last().unwrap(), RECONNECT_BACKOFF_MAX);
        o.attempts = u32::MAX;
        assert_eq!(
            o.backoff(),
            RECONNECT_BACKOFF_MAX,
            "no overflow at the extreme"
        );
    }

    /// Review round 2, N1: a kill that did not land — the holder did not
    /// answer and could not be terminated — then a release (what
    /// `TerminalSession::close_inner` does: it logs the kill's error and
    /// releases) is NEVER a detach with code 0. The out-of-band termination
    /// was tried, `wait` is an `Err` saying the holder was left running, and
    /// the pane says so in-band.
    #[test]
    fn pty_holder_failed_kill_then_release_is_not_a_detach() {
        let (link, pane) = recorded_pane();
        link.fail_kill.store(true, Ordering::SeqCst);
        let mut reader = pane.output().unwrap();
        assert!(pane.kill(Duration::from_millis(10)).is_err());
        assert_eq!(
            link.terminations.load(Ordering::SeqCst),
            1,
            "out-of-band termination tried"
        );
        assert!(pane.release(Duration::from_millis(10)).is_err());
        let exit = pane.wait();
        match &exit {
            Err(e) => assert!(
                e.contains("kill failed") && e.contains("left running"),
                "{e}"
            ),
            Ok(code) => panic!("a failed kill settled as exit code {code}"),
        }
        let mut shown = Vec::new();
        reader.read_to_end(&mut shown).unwrap();
        assert_eq!(shown, kill_failed_notice(100, 101));
    }

    /// Review round 2, N3: a pane dropped WITHOUT `release` (a `spawn_with_io`
    /// step failed after it was built) kills its holder's child instead of
    /// orphaning it, and closes its connections; a released pane's drop sends
    /// nothing more.
    #[test]
    fn pty_holder_drop_without_release_kills() {
        let (link, pane) = recorded_pane();
        drop(pane);
        // The kill runs on its own thread (follow-up L3).
        link.saw(HolderControl::Kill);
        let end = Instant::now() + Duration::from_secs(10);
        while link.closes.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < end,
                "the dropped pane never closed its link"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(link.controls(), vec![HolderControl::Kill]);

        let (link, pane) = recorded_pane();
        pane.release(Duration::from_millis(10)).unwrap();
        drop(pane);
        assert!(
            !link.controls().contains(&HolderControl::Kill),
            "a released pane is not killed on drop: {:?}",
            link.controls()
        );
    }

    /// Review follow-up L3: dropping an unreleased pane does not block the
    /// dropping thread on the kill — a holder slow to answer is waited for on
    /// another thread — and the kill still lands.
    #[test]
    fn pty_holder_drop_does_not_block_on_the_kill() {
        // Ordering, not timing: `kill` cannot answer until the test lets it,
        // so a `drop` that ran the kill on this thread would return only
        // after the kill had answered (at its 5 s cap) and recorded `Kill`.
        let (link, pane) = recorded_pane();
        link.kill_held.store(true, Ordering::SeqCst);
        drop(pane);
        assert!(
            !link.controls().contains(&HolderControl::Kill),
            "drop returned only after the kill answered: it blocked on it"
        );
        link.kill_held.store(false, Ordering::SeqCst);
        link.saw(HolderControl::Kill);
    }

    /// Review follow-up L4: the holder dies between an unanswered kill and the
    /// out-of-band termination. Its death ended the child, so the kill counts
    /// as landed: the release is not an error and the pane never claims the
    /// process "may still be running".
    #[test]
    fn pty_holder_kill_of_an_already_gone_holder_is_not_a_failed_kill() {
        let (link, pane) = recorded_pane();
        link.fail_kill.store(true, Ordering::SeqCst);
        link.holder_gone.store(true, Ordering::SeqCst);
        let mut reader = pane.output().unwrap();
        pane.kill(Duration::from_millis(10))
            .expect("a gone holder is a landed kill");
        assert!(
            pane.killed.load(Ordering::Acquire),
            "the kill counts as landed"
        );
        assert_eq!(link.terminations.load(Ordering::SeqCst), 1);
        // Released BEFORE the exit is reported, so release takes its
        // killed-vs-kill-requested branch — the one that would print the
        // "may still be running" notice for a kill that did not land.
        pane.release(Duration::from_millis(10))
            .expect("release after a landed kill");
        // What the pump does when it finds the holder gone; first settle wins
        // over the background settle-after-kill.
        pane.out.settle(Err("holder gone".into()));
        assert_eq!(pane.wait(), Err("holder gone".into()));
        let mut shown = Vec::new();
        reader.read_to_end(&mut shown).unwrap();
        assert!(
            !String::from_utf8_lossy(&shown).contains("may still be running"),
            "{}",
            String::from_utf8_lossy(&shown)
        );
    }

    /// The exit the holder reports after a kill wins over the release.
    #[test]
    fn pty_holder_kill_then_reported_exit_settles_with_it() {
        let (link, pane) = recorded_pane();
        pane.kill(Duration::from_millis(10)).unwrap();
        pane.out.settle(exit_result(ExitReply {
            code: None,
            signal: Some(15),
        }));
        pane.release(Duration::from_millis(10)).unwrap();
        assert_eq!(link.controls(), vec![HolderControl::Kill]);
        assert_eq!(pane.wait(), Ok(SIGNAL_EXIT_CODE));
    }

    /// Review finding 7: the settle window covers the holder's worst case.
    #[test]
    fn pty_holder_kill_settle_window_covers_the_holders_worst_case() {
        assert!(
            KILL_SETTLE_MAX
                > qontinui_pty_holder::pty::KILL_GRACE + qontinui_pty_holder::pty::EXIT_DRAIN_GRACE
        );
    }

    /// With no holder available, the switch-on path falls back to an
    /// in-process PTY and the pane SAYS so before its first byte.
    #[test]
    fn pty_holder_unavailable_falls_back_to_local_pty_with_a_notice() {
        let mut cmd = portable_pty::CommandBuilder::new(if cfg!(windows) { "cmd" } else { "sh" });
        if cfg!(windows) {
            cmd.args(["/C", "echo FALLBACK_MARK"]);
        } else {
            cmd.args(["-c", "echo FALLBACK_MARK"]);
        }
        // See `pty_holder_spawn_door_does_not_park_a_tokio_worker`: never the
        // captured `$HOME`, which a concurrent test may have deleted.
        cmd.cwd(std::env::temp_dir());
        let spawned = spawn_holder_pane_or_fallback_in(
            Err("no holder in this test".into()),
            Err("unused".into()),
            "fallback-term",
            ScrubbedCommand::seal(cmd),
            80,
            24,
        )
        .expect("fallback spawns");
        // The fallback is a STRUCTURED state, not only the in-band notice
        // (plan 2026-11-24 D7): `holder: false`, not upgrade-safe, and the
        // machine-readable reason and kind.
        assert_eq!(
            spawned.state,
            HolderState {
                holder: false,
                upgrade_safe: false,
                not_upgrade_safe: Some(NotUpgradeSafe::HolderSpawnFailed {
                    kind: "holder_binary_unavailable".into(),
                    detail: "no holder in this test".into(),
                }),
            }
        );
        assert!(spawned.state.is_fallback());
        let wire = serde_json::to_value(&spawned.state).unwrap();
        assert_eq!(wire["holder"], false);
        assert_eq!(wire["upgradeSafe"], false);
        assert_eq!(wire["notUpgradeSafe"]["reason"], "holder_spawn_failed");
        assert_eq!(wire["notUpgradeSafe"]["kind"], "holder_binary_unavailable");
        let pane = spawned.io;
        assert_eq!(pane.credential_scrub(), CredentialScrub::InProcessEnv);
        let mut reader = pane.output().unwrap();
        let collected = Arc::new(Mutex::new(Vec::new()));
        let sink = collected.clone();
        let t = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        assert_eq!(pane.wait(), Ok(0));
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end
            && !String::from_utf8_lossy(&collected.lock().unwrap()).contains("FALLBACK_MARK")
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        pane.release(Duration::from_secs(2)).unwrap();
        let _ = t.join();
        let got = collected.lock().unwrap().clone();
        let notice = fallback_notice("no holder in this test");
        assert!(
            got.starts_with(&notice),
            "notice first: {:?}",
            String::from_utf8_lossy(&got)
        );
        assert!(String::from_utf8_lossy(&got).contains("FALLBACK_MARK"));
    }

    /// When the holder is unavailable AND the in-process fallback cannot spawn
    /// the command, the detail leads with the fallback's own error, so the
    /// 200-character head coord classifies on carries the `Unable to spawn`
    /// clause rather than the holder's reason.
    #[cfg(unix)]
    #[test]
    fn fallback_spawn_failure_leads_with_the_fallbacks_own_error() {
        let mut cmd = portable_pty::CommandBuilder::new("/nonexistent/qontinui-test/claude");
        cmd.cwd(std::env::temp_dir());
        let err = match spawn_holder_pane_or_fallback_in(
            Err("no holder in this test".into()),
            Err("unused".into()),
            "fallback-fail-term",
            ScrubbedCommand::seal(cmd),
            80,
            24,
        ) {
            Ok(_) => panic!("a nonexistent command must not spawn"),
            Err(e) => e,
        };
        let head: String = err.chars().take(200).collect();
        assert!(
            head.starts_with(
                "Failed to spawn shell: Unable to spawn /nonexistent/qontinui-test/claude \
                 because it doesn't exist on the filesystem or is not executable"
            ),
            "head: {head:?}"
        );
        assert!(err.contains("no holder in this test"), "full: {err:?}");
    }

    /// End to end against the real `qontinui-pty-holder`. Linux only: the
    /// children are POSIX shell scripts driving `stty`, and holder death is a
    /// SIGKILL. The Windows (named pipe / ConPTY) and macOS arms are UNRUN
    /// here, not passed.
    #[cfg(target_os = "linux")]
    mod holder_e2e {
        use super::*;

        /// The holder binary cargo built into this target dir (the test exe
        /// is `<target>/<profile>/deps/…`). Missing is a FAILURE that says how
        /// to build it, never a skip: a skipped end-to-end test is a vacuous
        /// pass.
        fn holder() -> PathBuf {
            let exe = std::env::current_exe().unwrap();
            let profile = exe.parent().and_then(Path::parent).unwrap();
            let p = profile.join("qontinui-pty-holder");
            assert!(
                p.is_file(),
                "{} is missing — build it first: `cargo build -p qontinui-pty-holder` \
                 (CI's Linux test job does this before `cargo test`)",
                p.display()
            );
            p
        }

        /// A short pane dir under /tmp (a Unix socket path is capped at ~108 bytes).
        fn pane_dir(tag: &str) -> PathBuf {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos();
            PathBuf::from("/tmp").join(format!("ptyd-{tag}-{}-{nanos:x}", std::process::id()))
        }

        fn sh(script: &str) -> ScrubbedCommand {
            let mut cmd = portable_pty::CommandBuilder::new("/bin/sh");
            cmd.args(["-c", script]);
            cmd.cwd("/tmp");
            ScrubbedCommand::seal(cmd)
        }

        fn alive(pid: u32) -> bool {
            // SAFETY: signal 0 only checks for existence.
            unsafe { libc::kill(pid as i32, 0) == 0 }
        }

        /// Drain a pane's reader on a thread into a shared buffer.
        fn drain(pane: &DaemonPaneIo) -> (Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>) {
            let mut reader = pane.output().expect("reader");
            let collected = Arc::new(Mutex::new(Vec::new()));
            let sink = collected.clone();
            let t = std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    sink.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
            (collected, t)
        }

        fn until(collected: &Mutex<Vec<u8>>, bound: Duration, done: impl Fn(&[u8]) -> bool) {
            let end = Instant::now() + bound;
            loop {
                if done(&collected.lock().unwrap()) {
                    return;
                }
                assert!(
                    Instant::now() < end,
                    "condition not met within {bound:?}; collected {:?}",
                    String::from_utf8_lossy(&collected.lock().unwrap())
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn contains(hay: &[u8], needle: &[u8]) -> bool {
            hay.windows(needle.len()).any(|w| w == needle)
        }

        /// `wait` on a thread, bounded.
        fn wait_within(pane: &Arc<DaemonPaneIo>, bound: Duration) -> Result<i32, String> {
            let (tx, rx) = std::sync::mpsc::channel();
            let p = pane.clone();
            std::thread::spawn(move || {
                let _ = tx.send(p.wait());
            });
            rx.recv_timeout(bound)
                .unwrap_or_else(|_| panic!("wait did not settle within {bound:?}"))
        }

        /// Plan 2026-11-24 D7 (2a): a pane spawned while its program is
        /// missing — the Claude CLI's auto-update reinstall window, here a
        /// script that appears ~1.5 s after the spawn — is HOLDER-backed, not
        /// an in-process fallback. Entered through the door production calls
        /// (`spawn_holder_pane_or_fallback_in`), against the real holder,
        /// whose child spawn retries the transient ENOENT and re-resolves the
        /// path on each attempt. Without the retry the holder exits 5 at once
        /// and this pane is a `holder_spawn_failed` fallback.
        #[test]
        fn pty_holder_enoent_window_gets_a_holder_pane_not_a_fallback() {
            use std::os::unix::fs::PermissionsExt;
            let dir = pane_dir("enoent");
            let bin_dir = dir.with_extension("bin");
            std::fs::create_dir_all(&bin_dir).unwrap();
            let program = bin_dir.join("claude");
            let (p2, b2) = (program.clone(), bin_dir.clone());
            let installer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1500));
                // Written aside and renamed in, as npm's reify step does, so
                // the holder never execs a half-written file.
                let tmp = b2.join(".claude-tmp");
                std::fs::write(
                    &tmp,
                    "#!/bin/sh
printf REINSTALLED
sleep 30
",
                )
                .unwrap();
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
                std::fs::rename(&tmp, &p2).unwrap();
            });
            let mut cmd = portable_pty::CommandBuilder::new(&program);
            cmd.cwd("/tmp");
            let spawned = spawn_holder_pane_or_fallback_in(
                Ok(holder().as_path()),
                Ok(dir.clone()),
                "enoent-pane",
                ScrubbedCommand::seal(cmd),
                80,
                24,
            )
            .expect("the pane spawns");
            installer.join().unwrap();
            // Holder-backed is the claim. Whether that holder escaped the
            // runner's cgroup is a property of the host (a self-hosted CI
            // runner's job cgroup is not a systemd user session), so an
            // unprotected-cgroup holder is still the pass; a fallback or an
            // unmeasured cgroup is not.
            assert!(
                spawned.state.holder,
                "a reinstall window must not demote the pane to an in-process PTY: {:?}",
                spawned.state
            );
            assert!(
                matches!(
                    spawned.state.not_upgrade_safe,
                    None | Some(NotUpgradeSafe::UnprotectedCgroup { .. })
                ),
                "a holder pane is upgrade-safe or unprotected by its cgroup, nothing else: {:?}",
                spawned.state
            );
            assert_eq!(
                spawned.io.credential_scrub(),
                CredentialScrub::ScrubbedOutOfProcess,
                "holder-backed, not LocalPty"
            );
            let mut reader = spawned.io.output().unwrap();
            let collected = Arc::new(Mutex::new(Vec::new()));
            let sink = collected.clone();
            let t = std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    sink.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
            until(&collected, Duration::from_secs(10), |c| {
                contains(c, b"REINSTALLED")
            });
            spawned.io.kill(Duration::from_secs(5)).unwrap();
            let _ = spawned.io.release(Duration::from_secs(5));
            let _ = t.join();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&bin_dir);
        }

        /// Input typed into a `DaemonPaneIo` reaches the holder's child, the
        /// child's output reaches `DaemonPaneIo::output`, and the child's real
        /// exit code reaches `wait`.
        #[test]
        fn pty_holder_daemon_pane_input_reaches_child_and_output_reaches_reader() {
            let dir = pane_dir("io");
            let id = PaneId::new("io-pane").unwrap();
            let pane = Arc::new(
                DaemonPaneIo::spawn(
                    &holder(),
                    &dir,
                    &id,
                    &sh("stty -echo; printf READY; read line; echo \"got:$line\"; exit 7"),
                    100,
                    30,
                )
                .expect("spawn + attach"),
            );
            assert_eq!(
                pane.credential_scrub(),
                CredentialScrub::ScrubbedOutOfProcess
            );
            assert!(alive(pane.child_pid()));
            assert_eq!(pane.job_enroll_pid(), None);
            let (collected, t) = drain(&pane);
            until(&collected, Duration::from_secs(10), |c| {
                contains(c, b"READY")
            });
            pane.writer().unwrap().write_all(b"hello-holder\r").unwrap();
            until(&collected, Duration::from_secs(10), |c| {
                contains(c, b"got:hello-holder")
            });
            assert_eq!(
                wait_within(&pane, Duration::from_secs(10)),
                Ok(7),
                "the real exit code"
            );
            t.join().unwrap();
            pane.release(Duration::from_secs(1)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Byte fidelity end to end: holder PTY → output frame →
        /// `PaneOutput` → `DaemonPaneIo::output`, for all 256 byte values and
        /// invalid UTF-8, in raw mode (the line discipline would otherwise
        /// translate — see the holder crate's own fidelity test). The input
        /// direction travels the same way and is checked through a file.
        #[test]
        fn pty_holder_daemon_pane_byte_fidelity_all_256_and_invalid_utf8() {
            let files = pane_dir("fidf");
            std::fs::create_dir_all(&files).unwrap();
            let mut payload: Vec<u8> = (0u8..=255).collect();
            payload.extend_from_slice(&[
                0x80, 0xBF, 0xC0, 0xAF, 0xF0, 0x9F, 0x98, 0xED, 0xA0, 0x80, 0xFF, 0xFE,
            ]);
            payload.extend((0u8..=255).rev());
            let src = files.join("src.bin");
            let got_in = files.join("in.bin");
            std::fs::write(&src, &payload).unwrap();
            let script = format!(
                "stty raw -echo; printf R; head -c {} > '{}'; cat '{}'",
                payload.len(),
                got_in.display(),
                src.display()
            );
            let dir = pane_dir("fid");
            let pane = Arc::new(
                DaemonPaneIo::spawn(
                    &holder(),
                    &dir,
                    &PaneId::new("fid").unwrap(),
                    &sh(&script),
                    80,
                    24,
                )
                .expect("spawn + attach"),
            );
            let (collected, t) = drain(&pane);
            until(&collected, Duration::from_secs(10), |c| c.ends_with(b"R"));
            let mut w = pane.writer().unwrap();
            for chunk in payload.chunks(37) {
                w.write_all(chunk).unwrap();
            }
            assert_eq!(wait_within(&pane, Duration::from_secs(15)), Ok(0));
            t.join().unwrap();
            // A holder that could not escape the runner's cgroup prints its
            // in-band warning first; everything after it is the child's.
            let mut expected = pane
                .unprotected()
                .map(unprotected_notice)
                .unwrap_or_default();
            expected.extend_from_slice(b"R");
            expected.extend_from_slice(&payload);
            assert_eq!(
                *collected.lock().unwrap(),
                expected,
                "the child's PTY output reached DaemonPaneIo::output byte-identical"
            );
            assert_eq!(
                std::fs::read(&got_in).unwrap(),
                payload,
                "input reached the child byte-identical"
            );
            pane.release(Duration::from_secs(1)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&files);
        }

        /// Review r1, finding 5: after an in-place holder upgrade (plan Phase
        /// 8) the pane's pump reattaches to the SUCCESSOR, and the pane's
        /// holder pid follows it — so a verified terminate and every notice
        /// name the holder actually serving the pane. Input and the child's
        /// exit still flow through the same `DaemonPaneIo`.
        #[test]
        fn pty_holder_daemon_pane_follows_an_upgraded_holder() {
            let dir = pane_dir("upg");
            let pane_id = PaneId::new("upg").unwrap();
            let pane = Arc::new(
                DaemonPaneIo::spawn(
                    &holder(),
                    &dir,
                    &pane_id,
                    &sh("stty -echo; printf UP; read x; echo \"got:$x\"; exit 3"),
                    80,
                    24,
                )
                .expect("spawn + attach"),
            );
            let (collected, t) = drain(&pane);
            until(&collected, Duration::from_secs(10), |c| contains(c, b"UP"));
            let before = pane.holder_pid();
            let outcome = qontinui_pty_holder::client::connect(
                &dir,
                &pane_id,
                Instant::now() + Duration::from_secs(10),
            )
            .expect("handshake")
            .prepare_upgrade(Instant::now() + Duration::from_secs(60))
            .expect("prepare_upgrade answered");
            let qontinui_pty_holder::client::UpgradeOutcome::Upgraded { successor_pid, .. } =
                outcome
            else {
                panic!("expected upgraded, got {outcome:?}");
            };
            assert_ne!(successor_pid, before);
            let end = Instant::now() + Duration::from_secs(20);
            while pane.holder_pid() != successor_pid {
                assert!(
                    Instant::now() < end,
                    "the pane still names holder {} after the upgrade to {successor_pid}",
                    pane.holder_pid()
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            pane.writer().unwrap().write_all(b"after\n").unwrap();
            until(&collected, Duration::from_secs(10), |c| {
                contains(c, b"got:after")
            });
            // An adopted pane's exit code is UNKNOWN (plan D12a rule 3).
            assert!(wait_within(&pane, Duration::from_secs(10)).is_err());
            t.join().unwrap();
            pane.release(Duration::from_secs(1)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// SIGKILL the holder under a live pane: `wait` settles within a bound,
        /// with neither `DETACH_EXIT_CODE` nor a fabricated child code (it is
        /// UNKNOWN — `Err`), the tab gets a notice naming the holder, and the
        /// reader reaches EOF — nothing hangs.
        #[test]
        fn pty_holder_sigkill_of_holder_settles_wait_promptly_and_honestly() {
            let dir = pane_dir("kill");
            let pane = Arc::new(
                DaemonPaneIo::spawn(
                    &holder(),
                    &dir,
                    &PaneId::new("kill").unwrap(),
                    &sh("printf UP; exec sleep 3600"),
                    80,
                    24,
                )
                .expect("spawn + attach"),
            );
            let (collected, t) = drain(&pane);
            until(&collected, Duration::from_secs(10), |c| contains(c, b"UP"));
            let holder_pid = pane.holder_pid();
            let child_pid = pane.child_pid();
            // SAFETY: the holder pid came from this pane's own handshake.
            assert_eq!(unsafe { libc::kill(holder_pid as i32, libc::SIGKILL) }, 0);
            let started = Instant::now();
            let exit = wait_within(&pane, Duration::from_secs(5));
            assert!(started.elapsed() < Duration::from_secs(5));
            match &exit {
                Err(e) => assert!(e.contains(&holder_pid.to_string()), "{e}"),
                Ok(code) => panic!("holder death fabricated exit code {code}"),
            }
            t.join().expect("the reader reached EOF");
            assert!(
                pane.holder_loss() == Some(HolderLoss::Ended),
                "a dead holder is a holder LOSS — the waiter's cue for a tier-2 relaunch (Phase 6)"
            );
            let notice = holder_gone_notice(holder_pid, child_pid);
            assert!(
                contains(&collected.lock().unwrap(), &notice),
                "the tab names the holder: {:?}",
                String::from_utf8_lossy(&collected.lock().unwrap())
            );
            pane.release(Duration::from_millis(100)).unwrap();
            // The holder's death hung up the child's PTY; make sure either way.
            if alive(child_pid) {
                // SAFETY: the child pid came from this pane's own attach reply.
                unsafe {
                    libc::kill(child_pid as i32, libc::SIGKILL);
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// N pane lifecycles release every pane thread. A holder-backed pane
        /// runs two threads of its own — `pty-holder-ctl-*` and
        /// `pty-holder-pump-*` — and each owns a clone of the pane's
        /// `control` and `link` `Arc`s. So the strong count those handles
        /// report, beyond the struct's own, IS the number of pane threads
        /// still alive, counted per pane and immune to every other test
        /// spawning threads in this process (a process-wide thread count, or
        /// a `/proc/self/task` name census, is neither: comm names truncate
        /// to 15 bytes and the other holder tests use the same names).
        ///
        /// Field evidence this pins (plan
        /// `2026-11-17-runner-thread-growth-is-open-pane-accumulation-not-a-leak`):
        /// runner threads on the Linux fleet boxes were a flat base plus 4
        /// per OPEN holder pane (2 per in-process pane on Windows), and fell
        /// when a pane closed.
        ///
        /// Two checks, so both exit paths are pinned:
        /// * after the child EXITS and before `release`, each pane must fall
        ///   back to the struct's own reference alone. That is the pump's own
        ///   exit handling: it closes the control queue on `Exit` (or on a
        ///   final end of stream), which ends the control thread. `release` and `Drop` also
        ///   close the queue, so only this pre-release check sees that path
        ///   regress;
        /// * after `release` and drop, no pane-thread reference may remain.
        #[test]
        fn pty_holder_n_lifecycles_release_their_pane_threads() {
            use std::sync::Weak;
            const LIFECYCLES: usize = 12;
            let mut handles: Vec<(Weak<ControlQueue>, Weak<dyn HolderLink>)> = Vec::new();
            let mut dirs = Vec::new();
            // The child has exited: both pane threads must end on their own,
            // BEFORE `release`, leaving only the struct's reference (1, 1).
            let threads_end_on_exit =
                |ctl: &Weak<ControlQueue>, link: &Weak<dyn HolderLink>, pane: &str| {
                    let refs = || (Weak::strong_count(ctl), Weak::strong_count(link));
                    let end = Instant::now() + Duration::from_secs(10);
                    while refs() != (1, 1) && Instant::now() < end {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    assert_eq!(
                        refs(),
                        (1, 1),
                        "pane {pane}: (control, link) strong counts after the child \
                         exited, before release: a pane thread did not end on exit"
                    );
                };

            // Guard pane, first: its child blocks on `read`, so both pane
            // threads are provably alive when the counts are read. 3 = the
            // struct + the control thread + the pump. This is what makes the
            // final zero non-vacuous: the handles DO see live pane threads.
            {
                let dir = pane_dir("thr-guard");
                let pane = Arc::new(
                    DaemonPaneIo::spawn(
                        &holder(),
                        &dir,
                        &PaneId::new("thr-guard").unwrap(),
                        &sh("stty -echo; printf UP; read x; exit 0"),
                        80,
                        24,
                    )
                    .expect("spawn + attach"),
                );
                let (collected, t) = drain(&pane);
                until(&collected, Duration::from_secs(10), |c| contains(c, b"UP"));
                let ctl = Arc::downgrade(&pane.control);
                let link = Arc::downgrade(&pane.link);
                assert_eq!(
                    Weak::strong_count(&ctl),
                    3,
                    "control held by the struct, the control thread and the pump"
                );
                assert_eq!(
                    Weak::strong_count(&link),
                    3,
                    "link held by the struct, the control thread and the pump"
                );
                // `writer()` clones `link`, so it is taken only after the count.
                {
                    let mut w = pane.writer().unwrap();
                    w.write_all(b"go\r").unwrap();
                }
                assert_eq!(wait_within(&pane, Duration::from_secs(10)), Ok(0));
                t.join().expect("the reader reached EOF");
                threads_end_on_exit(&ctl, &link, "thr-guard");
                pane.release(Duration::from_secs(1)).unwrap();
                drop(pane);
                handles.push((ctl, link));
                dirs.push(dir);
            }

            for i in 0..LIFECYCLES {
                let tag = format!("thr-{i}");
                let dir = pane_dir(&tag);
                let pane = Arc::new(
                    DaemonPaneIo::spawn(
                        &holder(),
                        &dir,
                        &PaneId::new(&tag).unwrap(),
                        &sh("printf UP; exit 0"),
                        80,
                        24,
                    )
                    .expect("spawn + attach"),
                );
                let (_collected, t) = drain(&pane);
                let (ctl, link) = (Arc::downgrade(&pane.control), Arc::downgrade(&pane.link));
                assert_eq!(wait_within(&pane, Duration::from_secs(10)), Ok(0));
                t.join().expect("the reader reached EOF");
                threads_end_on_exit(&ctl, &link, tag.as_str());
                handles.push((ctl, link));
                pane.release(Duration::from_secs(1)).unwrap();
                drop(pane);
                dirs.push(dir);
            }

            // Every pane is released and dropped; only a still-running pane
            // thread can hold a strong reference now. (`wait_within`'s
            // helper thread may hold a pane `Arc` for an instant after it
            // sends; the poll absorbs that.)
            let live_refs = || -> usize {
                handles
                    .iter()
                    .map(|(c, l)| Weak::strong_count(c) + Weak::strong_count(l))
                    .sum()
            };
            let end = Instant::now() + Duration::from_secs(10);
            while live_refs() > 0 && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(
                live_refs(),
                0,
                "{} pane-thread references still alive across {} pane lifecycles \
                 — a pty-holder-ctl or pty-holder-pump thread outlived its pane",
                live_refs(),
                LIFECYCLES + 1
            );
            for dir in dirs {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }

        /// `release` without `kill` detaches: `wait` reports the detach code,
        /// the child keeps running in its holder, and a FRESH `DaemonPaneIo`
        /// reattaches at the offset the first one reached — input still reaches
        /// the same child. A reattach that knows its holder is unprotected says
        /// so in-band. `kill` then ends the child with a real (signal) exit.
        #[test]
        fn pty_holder_detach_leaves_child_alive_and_a_fresh_pane_reattaches() {
            let dir = pane_dir("re");
            let id = PaneId::new("re").unwrap();
            let first = Arc::new(
                DaemonPaneIo::spawn(
                    &holder(),
                    &dir,
                    &id,
                    &sh("stty -echo && printf READY; exec cat"),
                    80,
                    24,
                )
                .expect("spawn + attach"),
            );
            let child_pid = first.child_pid();
            let (c1, t1) = drain(&first);
            // Write only once echo is off. Input that lands before `stty -echo`
            // is echoed by the tty AND printed again by `cat`; the first pane
            // then detaches at the echo and the reattach correctly receives
            // cat's copy, which reads as a duplicate replay.
            until(&c1, Duration::from_secs(10), |c| contains(c, b"READY"));
            first.writer().unwrap().write_all(b"one\r").unwrap();
            // cat's own line (ICRNL in, ONLCR out), not a bare "one" an
            // unprotected notice's free text could contain.
            until(&c1, Duration::from_secs(10), |c| contains(c, b"one\r\n"));
            first.release(Duration::from_secs(2)).unwrap();
            assert_eq!(first.detach_outcome(), DetachOutcome::Queued);
            assert_eq!(
                wait_within(&first, Duration::from_secs(5)),
                Ok(DETACH_EXIT_CODE)
            );
            t1.join().unwrap();
            assert!(
                first.holder_loss().is_none(),
                "a detach is never a holder loss: nothing may relaunch a live session (Phase 6)"
            );
            let offset = first.stream_offset();
            std::thread::sleep(Duration::from_millis(200));
            assert!(alive(child_pid), "detach must leave the child running");

            let second = Arc::new(
                DaemonPaneIo::attach_existing(&dir, &id, Some(offset), Some((80, 24)))
                    .expect("reattach"),
            );
            assert_eq!(second.child_pid(), child_pid, "the SAME child");
            assert_eq!(
                second.stream_offset(),
                offset,
                "resumes where the first left off"
            );
            // The adoption measured the holder's cgroup itself, and what it
            // recorded agrees with a fresh read of the same holder.
            let shares = holder_shares_runner_unit_cgroup(second.holder_pid());
            assert!(shares.is_some(), "a live holder's cgroup reads");
            assert!(second.cgroup_measured());
            assert_eq!(second.unprotected().is_some(), shares == Some(true));
            let (c2, t2) = drain(&second);
            second.writer().unwrap().write_all(b"two\r").unwrap();
            until(&c2, Duration::from_secs(10), |c| contains(c, b"two"));
            // cat's echoed line, as above: an unprotected notice pushed on
            // adoption may itself contain the bare word.
            assert!(
                !contains(&c2.lock().unwrap(), b"one\r\n"),
                "no duplicate replay"
            );
            second.release(Duration::from_secs(2)).unwrap();
            assert_eq!(
                wait_within(&second, Duration::from_secs(5)),
                Ok(DETACH_EXIT_CODE)
            );
            t2.join().unwrap();

            let why = Unprotected::Cgroup {
                fallback_reason: None,
            };
            let third = Arc::new(
                DaemonPaneIo::attach(
                    &dir,
                    &id,
                    Some(second.stream_offset()),
                    Protection::Known(Some(why.clone())),
                    None,
                )
                .expect("reattach again"),
            );
            assert_eq!(third.unprotected(), Some(&why));
            let (c3, t3) = drain(&third);
            until(&c3, Duration::from_secs(5), |c| {
                c.starts_with(&unprotected_notice(&why))
            });
            third.kill(Duration::from_secs(2)).unwrap();
            assert_eq!(
                wait_within(&third, Duration::from_secs(10)),
                Ok(SIGNAL_EXIT_CODE),
                "kill ends the child; its signal exit is LocalPty's 1, not the detach code"
            );
            t3.join().unwrap();
            assert!(
                third.holder_loss().is_none(),
                "a kill is never a holder loss (Phase 6)"
            );
            third.release(Duration::from_secs(1)).unwrap();
            let end = Instant::now() + Duration::from_secs(5);
            while alive(child_pid) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(!alive(child_pid), "kill ended the child");
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Review finding 4: a fresh spawn's first attach starts at the
        /// stream's first byte. The child writes ~200 KB — over three times
        /// the holder's 64 KiB fresh-consumer tail — and only THEN is the pane
        /// attached (through the same `attach_fresh` `spawn` uses): its first
        /// bytes still arrive, with no loss marker. Also pins finding 3: the
        /// pane's output queue is the bounded one.
        #[test]
        fn pty_holder_fresh_spawn_attach_delivers_output_written_before_it() {
            let dir = pane_dir("fresh");
            let files = pane_dir("freshf");
            std::fs::create_dir_all(&files).unwrap();
            let done = files.join("done");
            let id = PaneId::new("fresh").unwrap();
            let script = format!(
                "printf START; head -c 200000 /dev/zero | tr '\\0' x; printf END; : > '{}'; exec sleep 3600",
                done.display()
            );
            let spawned =
                spawn_pane_holder(&holder(), &dir, &id, &sh(&script).to_holder_spec(80, 24))
                    .expect("holder spawn");
            let end = Instant::now() + Duration::from_secs(10);
            while !done.exists() {
                assert!(Instant::now() < end, "the child never finished writing");
                std::thread::sleep(Duration::from_millis(10));
            }
            // Let the holder's reader move the PTY's last bytes into its ring.
            std::thread::sleep(Duration::from_millis(300));
            let pane = Arc::new(
                DaemonPaneIo::attach_fresh(&dir, &id, spawned.unprotected.clone()).expect("attach"),
            );
            spawned.reap_in_background();
            assert_eq!(pane.out.capacity(), Some(OUTPUT_QUEUE_CHUNKS));
            let (collected, t) = drain(&pane);
            until(&collected, Duration::from_secs(10), |c| contains(c, b"END"));
            let got = collected.lock().unwrap().clone();
            assert!(
                contains(&got, b"STARTxxxx"),
                "the child's first output was dropped: {:?}",
                String::from_utf8_lossy(&got[..got.len().min(200)])
            );
            assert!(
                !contains(&got, b"were lost"),
                "no loss: the ring held it all"
            );
            pane.kill(Duration::from_secs(5)).unwrap();
            assert_eq!(
                wait_within(&pane, Duration::from_secs(10)),
                Ok(SIGNAL_EXIT_CODE)
            );
            t.join().unwrap();
            pane.release(Duration::from_secs(1)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&files);
        }

        /// Review finding 1 (and round 2, N2): neither a zero-size resize nor
        /// a connection that ends while the holder is alive ends the pane. The resize is
        /// clamped; the dropped connection is reattached at the last offset —
        /// no loss marker, no "holder gone", input still reaches the SAME
        /// child — and only a real kill ends it.
        #[test]
        fn pty_holder_dropped_connection_with_a_live_holder_reattaches() {
            let dir = pane_dir("drop");
            let pane = Arc::new(
                DaemonPaneIo::spawn(
                    &holder(),
                    &dir,
                    &PaneId::new("drop").unwrap(),
                    &sh("stty -echo; exec cat"),
                    80,
                    24,
                )
                .expect("spawn + attach"),
            );
            let (collected, t) = drain(&pane);
            pane.resize(0, 0).unwrap();
            pane.writer().unwrap().write_all(b"one\r").unwrap();
            until(&collected, Duration::from_secs(10), |c| contains(c, b"one"));
            assert!(
                !pane.out.is_finished(),
                "a zero resize must not end the pane"
            );

            // Round 2, N2: input written the instant the attached connection
            // drops is NOT refused — it rides the pane's own input connection,
            // which the attached connection's reattach does not touch.
            pane.link.abort_connection();
            pane.writer()
                .unwrap()
                .write_all(b"two\r")
                .expect("input is accepted while the attached connection reattaches");
            until(&collected, Duration::from_secs(15), |c| contains(c, b"two"));
            assert!(
                !pane.out.is_finished(),
                "a dropped connection is not a holder death"
            );
            let text = String::from_utf8_lossy(&collected.lock().unwrap()).to_string();
            assert!(!text.contains("is gone"), "{text:?}");
            assert!(
                !text.contains("were lost"),
                "a reattach at the offset loses nothing: {text:?}"
            );
            assert!(alive(pane.child_pid()));

            pane.kill(Duration::from_secs(5)).unwrap();
            assert_eq!(
                wait_within(&pane, Duration::from_secs(10)),
                Ok(SIGNAL_EXIT_CODE)
            );
            t.join().unwrap();
            pane.release(Duration::from_secs(1)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Review finding 2: a child that never reads its stdin plus a paste
        /// far larger than every buffer between us: `kill` still lands (on a
        /// fresh connection, and the holder's dispatch is not stuck behind a
        /// PTY write), `wait` settles with the real signal exit, and the
        /// blocked paste returns instead of hanging.
        #[test]
        fn pty_holder_kill_lands_while_a_big_paste_is_blocked() {
            let dir = pane_dir("paste");
            let pane = Arc::new(
                DaemonPaneIo::spawn(
                    &holder(),
                    &dir,
                    &PaneId::new("paste").unwrap(),
                    &sh("printf UP; exec sleep 3600"),
                    80,
                    24,
                )
                .expect("spawn + attach"),
            );
            let (collected, t) = drain(&pane);
            until(&collected, Duration::from_secs(10), |c| contains(c, b"UP"));
            let paster = {
                let pane = pane.clone();
                std::thread::spawn(move || {
                    let paste = vec![b'x'; 16 * 1024 * 1024];
                    pane.writer().unwrap().write_all(&paste)
                })
            };
            std::thread::sleep(Duration::from_millis(1500));
            assert!(
                !paster.is_finished(),
                "the paste should be blocked on a child that never reads"
            );

            let started = Instant::now();
            pane.kill(Duration::from_secs(5))
                .expect("kill lands despite the blocked paste");
            assert!(started.elapsed() < Duration::from_secs(5));
            assert_eq!(
                wait_within(&pane, Duration::from_secs(10)),
                Ok(SIGNAL_EXIT_CODE)
            );
            t.join().unwrap();

            let end = Instant::now() + Duration::from_secs(20);
            while !paster.is_finished() {
                assert!(
                    Instant::now() < end,
                    "the blocked paste never returned after the kill"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = paster.join();
            pane.release(Duration::from_secs(1)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }

        // ---- Phase 2b: the attach restore payload (plan D14) -------------

        /// More output than the holder's ring holds, so every mode the child
        /// set before it has LEFT the ring — the case D14 exists for.
        const PAST_THE_RING: usize = qontinui_pty_holder::spec::DEFAULT_RING_CAPACITY + 512 * 1024;

        /// The fresh-consumer tail an `attach(None)` replays.
        const TAIL: usize = qontinui_pty_holder::protocol::ATTACH_TAIL_BYTES as usize;

        /// `sh` that runs `prefix`, then writes [`PAST_THE_RING`] bytes of
        /// `x`, then `suffix`, then idles in `cat` (which a `kill` ends).
        fn past_the_ring(prefix: &str, suffix: &str) -> String {
            format!(
                "stty -echo; printf '{prefix}'; head -c {PAST_THE_RING} /dev/zero | tr '\\0' x; \
                 printf '{suffix}'; exec cat"
            )
        }

        /// Spawn `script` in a holder at 80×24, let the first pane consume its
        /// output until `marker`, then DETACH it (the holder and child keep
        /// running) — the state a runner restart leaves behind.
        fn spawn_then_detach(tag: &str, script: &str, marker: &[u8]) -> (PathBuf, PaneId) {
            let dir = pane_dir(tag);
            let id = PaneId::new(tag).unwrap();
            let first = Arc::new(
                DaemonPaneIo::spawn(&holder(), &dir, &id, &sh(script), 80, 24)
                    .expect("spawn + attach"),
            );
            let (c, t) = drain(&first);
            until(&c, Duration::from_secs(60), |c| contains(c, marker));
            first.release(Duration::from_secs(2)).unwrap();
            t.join().unwrap();
            (dir, id)
        }

        /// Reattach a FRESH consumer (a restarted runner's) at 80×24 and
        /// collect until `done`.
        fn reattach_fresh(
            dir: &Path,
            id: &PaneId,
            done: impl Fn(&[u8]) -> bool,
        ) -> (Arc<DaemonPaneIo>, Vec<u8>) {
            let pane = Arc::new(
                DaemonPaneIo::attach_existing(dir, id, None, Some((80, 24)))
                    .expect("fresh reattach"),
            );
            let (c, t) = drain(&pane);
            until(&c, Duration::from_secs(20), done);
            // Everything after `done` that is already on its way.
            std::thread::sleep(Duration::from_millis(200));
            let bytes = strip_unprotected_notice(&pane, c.lock().unwrap().clone());
            pane.kill(Duration::from_secs(2)).unwrap();
            let _ = wait_within(&pane, Duration::from_secs(10));
            t.join().unwrap();
            (pane, bytes)
        }

        /// An adopted holder that could not escape the runner's cgroup (a
        /// self-hosted CI runner's job cgroup, say) gets the in-band
        /// unprotected notice pushed BEFORE the replayed stream. It is the
        /// pane's own local frame, not envelope or tail, so the envelope
        /// tests drop it here — after asserting it is exactly a prefix.
        fn strip_unprotected_notice(pane: &DaemonPaneIo, bytes: Vec<u8>) -> Vec<u8> {
            match pane.unprotected() {
                None => bytes,
                Some(why) => {
                    let notice = unprotected_notice(why);
                    assert!(
                        bytes.starts_with(&notice),
                        "an unprotected pane's notice comes before the stream"
                    );
                    bytes[notice.len()..].to_vec()
                }
            }
        }

        /// The DRAFT's attach (no envelope): the bare ring tail a fresh
        /// consumer would have been fed, and the stream end it reached.
        fn bare_tail(dir: &Path, id: &PaneId) -> (Vec<u8>, u64) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut s = connect(dir, id, deadline)
                .and_then(|c| c.attach(None, deadline))
                .expect("bare attach");
            let end = s.info.end_offset;
            let mut bytes = Vec::new();
            let mut next = s.info.start_offset;
            while next < end {
                match s.reader.next_event(Some(deadline)).expect("bare read") {
                    Some(Event::Output { offset, bytes: b }) => {
                        assert_eq!(offset, next, "the bare tail is contiguous");
                        next += b.len() as u64;
                        bytes.extend_from_slice(&b);
                    }
                    Some(Event::Synthetic { .. }) => panic!("a bare attach got a synthetic frame"),
                    Some(_) => {}
                    None => break,
                }
            }
            (bytes, end)
        }

        fn grid_of(bytes: &[u8]) -> crate::terminal::grid::Grid {
            let mut grid = crate::terminal::grid::Grid::new(80, 24);
            let mut parser = vte::Parser::new();
            grid.feed(&mut parser, bytes);
            grid
        }

        /// Characters a consumer would print while on the PRIMARY screen.
        fn prints_on_primary(bytes: &[u8]) -> usize {
            struct Screens {
                alt: bool,
                primary_prints: usize,
            }
            impl vte::Perform for Screens {
                fn print(&mut self, _c: char) {
                    if !self.alt {
                        self.primary_prints += 1;
                    }
                }
                fn csi_dispatch(
                    &mut self,
                    params: &vte::Params,
                    intermediates: &[u8],
                    _ignore: bool,
                    action: char,
                ) {
                    if intermediates == b"?" && matches!(action, 'h' | 'l') {
                        for p in params.iter().flatten() {
                            if matches!(*p, 47 | 1047 | 1049) {
                                self.alt = action == 'h';
                            }
                        }
                    }
                }
            }
            let mut s = Screens {
                alt: false,
                primary_prints: 0,
            };
            vte::Parser::new().advance(&mut s, bytes);
            s.primary_prints
        }

        fn count(hay: &[u8], needle: &[u8]) -> usize {
            hay.windows(needle.len()).filter(|w| *w == needle).count()
        }

        fn after<'a>(hay: &'a [u8], marker: &[u8]) -> &'a [u8] {
            let at = hay
                .windows(marker.len())
                .position(|w| w == marker)
                .expect("marker present");
            &hay[at + marker.len()..]
        }

        /// Phase 2b test (1): the child sets bracketed paste, then writes more
        /// than a ring's worth. A fresh consumer reattached into a new `Grid`
        /// serves `bracketed_paste() == true` — and the restored title. The
        /// draft's bare tail does not: that is the failure this test pins.
        #[test]
        fn pty_holder_attach_restores_bracketed_paste_past_the_ring() {
            let script = past_the_ring("\\033]2;restored-title\\007\\033[?2004h", "DONE");
            let (dir, id) = spawn_then_detach("bp", &script, b"DONE");

            let (bare, _) = bare_tail(&dir, &id);
            assert!(
                !grid_of(&bare).bracketed_paste(),
                "the ?2004h has left the ring: the bare tail alone cannot restore it"
            );

            let (pane, got) = reattach_fresh(&dir, &id, |c| {
                contains(c, b"DONE") && contains(after(c, b"DONE"), b"\x1b[?2004h")
            });
            let grid = grid_of(&got);
            assert!(grid.bracketed_paste(), "the postamble restored DEC 2004");
            assert_eq!(
                grid.title(),
                Some("restored-title"),
                "the preamble restored the title"
            );
            assert_eq!(
                pane.restored().and_then(|r| r.title.as_deref()),
                Some("restored-title"),
                "the title is also attach metadata"
            );
            assert_eq!(
                pane.restored().and_then(|r| r.cwd.as_deref()),
                Some("/tmp"),
                "no OSC 7 was emitted: the cwd is the child's spawn directory"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Phase 2b test (2): the same for `?1049h` — the reattached consumer
        /// is on the alternate screen, and the tail never landed on the
        /// primary one (the preamble selected the buffer BEFORE the first tail
        /// byte). The draft's bare tail prints every byte onto the primary
        /// screen.
        #[test]
        fn pty_holder_attach_restores_the_alternate_screen_before_the_tail() {
            let script = past_the_ring("\\033[?1049h", "DONE");
            let (dir, id) = spawn_then_detach("alt", &script, b"DONE");

            let (bare, _) = bare_tail(&dir, &id);
            assert!(
                prints_on_primary(&bare) >= TAIL - 4,
                "the bare tail lands on the primary screen"
            );

            let (_pane, got) = reattach_fresh(&dir, &id, |c| contains(c, b"DONE"));
            assert!(got.starts_with(b"\x1b[?1049h"), "the preamble comes first");
            assert_eq!(
                prints_on_primary(&got),
                0,
                "no tail byte landed on the primary screen"
            );
            assert!(grid_of(&got).snapshot().alt_screen);
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Phase 2b test (3): the synthesized bytes never contain `?2026`, and
        /// a tail that ENDS inside an open `?2026h` still emits within
        /// `SYNC_FLUSH_TIME_CAP` through the reader's `SyncFrameCoalescer` — the
        /// postamble opens no block and closes none, so the bound that already
        /// covers an unclosed block covers this one. The "never `?2026`" half
        /// also passed on the first draft of this phase (its postamble never
        /// carried one either): it is a regression guard, not a reproduction.
        #[test]
        fn pty_holder_attach_tail_inside_an_open_2026_still_emits_within_the_cap() {
            use crate::terminal::session::{next_reader_event, ReaderEvent, SyncFrameCoalescer};
            let script = past_the_ring("\\033[?2004h", "\\033[?2026hFRAME");
            let (dir, id) = spawn_then_detach("sync", &script, b"FRAME");

            let pane = Arc::new(
                DaemonPaneIo::attach_existing(&dir, &id, None, Some((80, 24)))
                    .expect("fresh reattach"),
            );
            let mut chunks = pane.output().expect("output");

            // The session reader's pipeline, driven by its real receive step:
            // feed the grid, then the coalescer with the grid's post-feed sync
            // state, one chunk at a time. The child has gone quiet inside the
            // open block and the pane stays attached, so nothing but the
            // frame's own deadline can end the wait.
            let mut grid = crate::terminal::grid::Grid::new(80, 24);
            let mut parser = vte::Parser::new();
            let mut coalescer = SyncFrameCoalescer::new();
            let mut emitted: Vec<u8> = Vec::new();
            let mut got: Vec<u8> = Vec::new();
            let mut flushed = false;
            let give_up = Instant::now() + Duration::from_secs(20);
            // A slow box can split the tail across two deadlines.
            while !(flushed && contains(after(&emitted, b"FRAME"), b"\x1b[?2004h")) {
                assert!(
                    Instant::now() < give_up,
                    "the held frame never flushed; got {:?}",
                    String::from_utf8_lossy(&got)
                );
                // Before the block opens nothing is held, so the step would
                // wait without a bound: bound it here instead.
                let event = if coalescer.deadline().is_some() {
                    next_reader_event(&mut chunks, &coalescer)
                } else {
                    match chunks.recv_timeout(Duration::from_secs(20)) {
                        Ok(chunk) => ReaderEvent::Chunk(chunk),
                        Err(e) => panic!("no further output before the block opened: {e}"),
                    }
                };
                match event {
                    ReaderEvent::Chunk(chunk) => {
                        grid.feed(&mut parser, &chunk);
                        coalescer.feed(&chunk, got.len() as u64, grid.sync_output(), |d, _| {
                            emitted.extend_from_slice(d)
                        });
                        assert!(
                            flushed || !contains(&emitted, b"FRAME"),
                            "the open block is held until its deadline"
                        );
                        got.extend_from_slice(&chunk);
                    }
                    ReaderEvent::DeadlinePassed => {
                        coalescer.flush_remaining(|d, _| emitted.extend_from_slice(d));
                        flushed = contains(&emitted, b"FRAME");
                    }
                    ReaderEvent::Closed => panic!("the pane is still attached"),
                }
            }
            let got = strip_unprotected_notice(&pane, got);
            assert_eq!(
                count(&got, b"\x1b[?2026"),
                1,
                "only the child's own ?2026h: nothing synthesized opens or closes a block"
            );
            pane.kill(Duration::from_secs(2)).unwrap();
            let _ = wait_within(&pane, Duration::from_secs(10));
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Phase 2b test (4): synthetic frames are displayed but leave the
        /// stream offset alone and raise no loss marker — the pane's offset
        /// ends exactly at the holder's, and the bytes delivered are the tail
        /// plus exactly the synthesized ones.
        #[test]
        fn pty_holder_attach_synthetic_frames_leave_the_offset_alone() {
            let script = past_the_ring("\\033[?2004h\\033[?1049h", "DONE");
            let (dir, id) = spawn_then_detach("off", &script, b"DONE");
            let (tail, end) = bare_tail(&dir, &id);

            let pane = Arc::new(
                DaemonPaneIo::attach_existing(&dir, &id, None, Some((80, 24)))
                    .expect("fresh reattach"),
            );
            let start = end - TAIL as u64;
            // Only a BOUND before the drain: `attach_existing` starts the pump
            // at once, and `PaneOutput::push_output` (pane_output.rs) advances
            // the offset when a chunk is QUEUED, not when it is drained — so
            // under load the pump may already have queued a holder frame
            // here. The exact checks below run after the drain, when the race
            // window has closed.
            let at_attach = pane.stream_offset();
            assert!(
                start <= at_attach && at_attach <= end,
                "the offset at attach ({at_attach}) lies in the tail [{start}, {end}] \
                 (the pump may already have queued a frame)"
            );
            let (c, t) = drain(&pane);
            let synthetic = b"\x1b[?1049h".len() + b"\x1b[?2004h".len();
            let notice_len = pane
                .unprotected()
                .map_or(0, |w| unprotected_notice(w).len());
            until(&c, Duration::from_secs(20), |c| {
                c.len() >= notice_len + TAIL + synthetic
            });
            std::thread::sleep(Duration::from_millis(200));
            let got = strip_unprotected_notice(&pane, c.lock().unwrap().clone());
            assert_eq!(
                pane.stream_offset(),
                end,
                "the offset counts stream bytes only — the synthetic ones moved it nowhere"
            );
            assert_eq!(
                got.len(),
                TAIL + synthetic,
                "the tail plus exactly the envelope"
            );
            assert!(got.starts_with(b"\x1b[?1049h") && got.ends_with(b"DONE\x1b[?2004h"));
            // Byte-exact: the stream part of what the pane delivered, between
            // the 8-byte `?1049h` preamble and the 8-byte `?2004h` postamble,
            // is exactly the tail the holder serves. The tail is uniform `x`
            // ending in `DONE`, so this pins the envelope boundaries; where the
            // tail STARTS is pinned only jointly with the exact length, the
            // `ends_with` and the `offset == end` checks above — keep all four.
            let stream = &got[b"\x1b[?1049h".len()..got.len() - b"\x1b[?2004h".len()];
            assert_eq!(tail.len(), TAIL, "the bare tail is one full tail");
            let first_diff = stream.iter().zip(tail.iter()).position(|(a, b)| a != b);
            assert!(
                stream == &tail[..],
                "the delivered stream bytes are exactly the holder's tail \
                 (stream {} bytes, tail {} bytes, first difference at {first_diff:?})",
                stream.len(),
                tail.len()
            );
            assert!(
                !contains(&got, b"were lost here"),
                "no loss marker: nothing was lost"
            );
            pane.kill(Duration::from_secs(2)).unwrap();
            let _ = wait_within(&pane, Duration::from_secs(10));
            t.join().unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Phase 2b test (5): a reattach at the size the PTY ALREADY has still
        /// delivers a size change to the child (a same-size resize raises no
        /// `SIGWINCH`): the child's WINCH trap fires and reads the true size.
        #[test]
        fn pty_holder_attach_at_an_unchanged_size_still_resizes_the_child() {
            let script = "stty -echo; trap 'printf \"WINCH:%s;\" \"$(stty size)\"' WINCH; \
                          printf READY; while :; do sleep 0.05; done";
            let (dir, id) = spawn_then_detach("winch", script, b"READY");
            let (_pane, got) = reattach_fresh(&dir, &id, |c| contains(c, b"WINCH:24 80;"));
            assert!(contains(&got, b"WINCH:24 80;"), "ends at the true size");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
