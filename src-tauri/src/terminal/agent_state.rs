//! What the agent in each terminal is doing, and how the runner knows: the
//! impure glue around the kernel's verdict
//! ([`session_lifecycle::verdict`]).
//!
//! Plan
//! `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`,
//! Phases 3 and 4. Each `TerminalSession` owns ONE [`AgentStateSlot`], and
//! everything that knows something about the agent offers it there: the
//! authenticated http hooks ([`crate::lifecycle`]), the permission pad, the
//! OSC 9999 sideband, the CLI's own registry record, and the human's input.
//!
//! A changed answer is published as the Tauri event [`EVENT_NAME`] and its WS
//! re-broadcast. Only a PUBLISH consumes a change, so a read between a change
//! and its publish cannot swallow it. Every row carries a per-terminal `seq`
//! and the process's [`publish_epoch`], so a reader can discard a snapshot
//! older than an event it holds, across a runner restart too.
//!
//! Nothing here keeps or logs payload content.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use qontinui_runner_lib::cli_profile;
use qontinui_runner_lib::lifecycle_hook::{
    hook_delivery, unprobed_cli_version, Carrier, DeliveryEvidence, HookDelivery,
};
use session_lifecycle::state::Timestamp;
use session_lifecycle::verdict::{
    AgentState, Confidence, Disagreement, EndReason, FailureWord, GridIdle, HookSignal,
    NeedsYouReason, Reading, Source, Verdict, VerdictSlot, QUIET_WHILE_WORKING_AFTER,
};

use qontinui_types::cli_session::FailureKind;

use crate::process_capture::process_tree::{
    may_be_js_runtime_claude, ProcessSnapshot, PID_REUSE_SKEW_MS,
};
use crate::session::failure::kind_word;
use crate::terminal::agent_status_sideband::ObservedAgentState;
use crate::terminal::graceful_exit::ProcIdentity;
use crate::terminal::session::TerminalSession;
use crate::terminal::TerminalManager;

/// The Tauri event (and WS channel) a changed state is published on.
pub const EVENT_NAME: &str = "terminal-agent-state";

/// How often the carrier and the settings files are re-read per terminal.
const DELIVERY_RECHECK_MS: u64 = 60_000;
/// How often a pane's own `claude` is checked to be still running.
const LIVENESS_RECHECK_MS: u64 = 5_000;
/// How often the registry is asked about a terminal that waits for the human.
const REGISTRY_RECHECK_MS: u64 = 5_000;
/// How often the installed CLI's version is re-probed.
const CLI_VERSION_RECHECK: Duration = Duration::from_secs(60 * 60);
const CLI_VERSION_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest settings file the shadow inspection will read.
const MAX_SETTINGS_FILE_BYTES: u64 = 1024 * 1024;

// ---------------------------------------------------------------------------
// The clock
// ---------------------------------------------------------------------------

/// Unix millis that only move forward: one wall reading at first use, advanced
/// by a monotonic clock. A stepped wall clock therefore never reorders two
/// observations. [`to_wall`] carries a stamp back to wall time by its AGE.
pub fn now() -> Timestamp {
    static ANCHOR: OnceLock<(Instant, u64)> = OnceLock::new();
    let (base, wall) = *ANCHOR.get_or_init(|| (Instant::now(), wall_ms()));
    Timestamp(wall + base.elapsed().as_millis() as u64)
}

fn wall_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
}

fn to_wall(at: Timestamp, now: Timestamp, wall_now: u64) -> u64 {
    wall_now.saturating_sub(now.0.saturating_sub(at.0))
}

fn from_wall(at: u64, now: Timestamp, wall_now: u64) -> Timestamp {
    Timestamp(now.0.saturating_sub(wall_now.saturating_sub(at)))
}

/// This process's boot id, stamped on every row.
pub fn publish_epoch() -> &'static str {
    static EPOCH: OnceLock<String> = OnceLock::new();
    EPOCH.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

// ---------------------------------------------------------------------------
// The slot
// ---------------------------------------------------------------------------

