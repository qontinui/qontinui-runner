//! Attach-deadline reaper for REMOTE-created terminals (TARGET role).
//!
//! Plan `2026-09-23-remote-create-residuals-after-coord-registration-confirm`,
//! Phase 1.
//!
//! A remote create enqueues its `terminal_created` reply on the relay writer.
//! `deliver_create_reply` (`backend_relay.rs`) closes the terminal when that
//! enqueue fails, but an enqueue that returned `Ok(())` can still be discarded
//! when relay teardown aborts the writer task afterwards. The source then never
//! learns the terminal's id, its create grant is spent, and the PTY lives and
//! heartbeats in coord forever with no one ever attaching.
//!
//! This module closes that gap: every admitted remote create is ARMED with a
//! deadline; an attach grant bound to the terminal records it as EVER attached;
//! a terminal still never-attached at the deadline is closed through the same
//! `TerminalManager::close` the create path's own cleanup uses (whose exit hook
//! closes the confirmed coord session).
//!
//! "Ever attached", not "currently attached": a source that attached and then
//! detached (window closed, to reattach later) still owns the terminal, so the
//! current-binding view (`RemoteAttachGrants::grants_bound_to`) is the wrong
//! predicate and is deliberately not consulted.
//!
//! Only an attach-GRANT bind counts as ownership. A remote-created terminal is
//! created for the remote source; someone typing into it in this runner's own
//! UI does not bind a grant and does not keep it alive past the deadline.
//!
//! ## A live `claude` is never reaped (m5-2)
//!
//! Plan `2026-10-28-one-session-lifecycle-authority`, Phase 14 (architecture
//! R0a, item m5-2). Before closing a due terminal, the reaper probes its pane
//! with the graceful-exit primitive's own probe (`probe_claude_under`). This
//! matters because the deadline is about the SOURCE never attaching, which says
//! nothing about what runs in the pane. A remote create opens a bare shell. If
//! someone has since started `claude` in it (say, typed into it in this
//! runner's own UI), the pane is now a live session, and a close is a kill.
//!
//! * no `claude` in the pane → a bare shell, reaped exactly as before;
//! * a live `claude` → [`CloseOutcome::Held`]: left running and reported,
//!   never killed;
//! * a pane whose processes cannot be read, or that has no local pid → also
//!   held, because a `claude` cannot be ruled out ("unprovable").
//!
//! A held terminal is not re-armed. From architecture R6-4, such a pane goes
//! through the lifecycle Closer's guard instead.
//!
//! Time is MONOTONIC (`tokio::time::Instant`) throughout, so a wall-clock step
//! can neither reap early nor make the scheduled sweep miss its row.
//! The decision is the pure [`decide`]; the table and the sweep are thin
//! wrappers so the whole rule is testable without a `TerminalManager`.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
use tracing::{debug, info, warn};

/// How long a remote-created terminal may go without ANY attach before it is
/// reaped.
///
/// Sized against the one bound coord fixes fleet-wide — the create grant's TTL
/// (`CREATE_GRANT_TTL_SECS` = 900 s, qontinui-coord
/// `crates/coord/src/jwt.rs:113`) — plus margin, rather than against the
/// source-side windows (`SESSION_VISIBILITY_ATTEMPTS` × retry and
/// `GRANT_LEARN_WINDOW` in `commands/remote_attach.rs`), which on the SOURCE
/// are another machine's build and so cannot be trusted from here. A 20-minute
/// orphan PTY costs far less than reaping a legitimate slow attach.
pub const REMOTE_CREATE_ATTACH_DEADLINE: Duration = Duration::from_secs(20 * 60);

/// Coord's create-grant TTL, mirrored for the sizing test only. The authority
/// is qontinui-coord `crates/coord/src/jwt.rs:113` `CREATE_GRANT_TTL_SECS`.
#[cfg(test)]
const COORD_CREATE_GRANT_TTL_SECS: u64 = 900;

/// Why a reap happened — the `reason` field of its log line.
const REAP_REASON: &str = "no_attach_before_deadline";

/// What the reaper does with one armed terminal at time `now`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapDecision {
    /// A source attached at some point — the terminal is owned; disarm it.
    Keep,
    /// Never attached and the deadline has not passed yet.
    Wait,
    /// Never attached and the deadline has passed — close it.
    Reap,
}

/// The whole rule, pure.
pub fn decide(
    created_at: Instant,
    ever_attached: bool,
    now: Instant,
    deadline: Duration,
) -> ReapDecision {
    if ever_attached {
        ReapDecision::Keep
    } else if now.saturating_duration_since(created_at) >= deadline {
        ReapDecision::Reap
    } else {
        ReapDecision::Wait
    }
}

/// What a close attempt found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseOutcome {
    /// The terminal was live and is now closed.
    Closed,
    /// The terminal was already gone (it exited, or the create path closed an
    /// undeliverable reply's terminal) — nothing to reap.
    AlreadyGone,
    /// NOT closed: the pane holds a live `claude`, or one the probe could not
    /// rule out (m5-2). The terminal is left running, untouched, and reported.
    Held(HeldReason),
}

/// Why a due terminal was held rather than reaped (m5-2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldReason {
    /// A `claude` is running in the pane.
    LiveClaude { claude_pids: Vec<u32> },
    /// The pane's processes could not be read, so a `claude` cannot be ruled
    /// out — the same fail-closed reading the graceful-exit primitive takes.
    Unprovable { detail: String },
}

impl HeldReason {
    /// The `reason` field of the hold's log line.
    pub fn word(&self) -> &'static str {
        match self {
            Self::LiveClaude { .. } => "live_claude",
            Self::Unprovable { .. } => "claude_unprovable",
        }
    }
}

impl std::fmt::Display for HeldReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LiveClaude { claude_pids } => {
                write!(f, "a live claude (pids {claude_pids:?}) is in the pane")
            }
            Self::Unprovable { detail } => {
                write!(f, "a claude cannot be ruled out in the pane: {detail}")
            }
        }
    }
}

/// What the reaper does with one due terminal, given what its probe saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReapVerdict {
    /// No such terminal any more — nothing to reap.
    Gone,
    /// A bare shell — close it, as before.
    Reap,
    /// A live or unprovable `claude` — leave it running (m5-2).
    Hold(HeldReason),
}

/// PURE (m5-2): the reaper's verdict on a due terminal from its pane probe.
/// `None` means the terminal is no longer registered.
pub fn reap_verdict(probe: Option<crate::terminal::graceful_exit::ClaudeProbe>) -> ReapVerdict {
    use crate::terminal::graceful_exit::ClaudeProbe;
    match probe {
        None => ReapVerdict::Gone,
        Some(ClaudeProbe::Readable(view)) if view.subtree_claude.is_empty() => ReapVerdict::Reap,
        Some(ClaudeProbe::Readable(view)) => ReapVerdict::Hold(HeldReason::LiveClaude {
            claude_pids: view.subtree_claude.iter().map(|id| id.pid).collect(),
        }),
        Some(ClaudeProbe::Unreadable(detail)) => {
            ReapVerdict::Hold(HeldReason::Unprovable { detail })
        }
    }
}

/// One row of the table: an armed remote create, or an attach that arrived
/// before its terminal was armed.
#[derive(Debug, Clone)]
struct Armed {
    /// When the create was armed — or, for a not-yet-armed attach marker, when
    /// the attach was seen (used only to age the marker out).
    created_at: Instant,
    coord_session_id: Option<String>,
    ever_attached: bool,
    /// `false` for an attach marker whose `arm` has not arrived yet. Only
    /// armed rows are ever reaped.
    armed: bool,
    /// How many create-grant closes are ADMITTED and not yet finished
    /// ([`RemoteCreateReaper::claim_create_close`] increments it; dropping the
    /// [`CreateCloseClaim`] decrements it, whatever the close did — including a
    /// cancelled task). While it is non-zero no attach grant may bind the
    /// terminal ([`RemoteCreateReaper::bind_attach`]): a close is committed, and
    /// an attach that slipped in would be killed by it.
    ///
    /// A COUNT, not a flag (re-review findings 1a/1b): with a flag, one close's
    /// outcome had to decide whether to clear a mark another in-flight close
    /// still relied on — and whichever rule it picked either stranded the mark
    /// (nobody left to clear it) or cleared it under a close about to run.
    create_closes_in_flight: u32,
    /// Sticky: some create-grant close reported the terminal `ended` or
    /// `not_found`. Nothing may attach to it afterwards.
    closed_under_create: bool,
}

/// [`RemoteCreateReaper::bind_attach`] refused: the terminal's create grant has
/// already been admitted to close it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosingUnderCreateGrant;

impl Armed {
    /// An admitted create-grant close is in flight, or one closed the terminal.
    fn closing_under_create(&self) -> bool {
        self.create_closes_in_flight > 0 || self.closed_under_create
    }
}

/// One admitted create-grant close of one terminal: the claim
/// [`RemoteCreateReaper::claim_create_close`] hands back, and the ONLY thing
/// that ends it. Dropping it — on every return path, on a panic, and when the
/// task running the close is cancelled — decrements the in-flight count, so an
/// admitted close can never leave the terminal unattachable with nobody left
/// to clear it. [`Self::settle`] also records the close's outcome.
#[derive(Debug)]
pub struct CreateCloseClaim<'a> {
    reaper: &'a RemoteCreateReaper,
    terminal_id: String,
    closed: bool,
}

impl CreateCloseClaim<'_> {
    /// The terminal this claim is for.
    pub fn terminal_id(&self) -> &str {
        &self.terminal_id
    }

    /// End the claim with the close's outcome: `closed` when the close reported
    /// the terminal `ended` or `not_found`, which makes the terminal
    /// unattachable for good. Any other outcome only ends this claim.
    pub fn settle(mut self, closed: bool) {
        self.closed = closed;
    }
}

impl Drop for CreateCloseClaim<'_> {
    fn drop(&mut self) {
        // The row cannot vanish under a live claim: `take_due` KEEPS a row whose
        // count is non-zero (re-review 3), the sweep is the only remover of an
        // armed row, and `arm` runs before the create's reply, so before any
        // claim exists. A missing row here would be a broken invariant; it has
        // nothing to decrement either way.
        if let Some(row) = self.reaper.table().get_mut(&self.terminal_id) {
            // Not while unwinding: a second panic in a destructor aborts.
            if !std::thread::panicking() {
                debug_assert!(
                    row.create_closes_in_flight > 0,
                    "a live CreateCloseClaim implies a counted close"
                );
            }
            row.create_closes_in_flight = row.create_closes_in_flight.saturating_sub(1);
            if self.closed {
                row.closed_under_create = true;
            }
        }
    }
}

/// Run one admitted create-grant close: `end` is the close's driver, and its
/// verdict settles `claim` — `ended` / `not_found` mark the terminal closed,
/// anything else only ends the claim. The claim is dropped however this future
/// ends, cancellation and a panicking driver included.
///
/// **`unknown` ends the claim WITHOUT marking the terminal closed** — the
/// reverse of 2390b7541, which kept the mark on `unknown`. The mark exists to
/// stop an attach binding while a close may still kill the terminal, and by the
/// time a verdict exists no close from this claim is still acting: every
/// `unknown` the driver returns is produced after its own attempt has finished
/// (a close task that failed to join, a graceful exit whose effect was not
/// observed), and `end_under_create_grant`'s task is never aborted mid-drive.
/// So an `unknown` terminal is either already gone, and an attach to it cannot
/// bind, or still running with nothing left to kill it but the deadline sweep,
/// which spares an attached terminal. Keeping it unattachable would only strand
/// it.
pub async fn run_create_close<F, Fut>(
    claim: CreateCloseClaim<'_>,
    end: F,
) -> crate::mcp::remote_terminal::EndVerdict
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = crate::mcp::remote_terminal::EndVerdict>,
{
    use crate::mcp::remote_terminal::EndOutcome;
    let verdict = end().await;
    claim.settle(matches!(
        verdict.outcome,
        EndOutcome::Ended | EndOutcome::NotFound
    ));
    verdict
}

/// One terminal the sweep decided to close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaped {
    pub terminal_id: String,
    pub coord_session_id: Option<String>,
}

/// The armed-terminal table.
#[derive(Debug)]
pub struct RemoteCreateReaper {
    deadline: Duration,
    armed: Mutex<HashMap<String, Armed>>,
}

impl Default for RemoteCreateReaper {
    /// A table with the production deadline.
    fn default() -> Self {
        Self::new(REMOTE_CREATE_ATTACH_DEADLINE)
    }
}

impl RemoteCreateReaper {
    pub fn new(deadline: Duration) -> Self {
        Self {
            deadline,
            armed: Mutex::new(HashMap::new()),
        }
    }

    /// Plain data with no cross-row invariant a panic could break, so a
    /// poisoned lock is recovered rather than silently disabling the reaper.
    fn table(&self) -> MutexGuard<'_, HashMap<String, Armed>> {
        self.armed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record a freshly admitted remote create.
    ///
    /// `terminal_create` runs off the relay's read loop and arms only after
    /// coord confirms the session, so an attach can bind in between. An
    /// attach already recorded for this id (see [`Self::mark_attached`]) is
    /// PRESERVED — a terminal that was attached before it was armed is owned,
    /// and must not be reaped.
    pub fn arm(&self, terminal_id: &str, coord_session_id: Option<String>, now: Instant) {
        let mut table = self.table();
        let attached_already = table.get(terminal_id).is_some_and(|row| row.ever_attached);
        table.insert(
            terminal_id.to_string(),
            Armed {
                created_at: now,
                coord_session_id,
                ever_attached: attached_already,
                armed: true,
                create_closes_in_flight: 0,
                closed_under_create: false,
            },
        );
    }

    /// Record that an attach grant was bound to `terminal_id`. Sticky: a later
    /// detach does not clear it.
    ///
    /// For an id not armed yet, a sticky attached MARKER is recorded, which a
    /// later [`Self::arm`] honors (the attach-before-arm ordering). Every
    /// attach of a terminal that is never armed — a local or web-created one —
    /// also leaves a marker, so markers older than the deadline are pruned
    /// here: an arm that races its own attach arrives within seconds, not
    /// minutes.
    pub fn mark_attached(&self, terminal_id: &str, now: Instant) {
        Self::mark_attached_in(&mut self.table(), self.deadline, terminal_id, now);
    }

    /// [`Self::mark_attached`] on a table the caller already holds.
    fn mark_attached_in(
        table: &mut HashMap<String, Armed>,
        deadline: Duration,
        terminal_id: &str,
        now: Instant,
    ) {
        table
            .retain(|_, row| row.armed || now.saturating_duration_since(row.created_at) < deadline);
        table
            .entry(terminal_id.to_string())
            .and_modify(|row| row.ever_attached = true)
            .or_insert(Armed {
                created_at: now,
                coord_session_id: None,
                ever_attached: true,
                armed: false,
                create_closes_in_flight: 0,
                closed_under_create: false,
            });
    }