/// One terminal's agent state.
#[derive(Debug)]
pub struct AgentStateSlot {
    verdict: VerdictSlot,
    delivery: DeliveryEvidence,
    delivery_checked: Option<Timestamp>,
    registry_checked: Option<Timestamp>,
    liveness_checked: Option<Timestamp>,
    /// The `claude` a hook was admitted from: the pane's own CLI.
    own_claude: Option<ProcIdentity>,
    /// The conversation that `claude` runs.
    own_session: Option<String>,
    /// The grid's idle start, as last read (wall millis) and on the slot's
    /// clock: converted once, so clock jitter is not a change.
    grid_idle: Option<(i64, Timestamp)>,
    /// The sideband's last word in its own vocabulary and wall time, which the
    /// wind-down reads.
    last_sideband: Option<ObservedAgentState>,
    published: Option<(Verdict, HookDelivery)>,
    seq: u64,
}

impl AgentStateSlot {
    /// Every slot holds the Claude Code capability table. Which CLI a pane
    /// runs is not fixed at spawn (a shell can start any), and a CLI with no
    /// events of its own can never reach the hook sources the table grants.
    pub fn new(terminal_id: &str) -> Self {
        let caps = cli_profile::state_capabilities(cli_profile::profile_for("claude"));
        Self {
            verdict: VerdictSlot::new(terminal_id, caps, now()),
            delivery: DeliveryEvidence::default(),
            delivery_checked: None,
            registry_checked: None,
            liveness_checked: None,
            own_claude: None,
            own_session: None,
            grid_idle: None,
            last_sideband: None,
            published: None,
            seq: 0,
        }
    }

    pub fn verdict(&self, now: Timestamp) -> Verdict {
        self.verdict.verdict(now)
    }

    pub fn own_claude(&self) -> Option<ProcIdentity> {
        self.own_claude
    }

    /// `claude` is the pane's own CLI, and an event of its arrived. `true`
    /// when it runs another conversation than its last event did. An event a
    /// later one overtook says nothing about the conversation it runs NOW.
    pub fn note_event_from(
        &mut self,
        claude: ProcIdentity,
        session: Option<&str>,
        now: Timestamp,
    ) -> bool {
        if self.delivery.last_event_ms.is_some_and(|last| last > now.0) {
            return false;
        }
        self.own_claude = Some(claude);
        self.delivery.last_event_ms = Some(now.0);
        self.delivery.unanswered_submit_ms = None;
        let moved = session.is_some_and(|s| self.own_session.as_deref() != Some(s));
        if moved {
            self.own_session = session.map(str::to_string);
        }
        moved
    }

    /// An authenticated event `received` then. One that a later one overtook
    /// (the permission pad does not queue behind the hooks) is old news.
    pub fn observe_event(&mut self, signal: HookSignal, received: Timestamp) {
        let applied = self.verdict.last_reported(Source::Hook).map(|(_, at)| at);
        if applied.is_none_or(|at| at <= received) {
            self.verdict.observe_hook(signal, received);
        }
    }

    /// The permission pad's answer for conversation `session`. Every process
    /// in the pane holds the pad's key, a nested `claude -p` included, so the
    /// answer counts only for the conversation the pane's own CLI reported.
    /// That stops an accident, not a hostile process in the pane: a session id
    /// is no secret, and such a process can type into the pane anyway.
    pub fn observe_pad(&mut self, signal: HookSignal, session: Option<&str>, now: Timestamp) {
        if session.is_some() && self.own_session.as_deref() == session {
            self.verdict.observe_hook(signal, now);
        }
    }

    /// `claude` no longer runs and sent no `SessionEnd` (it was killed, or it
    /// crashed). Nothing it said last still holds: an ask left open would be
    /// answered into the shell underneath.
    pub fn note_gone(&mut self, claude: ProcIdentity, now: Timestamp) {
        if self.own_claude == Some(claude) {
            self.own_claude = None;
            self.own_session = None;
            self.forget_delivery();
            self.verdict
                .observe_hook(HookSignal::Ended(EndReason::Other), now);
        }
    }

    /// The last `claude`'s events are no evidence about the next one's hooks.
    fn forget_delivery(&mut self) {
        self.delivery.last_event_ms = None;
        self.delivery.unanswered_submit_ms = None;
        self.delivery_checked = None;
    }

    /// The shim is starting a `claude` in the pane, with the runner's settings
    /// or without them.
    pub fn note_beacon(&mut self, settings_delivered: bool, now: Timestamp) {
        self.delivery.shim_delivered = Some(settings_delivered);
        // After an exit it says one thing more: the pane is live again. Only
        // then, because a nested launch sends the same beacon, and only for a
        // launch whose own hooks can move the state on.
        let ended = self
            .verdict
            .last_reported(Source::Hook)
            .is_some_and(|(state, _)| matches!(state, AgentState::Ended { .. }));
        if ended {
            self.forget_delivery();
            if settings_delivered {
                self.verdict.observe_hook(HookSignal::Started, now);
            }
        }
    }

    /// A runner producer submitted a prompt into the pane.
    pub fn note_prompt_submitted(&mut self, now: Timestamp) {
        self.verdict.observe_submit(now, now);
        if self.delivery.last_event_ms.is_none() {
            self.delivery.unanswered_submit_ms.get_or_insert(now.0);
        }
    }

    /// Bytes reached the pane's input. `true` when they may have answered an
    /// open ask, so the caller publishes.
    pub fn note_input(&mut self, data: &[u8], now: Timestamp) -> bool {
        if !can_answer(data) {
            return false;
        }
        self.verdict.observe_submit(now, now);
        self.published
            .as_ref()
            .is_some_and(|(v, _)| matches!(v.state, AgentState::NeedsYou { .. }))
    }

    /// Take permission ask `ask` ([`VerdictRow::ask_id`]) if it is the one
    /// open: the caller is about to answer it. Checked and taken under one
    /// lock, so two answerers never both type into one dialog, and an answer
    /// judged for one ask never reaches the next.
    pub fn take_permission_ask(&mut self, ask: u64, now: Timestamp) -> bool {
        let taken = ask_id(&self.verdict(now)) == Some(ask);
        if taken {
            // Strictly after the ask, or it would not count as answered.
            let at = now.max(Timestamp(ask + 1));
            self.verdict.observe_submit(at, at);
        }
        taken
    }

    /// The answer to a taken ask never reached the pane, so it is open again,
    /// unless something else happened since.
    pub fn restore_permission_ask(&mut self, now: Timestamp) {
        let v = self.verdict(now);
        if v.state == AgentState::Working && v.confidence == Some(Confidence::Inferred) {
            let reason = NeedsYouReason::Permission;
            self.verdict.observe_hook(HookSignal::Ask(reason), now);
        }
    }

    /// Did an event say the last turn stopped at a rate limit?
    pub fn stopped_at_limit(&self, now: Timestamp) -> bool {
        let limit = kind_word(FailureKind::RateLimited);
        let v = self.verdict(now);
        v.source == Some(Source::Hook)
            && v.state
                == AgentState::Failed {
                    kind: FailureWord(limit),
                }
    }

    /// A webview's own reading of a pane's screen, offered so the merge
    /// happens in one place. It enters below every other source.
    fn observe_webview(&mut self, seen: WebviewReading, now: Timestamp) {
        self.verdict.observe(seen.reading(), now, now);
    }

    /// One state word from the OSC 9999 sideband, received at `wall`.
    pub fn observe_sideband(&mut self, word: &str, wall: i64) {
        let at = now();
        if let Some(state) = sideband_state(word) {
            self.verdict.observe(Reading::Sideband(state), at, at);
        }
        self.last_sideband = Some(ObservedAgentState {
            state: word.to_string(),
            set_at_ms: wall,
        });
    }

    pub fn last_sideband(&self) -> Option<ObservedAgentState> {
        self.last_sideband.clone()
    }

    /// The CLI's registry said `status`, since `updated` (wall millis) when
    /// the record dates it. An undated one counts as new: for an open ask that
    /// errs towards typing nothing.
    fn observe_registry(&mut self, status: &str, updated: Option<i64>, now: Timestamp) {
        if let Some(state) = registry_state(status) {
            let at = updated
                .and_then(|ms| u64::try_from(ms).ok())
                .map_or(now, |ms| from_wall(ms, now, wall_ms()));
            self.verdict.observe(Reading::Registry(state), at, now);
        }
    }