    /// Bind an attach grant to `terminal_id` and record the attach, as ONE step
    /// under this table's lock — the attach half of the create-grant close's
    /// atomicity (review finding 1 on plan
    /// `2026-09-23-remote-create-residuals-after-coord-registration-confirm`
    /// Phase 2).
    ///
    /// `bind` is the attach table's own bind (`RemoteAttachGrants::bind`). It
    /// runs only when no create-grant close has been admitted for the terminal,
    /// and a successful bind marks the terminal attached before the lock is
    /// released. [`Self::claim_create_close`] takes the same lock, so exactly one
    /// order is observable: the close was admitted first, and this refuses
    /// [`ClosingUnderCreateGrant`] without binding anything; or the bind came
    /// first, and the close reads the terminal as attached and is refused.
    ///
    /// `Ok(false)` is `bind`'s own refusal (bound elsewhere); nothing is marked.
    ///
    /// Lock order: this table, then the attach table inside `bind`. The claim
    /// takes them in the same order.
    pub fn bind_attach<F>(
        &self,
        terminal_id: &str,
        now: Instant,
        bind: F,
    ) -> Result<bool, ClosingUnderCreateGrant>
    where
        F: FnOnce() -> bool,
    {
        let mut table = self.table();
        if table
            .get(terminal_id)
            .is_some_and(Armed::closing_under_create)
        {
            return Err(ClosingUnderCreateGrant);
        }
        if !bind() {
            return Ok(false);
        }
        Self::mark_attached_in(&mut table, self.deadline, terminal_id, now);
        Ok(true)
    }

    /// Admit a create grant's close of `terminal_id`, and commit to it: check
    /// that no attach grant ever bound the terminal and count the close in, under
    /// one lock, so no attach can bind it in between (see [`Self::bind_attach`]).
    ///
    /// `Some` only when the row is armed, never attached, AND `bound_now` reads
    /// the attach table and finds no live binding. `bound_now` answering `Err`
    /// (the attach table could not be read) refuses — fail closed. A retry of an
    /// admitted close is admitted again and counted separately.
    ///
    /// The returned [`CreateCloseClaim`] keeps the terminal unattachable until
    /// it is dropped. No row refuses, for the reasons [`Self::was_ever_attached`]
    /// gives.
    pub fn claim_create_close<F>(
        &self,
        terminal_id: &str,
        bound_now: F,
    ) -> Option<CreateCloseClaim<'_>>
    where
        F: FnOnce() -> Result<bool, ()>,
    {
        let mut table = self.table();
        let row = table.get_mut(terminal_id)?;
        if !row.armed || row.ever_attached {
            return None;
        }
        if bound_now() != Ok(false) {
            return None;
        }
        row.create_closes_in_flight = row.create_closes_in_flight.saturating_add(1);
        Some(CreateCloseClaim {
            reaper: self,
            terminal_id: terminal_id.to_string(),
            closed: false,
        })
    }

    /// Is `terminal_id` closing (or closed) under a create grant, so an attach
    /// would be refused?
    pub fn is_closing_under_create(&self, terminal_id: &str) -> bool {
        self.table()
            .get(terminal_id)
            .is_some_and(Armed::closing_under_create)
    }

    /// May a create grant still close `terminal_id`? Only a row that is armed and
    /// not yet attached says "never attached".
    ///
    /// Fails CLOSED on no row. Absence is also the correct answer rather than
    /// only the safe one: an attached terminal loses its row, because
    /// [`Self::take_due`] drops a `Keep` row and an unarmed marker ages out, so
    /// "no row" covers attached-and-disarmed as well as local terminals this
    /// table never armed. A reaped terminal is gone anyway.
    pub fn was_ever_attached(&self, terminal_id: &str) -> bool {
        !self
            .table()
            .get(terminal_id)
            .is_some_and(|row| row.armed && !row.ever_attached)
    }

    /// How many admitted create-grant closes of `terminal_id` are in flight.
    #[cfg(test)]
    pub fn create_closes_in_flight(&self, terminal_id: &str) -> u32 {
        self.table()
            .get(terminal_id)
            .map_or(0, |row| row.create_closes_in_flight)
    }

    /// Apply [`decide`] to every armed terminal: `Reap` rows are removed and
    /// returned, `Keep` rows are removed (owned — nothing left to watch),
    /// `Wait` rows stay. Unarmed attach markers are kept until they age out.
    pub fn take_due(&self, now: Instant) -> Vec<Reaped> {
        let mut due = Vec::new();
        let deadline = self.deadline;
        self.table().retain(|terminal_id, row| {
            if !row.armed {
                return now.saturating_duration_since(row.created_at) < deadline;
            }
            // An admitted create close is still in flight: KEEP the row, never
            // reap it. Removing it would leave `bind_attach` nothing to refuse
            // on, so an attach could bind and the in-flight forced close then
            // kill it (re-review 3). `arm_and_schedule` sweeps again later.
            if row.create_closes_in_flight > 0 {
                return true;
            }
            // A row a create close marked CLOSED (`ended` / `not_found`) past its
            // deadline is reaped like any never-attached row: `close_through`
            // re-checks the terminal and finds it gone, and with the terminal
            // gone an attach cannot bind (no local terminal hosts its session),
            // so dropping the sticky bit opens nothing. Before the deadline it
            // waits, closed bit and all.
            match decide(row.created_at, row.ever_attached, now, deadline) {
                ReapDecision::Wait => true,
                ReapDecision::Keep => false,
                ReapDecision::Reap => {
                    due.push(Reaped {
                        terminal_id: terminal_id.clone(),
                        coord_session_id: row.coord_session_id.clone(),
                    });
                    false
                }
            }
        });
        due
    }

    #[cfg(test)]
    fn is_armed(&self, terminal_id: &str) -> bool {
        self.table().get(terminal_id).is_some_and(|row| row.armed)
    }

    #[cfg(test)]
    fn has_row(&self, terminal_id: &str) -> bool {
        self.table().contains_key(terminal_id)
    }
}

/// Close every terminal that is due at `now`, logging each reap. Returns what
/// was due. A close that fails is logged and not retried — the row is gone
/// either way.
pub async fn sweep<F, Fut>(reaper: &RemoteCreateReaper, now: Instant, close: F) -> Vec<Reaped>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<CloseOutcome, String>>,
{
    let due = reaper.take_due(now);
    let deadline_secs = reaper.deadline.as_secs();
    for reaped in &due {
        let coord_session = reaped.coord_session_id.as_deref().unwrap_or("-");
        match close(reaped.terminal_id.clone()).await {
            Ok(CloseOutcome::Closed) => info!(
                terminal_id = %reaped.terminal_id,
                coord_session = %coord_session,
                deadline_secs,
                reason = REAP_REASON,
                "remote create: reaped a remote-created terminal no source ever attached \
                 (its terminal_created reply was likely lost at relay teardown)"
            ),
            Ok(CloseOutcome::AlreadyGone) => debug!(
                terminal_id = %reaped.terminal_id,
                coord_session = %coord_session,
                deadline_secs,
                reason = "already_closed",
                "remote create: attach deadline passed for a terminal that had already closed"
            ),
            Ok(CloseOutcome::Held(held)) => warn!(
                terminal_id = %reaped.terminal_id,
                coord_session = %coord_session,
                deadline_secs,
                reason = held.word(),
                "remote create: NOT reaped — {held}. The never-attached terminal is HELD: \
                 left running and never killed (m5-2). The reaper will not retry it; \
                 from R6-4 the lifecycle Closer's guard decides it"
            ),
            Err(e) => warn!(
                terminal_id = %reaped.terminal_id,
                coord_session = %coord_session,
                deadline_secs,
                reason = REAP_REASON,
                error = %e,
                "remote create: reaping a never-attached remote-created terminal failed"
            ),
        }
    }
    due
}