    /// Would a grid observation change anything (rule 6 only)?
    fn wants_grid(&self, now: Timestamp) -> bool {
        let v = self.verdict(now);
        v.state == AgentState::Working
            && v.since
                .is_some_and(|s| now.since(s) > QUIET_WHILE_WORKING_AFTER)
    }

    fn observe_grid(&mut self, seen: qontinui_runner_lib::wind_down::GridIdle, now: Timestamp) {
        use qontinui_runner_lib::wind_down::GridIdle as Seen;
        let grid = match seen {
            Seen::Idle { since_ms } => {
                let since = match self.grid_idle {
                    Some((ms, at)) if ms == since_ms => at,
                    _ => from_wall(u64::try_from(since_ms).unwrap_or(0), now, wall_ms()),
                };
                self.grid_idle = Some((since_ms, since));
                GridIdle::Idle { since }
            }
            Seen::Busy { .. } => GridIdle::Busy,
            Seen::Unknown => GridIdle::Unknown,
        };
        self.verdict.observe_grid(grid, now);
    }

    /// The registry is worth a read: the pane waits for the human and its own
    /// CLI is known. Claims the read.
    fn claim_registry_read(&mut self, now: Timestamp) -> Option<ProcIdentity> {
        let claude = self.own_claude?;
        let due = self
            .registry_checked
            .is_none_or(|t| now.0.saturating_sub(t.0) >= REGISTRY_RECHECK_MS);
        let waits = matches!(self.verdict(now).state, AgentState::NeedsYou { .. });
        (due && waits).then(|| {
            self.registry_checked = Some(now);
            claude
        })
    }

    /// The pane's own CLI, when a level it set still stands and nobody checked
    /// lately that it runs. Claims the check.
    fn claim_liveness_check(&mut self, now: Timestamp) -> Option<ProcIdentity> {
        let claude = self.own_claude?;
        let (state, _) = self.verdict.last_reported(Source::Hook)?;
        let due = self
            .liveness_checked
            .is_none_or(|t| now.0.saturating_sub(t.0) >= LIVENESS_RECHECK_MS);
        (due && !matches!(state, AgentState::Ended { .. })).then(|| {
            self.liveness_checked = Some(now);
            claude
        })
    }

    fn claim_delivery_check(&mut self, now: Timestamp) -> bool {
        // An arrived event outranks everything this check could find.
        let due = self.delivery.last_event_ms.is_none()
            && self
                .delivery_checked
                .is_none_or(|t| now.0.saturating_sub(t.0) >= DELIVERY_RECHECK_MS);
        if due {
            self.delivery_checked = Some(now);
        }
        due
    }

    /// The answer if it differs from the last published one; consumes it.
    fn take_change(&mut self, now: Timestamp) -> bool {
        let next = (self.verdict(now), hook_delivery(&self.delivery, now.0));
        let same = self.published.as_ref().is_some_and(|(v, d)| {
            *v == next.0 && std::mem::discriminant(d) == std::mem::discriminant(&next.1)
        });
        if !same {
            self.published = Some(next);
            self.seq += 1;
        }
        !same
    }

    fn row(&self, terminal_id: &str, now: Timestamp) -> TerminalAgentState {
        let wall_now = wall_ms();
        let wall = |t: Timestamp| to_wall(t, now, wall_now);
        let delivery = match hook_delivery(&self.delivery, now.0) {
            HookDelivery::Observed { last_event_ms } => HookDelivery::Observed {
                last_event_ms: wall(Timestamp(last_event_ms)),
            },
            other => other,
        };
        let version = cli_version();
        TerminalAgentState {
            terminal_id: terminal_id.to_string(),
            epoch: publish_epoch(),
            seq: self.seq,
            verdict: VerdictRow::of(&self.verdict(now), wall),
            hook_delivery: delivery,
            unprobed_cli_version: unprobed_cli_version(version.as_deref()),
            last_seen_age_ms: Source::ALL
                .into_iter()
                .filter_map(|s| {
                    let seen = self.verdict.last_seen(s)?;
                    Some((s.as_str(), now.0.saturating_sub(seen.0)))
                })
                .collect(),
        }
    }
}

/// Names the open permission ask an event reported, if there is one.
fn ask_id(v: &Verdict) -> Option<u64> {
    v.is_authoritative_permission_ask()
        .then_some(v.since)
        .flatten()
        .map(|t| t.0)
}

/// Do these bytes hold more than cursor movement, focus and mouse reports? An
/// arrow key moves inside a dialog; it does not answer it.
fn can_answer(data: &[u8]) -> bool {
    let mut i = 0;
    while let Some(&b) = data.get(i) {
        if b != 0x1b {
            return true;
        }
        match data.get(i + 1) {
            // CSI: parameters and intermediates, then one final byte.
            Some(b'[') => {
                i += 2;
                while data.get(i).is_some_and(|c| (0x20..0x40).contains(c)) {
                    i += 1;
                }
                i += 1;
            }
            Some(b'O') => i += 3,
            // A bare Escape cancels a dialog; Alt+key is a key.
            _ => return true,
        }
    }
    false
}

/// What a webview may offer about a pane's screen
/// (`offer_agent_observation`): only the two lowest sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum WebviewReading {
    Regex { state: WebviewState },
    ScreenStability { busy: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebviewState {
    Working,
    ApprovalShaped,
    QuestionShaped,
    Completed,
    Error,
    Idle,
}

impl WebviewReading {
    fn reading(self) -> Reading {
        let needs = |reason| AgentState::NeedsYou { reason };
        match self {
            Self::ScreenStability { busy } => Reading::ScreenStability { busy },
            Self::Regex { state } => Reading::Regex(match state {
                WebviewState::Working => AgentState::Working,
                WebviewState::ApprovalShaped => needs(NeedsYouReason::Permission),
                WebviewState::QuestionShaped => needs(NeedsYouReason::Question),
                WebviewState::Completed | WebviewState::Idle => AgentState::TurnEnded,
                WebviewState::Error => AgentState::Failed {
                    kind: FailureWord("unknown"),
                },
            }),
        }
    }
}

fn sideband_state(word: &str) -> Option<AgentState> {
    Some(match word {
        "working" => AgentState::Working,
        "waiting_human" => AgentState::NeedsYou {
            reason: NeedsYouReason::Unspecified,
        },
        "blocked" => AgentState::Failed {
            kind: FailureWord("blocked"),
        },
        "stalled" => AgentState::Failed {
            kind: FailureWord("stalled"),
        },
        "finished" => AgentState::TurnEnded,
        _ => return None,
    })
}

fn registry_state(status: &str) -> Option<AgentState> {
    Some(match status {
        "busy" | "shell" => AgentState::Working,
        "waiting" => AgentState::NeedsYou {
            reason: NeedsYouReason::Unspecified,
        },
        "idle" => AgentState::TurnEnded,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// The served row
// ---------------------------------------------------------------------------

/// One terminal's agent state, as served and as published.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalAgentState {
    pub terminal_id: String,
    pub epoch: &'static str,
    pub seq: u64,
    pub verdict: VerdictRow,
    pub hook_delivery: HookDelivery,
    /// The installed CLI's version when no fixture covers it.
    pub unprobed_cli_version: Option<String>,
    /// How long ago each source was last heard; a source never heard is
    /// absent, not zero.
    pub last_seen_age_ms: std::collections::BTreeMap<&'static str, u64>,
}

/// The kernel's verdict on the wire. The kernel carries no serde.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerdictRow {
    /// `unknown | starting | working | needs_you | turn_ended | failed |
    /// ended`.
    pub state: &'static str,
    /// Why it needs you, or why it ended.
    pub reason: Option<&'static str>,
    pub failure_kind: Option<&'static str>,
    pub source: Option<&'static str>,
    /// Unix millis.
    pub since_ms: Option<u64>,
    /// Names an open permission ask to `terminal_answer_permission`; `None`
    /// for anything that may not be answered in bulk. Not a time.
    pub ask_id: Option<u64>,
    pub confidence: Option<&'static str>,
    /// Another source says otherwise: `contradiction` or
    /// `quiet_while_working`.
    pub disagreement: Option<DisagreementRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DisagreementRow {
    Contradiction {
        source: &'static str,
        state: &'static str,
    },
    QuietWhileWorking {
        grid_idle_since_ms: u64,
    },
}

impl VerdictRow {
    fn of(v: &Verdict, wall: impl Fn(Timestamp) -> u64) -> Self {
        let (reason, failure_kind) = match v.state {
            AgentState::NeedsYou { reason } => (Some(reason.as_str()), None),
            AgentState::Ended { why } => (Some(why.as_str()), None),
            AgentState::Failed { kind } => (None, Some(kind.0)),
            _ => (None, None),
        };
        VerdictRow {
            state: v.state.as_str(),
            reason,
            failure_kind,
            source: v.source.map(Source::as_str),
            since_ms: v.since.map(&wall),
            ask_id: ask_id(v),
            confidence: v.confidence.map(|c| c.as_str()),
            disagreement: v.disagreement.map(|d| match d {
                Disagreement::Contradiction {
                    lower, lower_state, ..
                } => DisagreementRow::Contradiction {
                    source: lower.as_str(),
                    state: lower_state.as_str(),
                },
                Disagreement::QuietWhileWorking { grid_idle_since } => {
                    DisagreementRow::QuietWhileWorking {
                        grid_idle_since_ms: wall(grid_idle_since),
                    }
                }
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Read and publish
// ---------------------------------------------------------------------------

/// Every live terminal's row. Consumes nothing.
pub fn read_all(tm: &TerminalManager) -> Vec<TerminalAgentState> {
    tm.sessions_snapshot()
        .iter()
        .filter_map(|(id, s)| s.with_agent_state(|slot| slot.row(id, now())))
        .collect()
}

/// Publish `session`'s state if it changed since the last publish.
pub fn publish(terminal_id: &str, session: &TerminalSession) {
    let changed = session.with_agent_state(|slot| {
        let at = now();
        slot.take_change(at).then(|| slot.row(terminal_id, at))
    });
    let (Some(Some(row)), Some(app)) = (changed, crate::tauri_app_handle::current()) else {
        return;
    };
    let Ok(payload) = serde_json::to_value(&row) else {
        return;
    };
    use tauri::Emitter;
    let _ = app.emit(EVENT_NAME, &payload);
    crate::event_system::broadcast_ws_notification(&app, EVENT_NAME, &payload);
}

fn manager() -> Option<Arc<TerminalManager>> {
    use tauri::Manager;
    crate::tauri_app_handle::current()?
        .try_state::<Arc<TerminalManager>>()
        .map(|tm| tm.inner().clone())
}

/// Offer one fact about `terminal_id` and publish what it changed.
pub fn offer(terminal_id: &str, fact: impl FnOnce(&mut AgentStateSlot)) {
    if let Some(session) = manager().and_then(|tm| tm.get(terminal_id)) {
        session.with_agent_state(fact);
        publish(terminal_id, &session);
    }
}

/// A webview offers what its fallback detectors read on a pane's screen.
pub fn offer_webview(terminal_id: &str, seen: WebviewReading) {
    offer(terminal_id, |slot| slot.observe_webview(seen, now()));
}

/// [`publish`] off the caller's thread: the PTY input path holds no time for
/// an event emit.
pub fn publish_soon(terminal_id: &str) {
    let id = terminal_id.to_string();
    tauri::async_runtime::spawn(async move { offer(&id, |_| {}) });
}

/// The sweep riding the grid-scan tick: what changes through TIME alone (a
/// source going stale, a submit met by silence), and the readings only a poll
/// can take. Blocking.
pub fn sweep_once() {
    let Some(tm) = manager() else {
        return;
    };
    refresh_cli_version_if_due();
    let mut carrier = None;
    let mut unchecked = Vec::new();
    let sessions = tm.sessions_snapshot();
    let live = sessions.iter().map(|(id, _)| id.as_str()).collect();
    super::agent_metrics::retain_live(&live);
    super::headroom::retain_live(&live);
    for (id, session) in &sessions {
        if !session.is_alive() {
            continue;
        }
        let at = now();
        let Some((check, grid, registry, alive)) = session.with_agent_state(|slot| {
            (
                slot.claim_delivery_check(at),
                slot.wants_grid(at),
                slot.claim_registry_read(at),
                slot.claim_liveness_check(at),
            )
        }) else {
            continue;
        };
        unchecked.extend(alive.map(|claude| (id.clone(), claude)));
        if check {
            let carrier = *carrier.get_or_insert_with(read_carrier);
            let shadowed = settings_shadow(&settings_files(session.working_dir()));
            session.with_agent_state(|slot| {
                slot.delivery.carrier = carrier;
                slot.delivery.shadowed_by = shadowed;
            });
        }
        if grid {
            let seen = session.observe_grid_idle();
            session.with_agent_state(|slot| slot.observe_grid(seen, at));
        }
        if let Some(claude) = registry {
            let id = id.clone();
            tauri::async_runtime::spawn(async move {
                let read = crate::terminal::graceful_exit::registry_status_for(claude).await;
                if let Ok(record) = read {
                    offer(&id, |slot| {
                        slot.observe_registry(&record.status, record.status_updated_at_ms, now());
                    });
                }
            });
        }
        publish(id, session);
        super::agent_metrics::sweep_pane(id, session.with_agent_state(|slot| slot.verdict(at)));
    }
    if !unchecked.is_empty() {
        tauri::async_runtime::spawn(end_the_gone(unchecked));
    }
}

/// End the state of every pane whose own `claude` is gone. The shared table
/// can predate a process, so an absence is confirmed on a fresh one.
async fn end_the_gone(panes: Vec<(String, ProcIdentity)>) {
    use crate::process_capture::process_tree as table;
    let shared = table::snapshot_process_table_public().await;
    let missing: Vec<_> = panes
        .into_iter()
        .filter(|(_, claude)| still_runs(*claude, &shared) != Some(true))
        .collect();
    if missing.is_empty() {
        return;
    }
    let fresh = table::snapshot_process_table_fresh().await;
    for (id, claude) in missing {
        if still_runs(claude, &fresh) == Some(false) {
            offer(&id, |slot| slot.note_gone(claude, now()));
        }
    }
}

/// Is `claude` in `table`, as itself rather than as a reuse of its pid?
/// `None` when the table cannot say. A clock step can move the start time of
/// one process between two reads (`ProcessSnapshot::start_ticks`), so a small
/// difference is the same process and a large one on what can be a `claude` is
/// UNKNOWN.
pub(crate) fn still_runs(claude: ProcIdentity, table: &ProcessSnapshot) -> Option<bool> {
    if table.is_unknown() || claude.started_at <= 0 {
        return None;
    }
    let name = table.names.get(&claude.pid);
    match table.creation_times.get(&claude.pid) {
        Some(&at) if at > 0 => {
            let skew_ms = at.abs_diff(claude.started_at).saturating_mul(1_000);
            if skew_ms <= PID_REUSE_SKEW_MS.unsigned_abs() {
                Some(true)
            } else if name.is_some_and(|n| n.to_ascii_lowercase().contains("claude"))
                || may_be_js_runtime_claude(claude.pid, table)
            {
                None
            } else {
                Some(false)
            }
        }
        _ if name.is_some() => None,
        _ => Some(false),
    }
}

/// Before an answer nobody chose pane by pane is typed into `session`: its own
/// `claude` runs NOW. The sweep ends a dead one's ask, but only within seconds.
pub async fn confirm_own_claude(session: &TerminalSession) -> bool {
    let Some(claude) = session.with_agent_state(|slot| slot.own_claude()).flatten() else {
        return false;
    };
    let fresh = crate::process_capture::process_tree::snapshot_process_table_fresh().await;
    still_runs(claude, &fresh) == Some(true)
}

// ---------------------------------------------------------------------------
// Delivery evidence
// ---------------------------------------------------------------------------

/// The identity shim's beacon for `terminal_id` said whether it appended
/// `--settings`.
pub fn note_shim_beacon(terminal_id: &str, tool: &str, detail: &str) {
    let delivered = detail.contains("settings=true");
    if tool == "claude" && (delivered || detail.contains("settings=false")) {
        offer(terminal_id, |slot| slot.note_beacon(delivered, now()));
    }
}

fn read_carrier() -> Carrier {
    use crate::session::claude_hook::{
        session_restore_dir, settings_path, BashGuard, LifecycleHooks, StopHookRegistration,
    };
    let lifecycle = LifecycleHooks::from_env();
    if lifecycle == LifecycleHooks::Omitted {
        return Carrier::WithoutHooks;
    }
    let dir = session_restore_dir();
    let written = [
        StopHookRegistration::Registered,
        StopHookRegistration::Omitted,
    ]
    .into_iter()
    .any(|reg| {
        // The guard's dial can move after a pane was spawned; both files carry
        // the same lifecycle hooks.
        [BashGuard::Registered, BashGuard::Omitted]
            .into_iter()
            .any(|guard| settings_path(&dir, reg, lifecycle, guard).is_file())
    });
    if written {
        Carrier::WithHooks
    } else {
        Carrier::Missing
    }
}

/// The setting in a parsed settings file that stops the runner's hooks.
fn shadow_key(v: &serde_json::Value, managed: bool) -> Option<&'static str> {
    let on = |key: &str| v.get(key).and_then(serde_json::Value::as_bool) == Some(true);
    if on("disableAllHooks") {
        Some("disableAllHooks")
    } else if managed && on("allowManagedHooksOnly") {
        // Claude Code honours this one in managed settings only.
        Some("allowManagedHooksOnly")
    } else {
        None
    }
}

/// The settings files Claude Code reads for a pane in `cwd`, labelled. The
/// user file follows the RUNNER's `CLAUDE_CONFIG_DIR`: a pane pinned to
/// another account's directory is not seen here.
fn settings_files(cwd: &str) -> Vec<(&'static str, PathBuf)> {
    let mut files = Vec::new();
    if let Some(dir) = super::transcript::ambient_claude_config_dir() {
        files.push(("user settings", dir.join("settings.json")));
    }
    if !cwd.is_empty() {
        let dir = PathBuf::from(cwd).join(".claude");
        files.push(("project settings", dir.join("settings.json")));
        files.push(("local project settings", dir.join("settings.local.json")));
    }
    let managed = if cfg!(target_os = "windows") {
        r"C:\Program Files\ClaudeCode\managed-settings.json"
    } else if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-settings.json"
    } else {
        "/etc/claude-code/managed-settings.json"
    };
    files.push((MANAGED, PathBuf::from(managed)));
    files
}

const MANAGED: &str = "managed settings";

/// Read-only: does one of `files` stop the runner's hooks, and which?
fn settings_shadow(files: &[(&'static str, PathBuf)]) -> Option<String> {
    files.iter().find_map(|(label, path)| {
        if std::fs::metadata(path).ok()?.len() > MAX_SETTINGS_FILE_BYTES {
            return None;
        }
        let v = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        shadow_key(&v, *label == MANAGED).map(|key| format!("{key} in {label}"))
    })
}

#[derive(Default)]
struct CliVersion {
    value: Option<String>,
    probed_at: Option<Instant>,
}

static CLI_VERSION: Mutex<CliVersion> = Mutex::new(CliVersion {
    value: None,
    probed_at: None,
});

fn cli_version() -> Option<String> {
    CLI_VERSION.lock().ok().and_then(|s| s.value.clone())
}

/// Probe `claude --version` when never probed or an hour old, on a detached
/// thread. A failed probe keeps the last answer.
fn refresh_cli_version_if_due() {
    {
        let Ok(mut s) = CLI_VERSION.lock() else {
            return;
        };
        if s.probed_at
            .is_some_and(|t| t.elapsed() < CLI_VERSION_RECHECK)
        {
            return;
        }
        // Claimed before the probe, so one probe runs at a time.
        s.probed_at = Some(Instant::now());
    }
    let _ = std::thread::Builder::new()
        .name("agent-state-cli-version".into())
        .spawn(|| {
            let mut cmd = crate::process_helpers::no_window("claude");
            cmd.arg("--version");
            let version = crate::process_helpers::output_with_timeout(cmd, CLI_VERSION_TIMEOUT)
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| parse_cli_version(&String::from_utf8_lossy(&o.stdout)));
            if let (Some(v), Ok(mut s)) = (version, CLI_VERSION.lock()) {
                s.value = Some(v);
            }
        });
}

/// The leading `N.N.N` of `claude --version`.
fn parse_cli_version(stdout: &str) -> Option<String> {
    let token = stdout.split_whitespace().next()?;
    let ok = token.contains('.') && token.chars().all(|c| c.is_ascii_digit() || c == '.');
    ok.then(|| token.to_string())
}

#[cfg(test)]
mod tests;