/// Arm `terminal_id` on `reaper` now and schedule its sweep: first once the
/// deadline has passed, then again every [`CREATE_CLOSE_RESWEEP`] for as long as
/// the row is still in the table, armed and never attached — which after the
/// deadline means `take_due` kept it for an in-flight create close.
pub fn arm_and_schedule<F, Fut>(
    reaper: Arc<RemoteCreateReaper>,
    terminal_id: &str,
    coord_session_id: Option<String>,
    close: F,
) -> tokio::task::JoinHandle<Vec<Reaped>>
where
    // `Sync`: the re-sweep loop holds `&close` across an await.
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<CloseOutcome, String>> + Send,
{
    let armed_at = Instant::now();
    reaper.arm(terminal_id, coord_session_id, armed_at);
    let mut wake_at = armed_at + reaper.deadline;
    let terminal_id = terminal_id.to_string();
    tokio::spawn(async move {
        let mut reaped = Vec::new();
        loop {
            tokio::time::sleep_until(wake_at).await;
            reaped.extend(sweep(&reaper, Instant::now(), &close).await);
            // Decide on the TABLE, not on why the row was kept: `sweep` awaits
            // other rows' closes after `take_due`, and a claim on this row can
            // drop in that window, so "is a close still in flight?" read here
            // may already say no for a row `take_due` kept (final review). Stop
            // only once the row is gone (reaped, or never armed) or attached
            // (owned) — `was_ever_attached` answers true for both. Anything still
            // armed and unattached is looked at again. Bounded: `take_due` keeps
            // a due row only while a close's claim lives, and a claim ends with
            // its close's own drive.
            if reaper.was_ever_attached(&terminal_id) {
                break reaped;
            }
            wake_at = Instant::now() + CREATE_CLOSE_RESWEEP;
        }
    })
}

/// How soon the scheduled sweep looks again at a due terminal it kept because
/// a create close was still in flight. Must be non-zero: the re-sweep loop
/// would otherwise spin without ever letting the clock advance.
pub const CREATE_CLOSE_RESWEEP: Duration = Duration::from_secs(30);

static REAPER: OnceLock<Arc<RemoteCreateReaper>> = OnceLock::new();

/// The process-wide reaper.
pub fn reaper() -> Arc<RemoteCreateReaper> {
    REAPER
        .get_or_init(|| Arc::new(RemoteCreateReaper::new(REMOTE_CREATE_ATTACH_DEADLINE)))
        .clone()
}

/// What the reaper closes a terminal through. The production implementor is
/// [`crate::terminal::TerminalManager`]; the trait is the seam that lets the
/// production close path be tested without a Tauri `AppHandle` or a PTY.
#[async_trait::async_trait]
pub trait ReapTarget: Send + Sync + 'static {
    /// Probe what runs in `terminal_id`'s pane, BEFORE any close (m5-2).
    /// `None` when there is no such terminal.
    async fn probe_pane(
        &self,
        terminal_id: &str,
    ) -> Option<crate::terminal::graceful_exit::ClaudeProbe>;

    /// Close `terminal_id`. `Ok(AlreadyGone)` when there was no such terminal —
    /// it exited, or another close got there first.
    fn close_terminal(&self, terminal_id: &str) -> Result<CloseOutcome, String>;
}

/// The prefix of `TerminalManager::close`'s error for an id it does not hold
/// (`terminal/manager.rs`). Pinned by
/// `a_real_manager_maps_an_unknown_terminal_to_already_gone`.
const TERMINAL_NOT_FOUND: &str = "Terminal session not found";

#[async_trait::async_trait]
impl ReapTarget for crate::terminal::TerminalManager {
    /// The graceful-exit primitive's own probe, over the pane's root process:
    /// the one-line tightening m5-2 names. A pane with no local pid is
    /// `Unreadable`, so it reads as "a `claude` cannot be ruled out".
    async fn probe_pane(
        &self,
        terminal_id: &str,
    ) -> Option<crate::terminal::graceful_exit::ClaudeProbe> {
        let root_pid = self.get(terminal_id)?.child_pid();
        Some(crate::terminal::graceful_exit::probe_claude_under(root_pid, Vec::new()).await)
    }

    /// No `get`-then-`close` check: the close itself answers whether the
    /// terminal was there, so a terminal that exits between a check and the
    /// close cannot be misreported as a failed reap.
    fn close_terminal(&self, terminal_id: &str) -> Result<CloseOutcome, String> {
        match self.close(terminal_id) {
            Ok(()) => Ok(CloseOutcome::Closed),
            Err(e) if e.starts_with(TERMINAL_NOT_FOUND) => Ok(CloseOutcome::AlreadyGone),
            Err(e) => Err(e),
        }
    }
}

/// Reap `terminal_id` through `target`.
///
/// First the pane is probed, and the terminal is closed only when the probe
/// finds a bare shell. A live `claude`, or one the probe cannot rule out, is
/// answered [`CloseOutcome::Held`] and never closed (m5-2, [`reap_verdict`]).
///
/// A bare shell is closed through the same `TerminalManager::close`, run on the
/// blocking pool, that `deliver_create_reply`'s caller runs for an
/// undeliverable reply. Killing the PTY child is what fires the terminal's exit
/// hook, which closes its confirmed coord session.
///
/// This fn holds the probe, so it carries the close's `exempt` row in the
/// close-site roster; `ReapTarget::close_terminal` is the `helper` it reaches
/// the close through.
///
/// The probe and the close are two steps. A `claude` started in the pane in
/// the milliseconds between them would still be killed. The graceful-exit
/// primitive's own close carries the same bounded window, and no process-table
/// read can close it.
pub async fn close_through<T: ReapTarget + ?Sized>(
    target: Arc<T>,
    terminal_id: String,
) -> Result<CloseOutcome, String> {
    match reap_verdict(target.probe_pane(&terminal_id).await) {
        ReapVerdict::Gone => return Ok(CloseOutcome::AlreadyGone),
        ReapVerdict::Hold(reason) => return Ok(CloseOutcome::Held(reason)),
        ReapVerdict::Reap => {}
    }
    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        target.close_terminal(&terminal_id)
    })
    .await
    .map_err(|e| format!("join error: {e}"))?
}

/// Arm `terminal_id` on `reaper` with `target` as the close. What
/// [`arm_remote_created`] runs, with the reaper and target injectable.
pub fn arm_with_target<T: ReapTarget + ?Sized>(
    reaper: Arc<RemoteCreateReaper>,
    target: Arc<T>,
    terminal_id: &str,
    coord_session_id: Option<String>,
) -> tokio::task::JoinHandle<Vec<Reaped>> {
    arm_and_schedule(reaper, terminal_id, coord_session_id, move |id: String| {
        close_through(target.clone(), id)
    })
}

/// Production arm: the process-wide reaper, closing through the
/// `TerminalManager`.
pub fn arm_remote_created(
    tm: Arc<crate::terminal::TerminalManager>,
    terminal_id: &str,
    coord_session_id: Option<String>,
) {
    arm_with_target(reaper(), tm, terminal_id, coord_session_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const N: Duration = REMOTE_CREATE_ATTACH_DEADLINE;
    const SEC: Duration = Duration::from_secs(1);

    type Close =
        Box<dyn Fn(String) -> std::future::Ready<Result<CloseOutcome, String>> + Send + Sync>;

    fn recorder() -> (Arc<Mutex<Vec<String>>>, Close) {
        let closed = Arc::new(Mutex::new(Vec::new()));
        let sink = closed.clone();
        let close: Close = Box::new(move |id: String| {
            sink.lock().unwrap().push(id);
            std::future::ready(Ok(CloseOutcome::Closed))
        });
        (closed, close)
    }

    #[test]
    fn deadline_exceeds_coord_create_grant_ttl_by_at_least_five_minutes() {
        // `>=`, not `>`: the plan resolves N to exactly 20 min = 900 s + 5 min,
        // i.e. a full five-minute margin past the grant's expiry.
        assert!(
            REMOTE_CREATE_ATTACH_DEADLINE.as_secs() >= COORD_CREATE_GRANT_TTL_SECS + 5 * 60,
            "the reaper must never race a create grant that is still live at coord"
        );
        assert_eq!(REMOTE_CREATE_ATTACH_DEADLINE, Duration::from_secs(20 * 60));
    }

    /// Retention guard: the reap arm itself. Deleting it (`decide` never
    /// answering `Reap`) must fail here as well as in the sweep tests.
    #[test]
    fn decide_reaps_a_never_attached_terminal_at_the_deadline() {
        let t0 = Instant::now();
        assert_eq!(decide(t0, false, t0 + N, N), ReapDecision::Reap);
        assert_eq!(decide(t0, false, t0 + N + SEC, N), ReapDecision::Reap);
        assert_eq!(decide(t0, false, t0 + N - SEC, N), ReapDecision::Wait);
        assert_eq!(decide(t0, false, t0, N), ReapDecision::Wait);
    }

    #[test]
    fn decide_keeps_an_ever_attached_terminal_forever() {
        let t0 = Instant::now();
        assert_eq!(decide(t0, true, t0, N), ReapDecision::Keep);
        assert_eq!(decide(t0, true, t0 + 10 * N, N), ReapDecision::Keep);
    }

    #[tokio::test]
    async fn never_attached_terminal_is_closed_past_the_deadline() {
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);
        reaper.arm("term-orphan", Some("coord-1".into()), t0);
        let (closed, close) = recorder();

        // Before the deadline: nothing closes, the row stays armed.
        assert!(sweep(&reaper, t0 + N - SEC, &close).await.is_empty());
        assert!(closed.lock().unwrap().is_empty());
        assert!(reaper.is_armed("term-orphan"));

        // Past it: closed, with its coord session carried for the log.
        let reaped = sweep(&reaper, t0 + N + SEC, &close).await;
        assert_eq!(
            reaped,
            vec![Reaped {
                terminal_id: "term-orphan".into(),
                coord_session_id: Some("coord-1".into()),
            }]
        );
        assert_eq!(*closed.lock().unwrap(), vec!["term-orphan".to_string()]);
        assert!(!reaper.is_armed("term-orphan"));

        // Reaped once: a later sweep does not close it again.
        assert!(sweep(&reaper, t0 + 3 * N, &close).await.is_empty());
        assert_eq!(closed.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn attached_before_the_deadline_survives_past_it() {
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);
        reaper.arm("term-owned", Some("coord-2".into()), t0);
        reaper.mark_attached("term-owned", t0);
        let (closed, close) = recorder();

        assert!(sweep(&reaper, t0 + N + SEC, &close).await.is_empty());
        assert!(sweep(&reaper, t0 + 5 * N, &close).await.is_empty());
        assert!(closed.lock().unwrap().is_empty());
        // Owned terminals are disarmed rather than watched forever.
        assert!(!reaper.is_armed("term-owned"));
    }

    #[tokio::test]
    async fn only_the_never_attached_terminal_is_reaped() {
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);
        reaper.arm("orphan", None, t0);
        reaper.arm("owned", None, t0);
        reaper.arm("young", None, t0 + N);
        reaper.mark_attached("owned", t0);
        // Marking a terminal the reaper never armed leaves only an unarmed
        // marker, never an armed row — it is never reaped.
        reaper.mark_attached("local-terminal", t0);
        let (closed, close) = recorder();

        let reaped = sweep(&reaper, t0 + N + SEC, &close).await;
        assert_eq!(reaped.len(), 1);
        assert_eq!(*closed.lock().unwrap(), vec!["orphan".to_string()]);
        assert!(reaper.is_armed("young"));
        assert!(!reaper.is_armed("local-terminal"));
    }

    #[tokio::test]
    async fn a_failed_or_already_gone_close_is_not_retried() {
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);
        reaper.arm("errs", None, t0);
        reaper.arm("gone", None, t0);
        let calls = Arc::new(AtomicU64::new(0));
        let c = calls.clone();
        let close = move |id: String| {
            c.fetch_add(1, Ordering::SeqCst);
            std::future::ready(if id == "gone" {
                Ok(CloseOutcome::AlreadyGone)
            } else {
                Err("pty close failed".to_string())
            })
        };
        assert_eq!(sweep(&reaper, t0 + N, &close).await.len(), 2);
        assert!(sweep(&reaper, t0 + 2 * N, &close).await.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    // ---- re-review 3: the deadline sweep keeps a row a create close holds ----

    /// A claim admitted before the deadline keeps its row across `take_due`, so
    /// an attach is still refused and the in-flight forced close cannot kill a
    /// terminal that attached after the row was dropped. Once the claim ends,
    /// the row is due as usual.
    #[test]
    fn take_due_keeps_a_row_with_a_create_close_in_flight() {
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);
        reaper.arm("term", None, t0);
        let claim = reaper
            .claim_create_close("term", || Ok(false))
            .expect("admitted");

        assert!(reaper.take_due(t0 + N).is_empty(), "held, not reaped");
        assert!(reaper.has_row("term"), "the row is kept");
        assert!(reaper.is_closing_under_create("term"));
        let mut bound = false;
        assert_eq!(
            reaper.bind_attach("term", t0 + N, || {
                bound = true;
                true
            }),
            Err(ClosingUnderCreateGrant),
            "the attach is refused"
        );
        assert!(!bound, "and never reaches the attach table");

        drop(claim);
        assert!(!reaper.is_closing_under_create("term"));
        assert_eq!(reaper.take_due(t0 + N).len(), 1, "due once the close ended");
    }

    /// A row a close marked CLOSED waits before its deadline with the sticky bit
    /// intact, and is reaped (dropped) at the deadline — where `close_through`
    /// finds the terminal gone, so no attach can bind it afterwards anyway.
    #[test]
    fn a_closed_row_stays_closed_until_its_deadline_then_is_reaped() {
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);
        reaper.arm("term", None, t0);
        reaper
            .claim_create_close("term", || Ok(false))
            .expect("admitted")
            .settle(true);
        assert!(reaper.take_due(t0 + N - SEC).is_empty());
        assert!(reaper.is_closing_under_create("term"), "still closed");
        assert_eq!(reaper.take_due(t0 + N).len(), 1);
    }

    /// The scheduled path holds the due row while a close is in flight and
    /// sweeps again exactly [`CREATE_CLOSE_RESWEEP`] later, reaping once the claim
    /// has ended: not finished at +29 s, finished by +31 s.
    #[tokio::test(start_paused = true)]
    async fn the_scheduled_sweep_looks_again_after_a_held_row() {
        // Fails fast rather than hanging: at zero the loop would spin and the
        // paused clock would never advance.
        assert!(CREATE_CLOSE_RESWEEP >= Duration::from_secs(1));
        assert_eq!(CREATE_CLOSE_RESWEEP, Duration::from_secs(30));
        let start = Instant::now();
        let reaper = Arc::new(RemoteCreateReaper::new(N));
        let (closed, close) = recorder();
        let mut handle = arm_and_schedule(reaper.clone(), "term-held", None, close);
        let claim = reaper
            .claim_create_close("term-held", || Ok(false))
            .expect("admitted");

        tokio::time::sleep_until(start + N + SEC).await;
        assert!(closed.lock().unwrap().is_empty(), "held at the deadline");
        assert!(reaper.has_row("term-held"));
        assert!(!handle.is_finished(), "the sweep will look again");

        drop(claim);
        tokio::time::sleep_until(start + N + 29 * SEC).await;
        assert!(!handle.is_finished(), "no re-sweep before the cadence");
        assert!(closed.lock().unwrap().is_empty());

        let reaped = tokio::time::timeout(2 * SEC, &mut handle)
            .await
            .expect("re-swept by +30 s")
            .unwrap();
        assert_eq!(reaped.len(), 1);
        assert_eq!(*closed.lock().unwrap(), vec!["term-held".to_string()]);
        assert!(start.elapsed() >= N + CREATE_CLOSE_RESWEEP);
    }

    /// Final review: the claim on the held row drops WHILE the sweep is still
    /// awaiting another row's close, i.e. between `take_due` keeping the row and
    /// the loop deciding whether to look again. The loop must still look again
    /// (it decides on the table: armed and unattached), and reap the row on its
    /// next pass instead of abandoning it past its deadline.
    #[tokio::test(start_paused = true)]
    async fn a_claim_dropped_during_the_sweep_still_gets_its_row_reaped() {
        let start = Instant::now();
        let reaper = Arc::new(RemoteCreateReaper::new(N));
        // A 'static view of the same reaper, so the claim can live in the
        // close callback (a test-only leak).
        let leaked: &'static RemoteCreateReaper = Box::leak(Box::new(reaper.clone()));
        // Another due row, armed with no task of its own, so the held row's task
        // is the one that sweeps it — and its close is where the claim drops.
        reaper.arm("term-other", None, start);
        let claim = Arc::new(Mutex::new(None::<CreateCloseClaim<'static>>));
        let closed = Arc::new(Mutex::new(Vec::new()));
        let (seen, slot) = (closed.clone(), claim.clone());
        let close = move |id: String| {
            if id == "term-other" {
                drop(slot.lock().unwrap().take());
            }
            seen.lock().unwrap().push(id);
            std::future::ready(Ok(CloseOutcome::Closed))
        };
        let handle = arm_and_schedule(reaper.clone(), "term-held", None, close);
        *claim.lock().unwrap() = Some(
            leaked
                .claim_create_close("term-held", || Ok(false))
                .expect("admitted"),
        );

        tokio::time::sleep_until(start + N + SEC).await;
        assert_eq!(*closed.lock().unwrap(), vec!["term-other".to_string()]);
        assert!(claim.lock().unwrap().is_none(), "dropped during the sweep");
        assert!(reaper.has_row("term-held"), "kept by take_due");
        assert!(
            !handle.is_finished(),
            "the loop must not abandon an armed, unattached row"
        );

        let reaped = tokio::time::timeout(CREATE_CLOSE_RESWEEP + SEC, handle)
            .await
            .expect("reaped on the next pass")
            .unwrap();
        assert_eq!(
            reaped
                .iter()
                .map(|r| r.terminal_id.as_str())
                .collect::<Vec<_>>(),
            vec!["term-other", "term-held"]
        );
        assert!(!reaper.has_row("term-held"));
    }

    /// Nit 3: a driver that PANICS unwinds through `run_create_close` and the
    /// claim still decrements — the terminal is attachable again.
    #[tokio::test]
    async fn a_panicking_close_driver_still_decrements_the_count() {
        fn driver_panics() -> crate::mcp::remote_terminal::EndVerdict {
            panic!("the close driver panicked")
        }
        let reaper = Arc::new(RemoteCreateReaper::new(N));
        reaper.arm("term", None, Instant::now());
        let r = reaper.clone();
        let task = tokio::spawn(async move {
            let claim = r
                .claim_create_close("term", || Ok(false))
                .expect("admitted");
            assert_eq!(r.create_closes_in_flight("term"), 1);
            run_create_close(claim, || async { driver_panics() }).await
        });
        assert!(task.await.expect_err("the driver panicked").is_panic());
        assert_eq!(reaper.create_closes_in_flight("term"), 0);
        assert!(!reaper.is_closing_under_create("term"));
        assert_eq!(
            reaper.bind_attach("term", Instant::now(), || true),
            Ok(true)
        );
    }

    /// The scheduled path end to end on a paused tokio clock: arming schedules
    /// a sweep that fires at `N` and closes the never-attached terminal.
    #[tokio::test(start_paused = true)]
    async fn scheduled_sweep_closes_a_never_attached_terminal() {
        let reaper = Arc::new(RemoteCreateReaper::new(N));
        let (closed, close) = recorder();
        let start = Instant::now();
        let handle = arm_and_schedule(reaper.clone(), "term-lost-reply", None, close);
        let reaped = handle.await.unwrap();
        assert_eq!(reaped.len(), 1);
        assert_eq!(*closed.lock().unwrap(), vec!["term-lost-reply".to_string()]);
        assert!(start.elapsed() >= N);
    }

    #[tokio::test(start_paused = true)]
    async fn scheduled_sweep_spares_a_terminal_attached_in_time() {
        let reaper = Arc::new(RemoteCreateReaper::new(N));
        let (closed, close) = recorder();
        let handle = arm_and_schedule(reaper.clone(), "term-attached", None, close);
        tokio::time::sleep(Duration::from_secs(250)).await;
        reaper.mark_attached("term-attached", Instant::now());
        assert!(handle.await.unwrap().is_empty());
        assert!(closed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_attach_that_lands_before_the_arm_is_honored() {
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);
        // The attach binds while `terminal_create` is still awaiting coord's
        // confirmation, i.e. before the row exists.
        reaper.mark_attached("term-raced", t0);
        assert!(!reaper.is_armed("term-raced"));
        reaper.arm("term-raced", Some("coord-3".into()), t0 + SEC);
        assert!(reaper.is_armed("term-raced"));
        let (closed, close) = recorder();

        assert!(sweep(&reaper, t0 + 2 * N, &close).await.is_empty());
        assert!(
            closed.lock().unwrap().is_empty(),
            "an owned terminal was reaped"
        );
    }

    #[tokio::test]
    async fn re_arming_an_attached_terminal_keeps_it_attached() {
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);
        reaper.arm("term-a", None, t0);
        reaper.mark_attached("term-a", t0);
        reaper.arm("term-a", None, t0);
        let (closed, close) = recorder();
        assert!(sweep(&reaper, t0 + 2 * N, &close).await.is_empty());
        assert!(closed.lock().unwrap().is_empty());
    }

    #[test]
    fn unarmed_attach_markers_age_out() {
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);
        reaper.mark_attached("local-1", t0);
        // A later attach prunes markers older than the deadline.
        reaper.mark_attached("local-2", t0 + N + SEC);
        assert!(!reaper.has_row("local-1"));
        assert!(reaper.has_row("local-2"));
        // So does a sweep.
        assert!(reaper.take_due(t0 + 3 * N).is_empty());
        assert!(!reaper.has_row("local-2"));
    }

    /// Every row state, including the one that matters most: mark_attached on
    /// an armed row keeps the row until the sweep disarms it, and from then on
    /// the attached terminal has NO row, which must still read as attached.
    #[test]
    fn ever_attached_reads_true_for_everything_but_an_armed_never_attached_row() {
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);

        assert!(
            reaper.was_ever_attached("never-armed"),
            "no row fails closed"
        );

        reaper.arm("term", None, t0);
        assert!(!reaper.was_ever_attached("term"));

        reaper.mark_attached("term", t0);
        assert!(reaper.has_row("term"), "the row survives the mark");
        assert!(reaper.was_ever_attached("term"));

        assert!(reaper.take_due(t0 + N).is_empty());
        assert!(!reaper.has_row("term"), "the sweep disarms it");
        assert!(
            reaper.was_ever_attached("term"),
            "disarmed is still attached"
        );

        reaper.mark_attached("marker", t0);
        assert!(reaper.was_ever_attached("marker"));

        reaper.arm("orphan", None, t0);
        assert_eq!(reaper.take_due(t0 + 2 * N).len(), 1);
        assert!(
            reaper.was_ever_attached("orphan"),
            "reaped: refused, not admitted"
        );
    }

    /// A create grant's close leaves the terminal's armed row behind, by design:
    /// at the deadline the sweep finds the terminal already gone and does nothing
    /// worse than note it, once. Exercises the REAL manager's answer.
    #[tokio::test]
    async fn a_row_whose_terminal_a_create_grant_already_closed_sweeps_as_already_gone() {
        let tm = Arc::new(crate::terminal::TerminalManager::new());
        let session =
            crate::terminal::session::tests::make_test_session(Arc::new(Mutex::new(Vec::new())));
        tm.insert_for_test("term-closed", Arc::new(session));
        let t0 = Instant::now();
        let reaper = RemoteCreateReaper::new(N);
        reaper.arm("term-closed", None, t0);

        // The create grant's close is a forced end, whose driver lands on
        // `TerminalManager::close` — not on `close_through`, whose probe would
        // HOLD this pid-less test pane as unprovable.
        tm.close("term-closed")
            .expect("the create grant's forced close");
        assert!(tm.get("term-closed").is_none(), "the pane is gone");

        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let seen = outcomes.clone();
        let close = move |id: String| {
            let (target, seen) = (tm.clone(), seen.clone());
            async move {
                let outcome = close_through(target, id).await;
                seen.lock().unwrap().push(outcome.clone());
                outcome
            }
        };
        assert_eq!(sweep(&reaper, t0 + N, &close).await.len(), 1);
        assert!(sweep(&reaper, t0 + 2 * N, &close).await.is_empty());
        assert_eq!(
            *outcomes.lock().unwrap(),
            vec![Ok(CloseOutcome::AlreadyGone)]
        );
    }

    /// A test `ReapTarget` that behaves like a manager whose terminal carries
    /// an exit hook: closing a live terminal fires the hook with its coord id.
    struct HookedTarget {
        live: Mutex<HashMap<String, String>>,
        exit_hook_fired: Mutex<Vec<String>>,
        fail: bool,
        /// What `probe_pane` finds in each live terminal. Absent = a bare shell.
        panes: HashMap<String, crate::terminal::graceful_exit::ClaudeProbe>,
    }

    fn bare_shell_probe() -> crate::terminal::graceful_exit::ClaudeProbe {
        crate::terminal::graceful_exit::ClaudeProbe::Readable(
            crate::terminal::graceful_exit::PaneProcesses {
                subtree_claude: Vec::new(),
                provider: None,
                top_level_children: 0,
                exempted_children: Vec::new(),
                tracked_alive: Vec::new(),
                root: crate::terminal::graceful_exit::PaneRoot::default(),
            },
        )
    }

    fn live_claude_probe(pid: u32) -> crate::terminal::graceful_exit::ClaudeProbe {
        crate::terminal::graceful_exit::ClaudeProbe::Readable(
            crate::terminal::graceful_exit::PaneProcesses {
                subtree_claude: vec![crate::terminal::graceful_exit::ProcIdentity {
                    pid,
                    started_at: 1_000,
                }],
                provider: Some("claude".to_string()),
                top_level_children: 0,
                exempted_children: Vec::new(),
                tracked_alive: Vec::new(),
                root: crate::terminal::graceful_exit::PaneRoot::default(),
            },
        )
    }

    #[async_trait::async_trait]
    impl ReapTarget for HookedTarget {
        async fn probe_pane(
            &self,
            terminal_id: &str,
        ) -> Option<crate::terminal::graceful_exit::ClaudeProbe> {
            // A failing target still answers a probe, so its close is reached.
            if !self.fail && !self.live.lock().unwrap().contains_key(terminal_id) {
                return None;
            }
            Some(
                self.panes
                    .get(terminal_id)
                    .cloned()
                    .unwrap_or_else(bare_shell_probe),
            )
        }

        fn close_terminal(&self, terminal_id: &str) -> Result<CloseOutcome, String> {
            if self.fail {
                return Err("pty close failed".into());
            }
            match self.live.lock().unwrap().remove(terminal_id) {
                Some(coord) => {
                    self.exit_hook_fired.lock().unwrap().push(coord);
                    Ok(CloseOutcome::Closed)
                }
                None => Ok(CloseOutcome::AlreadyGone),
            }
        }
    }

    /// The production arm path (`arm_with_target` → `close_through` on the
    /// blocking pool) closes through its target at the deadline, and the
    /// target's close — here standing in for the exit hook — fires once.
    #[tokio::test(start_paused = true)]
    async fn the_production_arm_path_closes_through_its_target() {
        let target = Arc::new(HookedTarget {
            live: Mutex::new(HashMap::from([(
                "term-p".to_string(),
                "coord-p".to_string(),
            )])),
            exit_hook_fired: Mutex::new(Vec::new()),
            fail: false,
            panes: HashMap::new(),
        });
        let reaper = Arc::new(RemoteCreateReaper::new(N));
        let handle = arm_with_target(reaper, target.clone(), "term-p", Some("coord-p".into()));
        let reaped = handle.await.unwrap();
        assert_eq!(reaped.len(), 1);
        assert!(target.live.lock().unwrap().is_empty());
        assert_eq!(
            *target.exit_hook_fired.lock().unwrap(),
            vec!["coord-p".to_string()]
        );
    }

    /// m5-2 on the production arm path: a due terminal whose pane holds a
    /// live `claude` is HELD. The sweep still takes it off the table (it is
    /// not retried), but the target's close is never called. The terminal
    /// stays live and its exit hook never fires.
    #[tokio::test(start_paused = true)]
    async fn the_production_arm_path_holds_a_pane_with_a_live_claude() {
        let target = Arc::new(HookedTarget {
            live: Mutex::new(HashMap::from([(
                "term-claude".to_string(),
                "coord-c".to_string(),
            )])),
            exit_hook_fired: Mutex::new(Vec::new()),
            fail: false,
            panes: HashMap::from([("term-claude".to_string(), live_claude_probe(77))]),
        });
        let reaper = Arc::new(RemoteCreateReaper::new(N));
        let handle = arm_with_target(
            reaper.clone(),
            target.clone(),
            "term-claude",
            Some("coord-c".into()),
        );
        let due = handle.await.unwrap();
        assert_eq!(due.len(), 1, "it was due");
        assert!(
            target.live.lock().unwrap().contains_key("term-claude"),
            "a live claude was reaped"
        );
        assert!(target.exit_hook_fired.lock().unwrap().is_empty());
        assert!(!reaper.is_armed("term-claude"), "held, not re-armed");
        assert_eq!(
            close_through(target, "term-claude".into()).await,
            Ok(CloseOutcome::Held(HeldReason::LiveClaude {
                claude_pids: vec![77]
            }))
        );
    }

    /// The pure verdict: only a READABLE pane with no `claude` is reaped.
    #[test]
    fn only_a_readable_bare_shell_is_reaped() {
        use crate::terminal::graceful_exit::ClaudeProbe;
        assert_eq!(reap_verdict(None), ReapVerdict::Gone);
        assert_eq!(reap_verdict(Some(bare_shell_probe())), ReapVerdict::Reap);
        assert_eq!(
            reap_verdict(Some(live_claude_probe(5))),
            ReapVerdict::Hold(HeldReason::LiveClaude {
                claude_pids: vec![5]
            })
        );
        assert_eq!(
            reap_verdict(Some(ClaudeProbe::Unreadable("ps failed".into()))),
            ReapVerdict::Hold(HeldReason::Unprovable {
                detail: "ps failed".into()
            })
        );
    }

    #[tokio::test]
    async fn close_through_passes_the_target_outcome_and_error_up() {
        let target = Arc::new(HookedTarget {
            live: Mutex::new(HashMap::new()),
            exit_hook_fired: Mutex::new(Vec::new()),
            fail: true,
            panes: HashMap::new(),
        });
        assert_eq!(
            close_through(target, "t".into()).await,
            Err("pty close failed".to_string())
        );
    }

    /// The REAL manager: an id it does not hold — a terminal that exited, or
    /// closed between any check and the reap — is `AlreadyGone`, not a failed
    /// reap. The probe answers that first; the close answers it too when the
    /// terminal goes in the window between the two, which pins
    /// `TERMINAL_NOT_FOUND` to the manager's wording.
    #[tokio::test]
    async fn a_real_manager_maps_an_unknown_terminal_to_already_gone() {
        let tm = Arc::new(crate::terminal::TerminalManager::new());
        assert_eq!(
            tm.close_terminal("no-such-terminal"),
            Ok(CloseOutcome::AlreadyGone)
        );
        assert_eq!(
            close_through(tm, "no-such-terminal".into()).await,
            Ok(CloseOutcome::AlreadyGone)
        );
    }

    /// The REAL manager holding a never-attached BARE SHELL (its probe reads
    /// no `claude`): the reap removes it through `TerminalManager::close`,
    /// exactly as before m5-2, and a second close is `AlreadyGone`.
    #[tokio::test]
    async fn a_real_manager_closes_a_bare_shell_on_reap() {
        let pane = crate::terminal::session::tests::bare_shell_pane();
        let tm = Arc::new(crate::terminal::TerminalManager::new());
        tm.insert_for_test("term-real", pane.session.clone());
        assert!(tm.get("term-real").is_some());

        let reaper = RemoteCreateReaper::new(N);
        let t0 = Instant::now();
        reaper.arm("term-real", None, t0);
        let target = tm.clone();
        let reaped = sweep(&reaper, t0 + N, move |id| close_through(target.clone(), id)).await;
        assert_eq!(reaped.len(), 1);
        assert!(
            tm.get("term-real").is_none(),
            "the reap must close the terminal"
        );
        assert_eq!(
            pane.kills(),
            1,
            "a bare shell is reaped with the ordinary close"
        );
        assert_eq!(
            close_through(tm, "term-real".into()).await,
            Ok(CloseOutcome::AlreadyGone)
        );
    }

    /// m5-2 on the REAL manager: a never-attached pane in which a live
    /// `claude` runs (one, zero children) is HELD. It is not closed and not
    /// killed, nothing is typed into it, and it stays registered.
    #[tokio::test]
    async fn a_real_manager_holds_a_never_attached_pane_with_a_live_claude() {
        let pane = crate::terminal::session::tests::live_claude_pane();
        let tm = Arc::new(crate::terminal::TerminalManager::new());
        tm.insert_for_test("term-claude", pane.session.clone());

        let reaper = RemoteCreateReaper::new(N);
        let t0 = Instant::now();
        reaper.arm("term-claude", None, t0);
        let target = tm.clone();
        let reaped = sweep(&reaper, t0 + N, move |id| close_through(target.clone(), id)).await;

        assert_eq!(reaped.len(), 1, "it was due");
        assert!(
            tm.get("term-claude").is_some(),
            "a live claude's pane was reaped"
        );
        assert_eq!(pane.kills(), 0);
        assert!(pane.typed().is_empty());
        assert_eq!(
            close_through(tm, "term-claude".into()).await,
            Ok(CloseOutcome::Held(HeldReason::LiveClaude {
                claude_pids: pane.claude_pids.clone()
            }))
        );
    }

    /// R0c-2 on the REAL manager: a never-attached pane running an
    /// npm-installed `claude` — a `node` process its Claude Code registry
    /// record names — is HELD as a live `claude`, not reaped as a bare shell.
    #[tokio::test]
    async fn a_real_manager_holds_a_pane_running_an_npm_installed_claude() {
        let pane = crate::terminal::session::tests::npm_claude_pane();
        let tm = Arc::new(crate::terminal::TerminalManager::new());
        tm.insert_for_test("term-npm", pane.session.clone());

        assert_eq!(
            close_through(tm.clone(), "term-npm".into()).await,
            Ok(CloseOutcome::Held(HeldReason::LiveClaude {
                claude_pids: vec![crate::terminal::session::tests::NPM_CLAUDE_PID]
            }))
        );
        assert!(
            tm.get("term-npm").is_some(),
            "a live claude's pane was reaped"
        );
        assert_eq!(pane.kills(), 0);
        assert!(pane.typed().is_empty());
    }

    /// m5-2's "unprovable" arm on the REAL manager: a pane the probe cannot
    /// observe (here, one with no local pid) is held, because a `claude` in it
    /// cannot be ruled out.
    #[tokio::test]
    async fn a_real_manager_holds_a_pane_it_cannot_probe() {
        let tm = Arc::new(crate::terminal::TerminalManager::new());
        let session =
            crate::terminal::session::tests::make_test_session(Arc::new(Mutex::new(Vec::new())));
        tm.insert_for_test("term-unprovable", Arc::new(session));

        let outcome = close_through(tm.clone(), "term-unprovable".into()).await;

        assert!(
            matches!(
                outcome,
                Ok(CloseOutcome::Held(HeldReason::Unprovable { .. }))
            ),
            "{outcome:?}"
        );
        assert!(tm.get("term-unprovable").is_some());
    }

    /// Wiring guard: the reaper does nothing unless `backend_relay.rs` ARMS an
    /// admitted remote create after its coord registration is settled (and
    /// before the `terminal_created` reply is built), and MARKS a terminal
    /// attached once `admit_terminal_attach` has bound a grant to it. Deleting
    /// either call leaves every unit test above green, so pin them by shape.
    #[test]
    fn backend_relay_arms_creates_and_marks_attaches() {
        let src = include_str!("backend_relay.rs");

        let (_, create) = src
            .split_once("async fn handle_terminal_create(")
            .expect("handle_terminal_create");
        let (create, _) = create
            .split_once("\nfn handle_terminal_input(")
            .expect("end of handle_terminal_create");
        let settle = create
            .find("settle_remote_registration(")
            .expect("registration settle");
        let arm = create
            .find("remote_create_reaper::arm_remote_created(")
            .expect("handle_terminal_create must arm the attach-deadline reaper");
        let reply = create
            .find("\"type\": \"terminal_created\",")
            .expect("created reply");
        assert!(
            settle < arm && arm < reply,
            "arm after settle, before the reply"
        );

        let (_, attach) = src
            .split_once("async fn handle_terminal_attach(")
            .expect("handle_terminal_attach");
        // The mark now rides the bind itself, under the reaper's lock
        // (`RemoteCreateReaper::bind_attach`), so the handler must hand the
        // process-wide reaper to the gate that binds.
        let reaper = attach
            .find("let reaper = crate::mcp::remote_create_reaper::reaper();")
            .expect("handle_terminal_attach must take the process-wide reaper");
        let passed = attach
            .find("admit_terminal_attach(\n            grants(),\n            &reaper,")
            .expect("handle_terminal_attach must bind through the reaper");
        let gate = attach.find("match gate()").expect("attach gate");
        let flow = attach
            .find("flow_gates().remove(&block.grant_jti)")
            .expect("flow gate reset");
        assert!(reaper < passed && passed < gate && gate < flow);

        const TERMINAL_SRC: &str = include_str!("remote_terminal.rs");
        let (_, admit) = TERMINAL_SRC
            .split_once("pub fn admit_terminal_attach<")
            .expect("admit_terminal_attach");
        let admit = admit
            .split_once("\n}\n")
            .expect("end of admit_terminal_attach")
            .0;
        assert!(
            admit.contains("reaper.bind_attach(") && !admit.contains("if !grants.bind("),
            "the attach bind must go through the reaper, never around it"
        );
    }
}
