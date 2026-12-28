//! Operator-input emission — the runner half of the *supply* side of the
//! operator-touch instrument (plan
//! `2026-09-20-agents-sustained-per-operator-hour-needs-an-operator-touch-record`,
//! Phase 2).
//!
//! [`crate::session::operator_touch`] records when an agent NEEDED a human
//! (the demand half). This module records when input actually arrived at a
//! session through a door a human uses — the moment an operator typed into,
//! answered, or redirected a session. That is what an "operator-hour" is made
//! of, and nothing else in the runner records it.
//!
//! ## One funnel, no per-producer call sites
//!
//! [`on_input`] is called from exactly two places, each under the writer lock
//! just before its `record_input`: [`TerminalSession::write`] — only AFTER
//! the `is_terminal_control_response` exclusion, so a focus report or a
//! device-attribute reply from the emulator never reads as a keystroke — and
//! the framed-paste path `paste_prompt` behind
//! [`TerminalSession::submit_prompt`] and [`TerminalSession::insert_prompt`].
//! Neither fires for a write that carried nothing (a zero-byte `write`, an
//! empty paste). Every present and future PTY producer already passes through
//! those two, tagged with its [`PtyWriteCaller`], so no producer can bypass
//! this.
//!
//! The same seam is the operator-touch CLOSE signal
//! ([`crate::session::operator_touch_close::on_terminal_input`], plan
//! `2026-10-05-operator-touch-close-path` Phase 3): [`on_input`] hands it the
//! terminal id and the caller tag — never the bytes — before its own latch.
//!
//! ## `actor_class` comes from the DOOR, never from the content
//!
//! [`classify`] is an exhaustive `match` on [`PtyWriteCaller`] with NO
//! wildcard arm: adding a producer variant fails to compile here until
//! someone decides what it is. A door only a human uses is `human`; a door a
//! human UI and an agent can both reach is `unknown`; every automated
//! producer yields no event at all. No heuristic — typing cadence, time of
//! day, text shape — ever promotes `unknown` to `human`; shrinking the
//! `unknown` share is done by splitting a door.
//!
//! The Tauri `terminal_write` command is several doors: the pane's xterm
//! handlers, the runner UI's operator controls, the frontend's auto-approve
//! rule, the launch and resume lines it types, and the UI Bridge custom
//! actions agents drive. Each caller declares which it is, and
//! [`super::write_source`] maps the declaration onto its own
//! [`PtyWriteCaller`]: only the keyboard and the operator controls are
//! `human`, the auto-approve rule and the launch lines emit nothing, a UI
//! Bridge action is `unknown` over `runner_http`, and a write that declares
//! nothing is `unknown`.
//!
//! A relayed `terminal_input` frame is two doors, told apart by the arm the
//! PTY owner's grant gate took (`RelayInputProvenance::remote_block`,
//! recorded by the gate, never a relay stamp). Without a `remote` block it is
//! the operator-web path: `human`. With one it is another device's pane
//! admitted under an attach grant, and that pane forwards whatever any of
//! its own producers wrote — its keyboard, its HTTP routes, its automated
//! nudges — so the door cannot prove a person: `unknown`.
//!
//! ## Never the bytes
//!
//! Nothing in this module receives the written data. [`on_input`] takes the
//! session (for its latch, coord id and screen), the caller tag and a
//! timestamp — pinned by `no_function_here_takes_the_written_bytes`. No byte
//! count leaves the process either: a byte count per minute is a typing-rate
//! biometric (plan D2).
//!
//! ## One event per (terminal, channel, 60-second bucket)
//!
//! Each [`TerminalSession`] owns an [`InputEpisodes`] latch — the
//! `context_watcher::mark_fired` claim-first pattern, keyed per channel and
//! re-armed by each new bucket — so a human typing a 400-character redirect
//! produces ONE row however many keystrokes it took. The key is the CHANNEL,
//! not the class, because the idempotency key (and so coord's dedupe) is:
//! where doors of two classes share a channel — the relayed door's two arms
//! both report `remote_terminal` — the bucket's row carries the class of the
//! door that opened it. The bucket is
//! [`crate::session::operator_touch::epoch_bucket`] — the one bucket width
//! the demand store already uses; there is no second constant. A write OPENS
//! the latch when it `swap`s a different bucket out of its channel's slot.
//! Every write to one terminal holds that terminal's PTY writer lock, so the
//! writes of one terminal reach the latch one at a time and in clock order,
//! and no two of them can race across a bucket boundary. A backward clock
//! step re-arms the slot for the earlier bucket instead of suppressing input
//! until the clock catches up: a bucket re-opened that way carries the key it
//! carried before, and the coord route this feeds (qontinui-coord
//! `operator_inputs.rs`) stores `ON CONFLICT (idempotency_key) DO NOTHING`,
//! keyed tenant-prefixed, so the cost is a round trip — never a lost row,
//! never a doubled one.
//!
//! A latch opened on a terminal that has no coord session id yet is ROLLED
//! BACK (`compare_exchange` to the previous bucket), so an unattributable
//! opening write does not burn the bucket: the first write after the coord
//! id is wired still emits.
//!
//! ## Session attribution is the HARNESS id
//!
//! coord ties a row to a session only through `claude_code_session_id`,
//! which its `resolve_target` parses as a UUID and matches against
//! `coord.sessions.claude_code_session_id` for the calling device and tenant
//! — the same door the operator-touch store uses. The payload therefore
//! carries [`TerminalSession::pinned_session_id`] (what
//! [`crate::session::operator_touch::touch_payload`] sends), and omits it
//! when the pin is not a UUID: coord then records the session as NULL
//! (Unavailable), never a guess. The coord session id rides only inside the
//! idempotency key, which is what makes the key derivable from the event.
//!
//! ## `session_state_at_input` — observed, not judged
//!
//! Only on the write that OPENS a latch: ONE un-debounced grid read through
//! [`TerminalSession::try_grid_text`] and
//! [`qontinui_runner_lib::looping_agent::idle::snapshot_looks_idle`].
//! `at_prompt` = the session looked idle at the first human input of the
//! bucket; `working` = it did not (the operator interrupted it); `unknown` =
//! the grid could not be read without blocking. The debounced
//! `looks_idle_quiescent` is async and sleeps, so it is never called here —
//! nothing may block a keystroke.
//!
//! ⚠️ `unknown` is NOT uniformly distributed. The grid lock is contended by
//! the PTY reader thread while it applies OUTPUT, so a `try_lock`
//! `WouldBlock` correlates with a session that is streaming — i.e. working.
//! `unknown` is therefore biased toward `working`, and the Phase 3 read must
//! not treat it as a neutral share split evenly between the two.
//!
//! ## Off the keystroke path
//!
//! The durable outbox's `record` fsyncs. The keystroke thread therefore only
//! `try_send`s onto a bounded queue ([`QUEUE_CAPACITY`]); a dedicated consumer
//! thread appends to the outbox. A full queue DROPS and COUNTS — it never
//! waits. The consumer survives a panic in any one append, and a consumer
//! found gone is re-spawned on the next episode (a failed spawn waits
//! [`RESPAWN_BACKOFF`] before the next try), so one bad moment cannot
//! silence the emitter until the runner next starts. The outbox drains to
//! `POST /coord/sessions/operator-input` under the best-effort posture
//! ([`crate::session::SessionEventKind::OperatorInput`]), and coord's answer
//! to each row is counted once its ACK lands ([`Delivery`]): coord fails
//! OPEN, so a 2xx alone does not say a row was stored.
//!
//! ## No kill switch, no enable flag
//!
//! It records no content and gates nothing; a dial whose unset value
//! silently disables the fleet's central autonomy metric is the defect class
//! the plan refuses. `/health` `operatorInput` is the per-box observable.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tracing::warn;
use uuid::Uuid;

use super::session::{PtyWriteCaller, TerminalSession};
use crate::session::operator_touch::epoch_bucket;

// ===========================================================================
// Vocabulary — the closed words coord's write route accepts
// (`ACCEPTED_ACTOR_CLASSES`, `DEVICE_POSTABLE_CHANNELS`)
// ===========================================================================

/// Who the door says typed. `automated` is deliberately NOT a variant: an
/// automated producer yields no event, and coord's route refuses the word
/// with a typed 422.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorClass {
    /// A door only a human uses.
    Human,
    /// A door a human UI and an agent can both reach. Recorded and reported
    /// as its own share; counts toward neither "touched" nor "touch-free".
    Unknown,
}

impl ActorClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Unknown => "unknown",
        }
    }
}

/// Which runner door the input came through — exactly coord's
/// `DEVICE_POSTABLE_CHANNELS`. The other three `ACCEPTED_CHANNELS`
/// (`coord_answer`, `coord_gate_clearance`, `admin_edit`) are minted by coord
/// at the door that observed the human, and a device posting one is a typed
/// 422.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// The pane's own keystrokes (the Tauri `terminal_write` command).
    LocalTerminal,
    /// A coord-relayed remote terminal's `terminal_input` frame.
    RemoteTerminal,
    /// The runner's HTTP / WebSocket / invoke-proxy surfaces — reachable by
    /// a human UI and an agent alike.
    RunnerHttp,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalTerminal => "local_terminal",
            Self::RemoteTerminal => "remote_terminal",
            Self::RunnerHttp => "runner_http",
        }
    }

    /// Slot in [`InputEpisodes`]' per-channel latch.
    fn index(self) -> usize {
        match self {
            Self::LocalTerminal => 0,
            Self::RemoteTerminal => 1,
            Self::RunnerHttp => 2,
        }
    }
}

const CHANNEL_COUNT: usize = 3;

/// What the screen looked like at the first human input of the bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStateAtInput {
    /// The session looked idle at its prompt — the input answered a wait.
    AtPrompt,
    /// The session did not look idle — the input interrupted it.
    Working,
    /// The grid could not be read without blocking.
    Unknown,
}

impl SessionStateAtInput {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AtPrompt => "at_prompt",
            Self::Working => "working",
            Self::Unknown => "unknown",
        }
    }

    /// Fold one un-debounced grid snapshot (`None` = not readable without
    /// blocking) into a state. Pure.
    pub fn from_snapshot(snapshot: Option<(Vec<String>, u16)>) -> Self {
        use qontinui_runner_lib::looping_agent::idle::snapshot_looks_idle;
        match snapshot {
            None => Self::Unknown,
            Some((lines, cursor_row)) if snapshot_looks_idle(&lines, cursor_row) => Self::AtPrompt,
            Some(_) => Self::Working,
        }
    }
}

/// A classified door: the actor class and the channel it reports under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Door {
    pub actor_class: ActorClass,
    pub channel: Channel,
}

/// THE mapping from producer to door. Exhaustive, NO wildcard arm — a new
/// [`PtyWriteCaller`] variant fails to compile here until it is classified
/// (plan D3). `None` = an automated producer: seen, counted in `/health`
/// `by_caller_class.automated`, never emitted.
pub fn classify(caller: &PtyWriteCaller) -> Option<Door> {
    let door = |actor_class, channel| {
        Some(Door {
            actor_class,
            channel,
        })
    };
    match caller {
        // ---- human: doors only a person uses --------------------------
        // `terminal_write` declared `keyboard` (the pane's xterm handlers) or
        // `operator_action` (a runner UI control) — see `super::write_source`
        // for what that declaration can and cannot see.
        PtyWriteCaller::TauriTerminalWrite | PtyWriteCaller::TauriOperatorAction => {
            door(ActorClass::Human, Channel::LocalTerminal)
        }
        // A relayed frame: the operator-web path (no `remote` block) is a
        // person at the web UI; an attach-grant frame carries whatever the
        // other device's pane was sent, by any producer — see the module
        // header. `remote_block` is the grant gate's own record of its arm.
        PtyWriteCaller::RemoteTerminalInput(provenance) => {
            if provenance.remote_block {
                door(ActorClass::Unknown, Channel::RemoteTerminal)
            } else {
                door(ActorClass::Human, Channel::RemoteTerminal)
            }
        }
        // ---- unknown: a human UI and an agent can both reach these ----
        PtyWriteCaller::TauriInvokeProxy
        | PtyWriteCaller::HttpWrite
        | PtyWriteCaller::WebSocketInput
        | PtyWriteCaller::HttpSubmitPrompt => door(ActorClass::Unknown, Channel::RunnerHttp),
        // The Terminal page's review-notes send/insert (`mcp/session_review.rs`,
        // `POST /sessions/{id}/review/{send,insert}`). The text is composed by
        // an operator in the UI, but it arrives over a runner HTTP route any
        // agent holding the runner's door can also call — so, like
        // `HttpSubmitPrompt`, the door cannot prove a person: unknown.
        PtyWriteCaller::ReviewNotes => door(ActorClass::Unknown, Channel::RunnerHttp),
        // A UI Bridge custom action (`sendKeys`, `writeToTerminal`, `paste`,
        // `pasteText`), or a human door's write that a script-made gesture
        // caused: the automation surface agents are taught to drive, and a
        // person can drive it too. It arrives through the runner's HTTP
        // control route, so it reports there — never on the local terminal's
        // channel, where it would share the keyboard's latch.
        PtyWriteCaller::TauriUiBridgeAction => door(ActorClass::Unknown, Channel::RunnerHttp),
        // A `terminal_write` that declared no source: a caller that does not
        // say cannot claim a person.
        PtyWriteCaller::TauriTerminalWriteUnspecified => {
            door(ActorClass::Unknown, Channel::LocalTerminal)
        }
        // ---- automated: no row --------------------------------------
        PtyWriteCaller::LoopingAgentNudge
        | PtyWriteCaller::AccountMigration
        | PtyWriteCaller::SessionMessagePoller
        | PtyWriteCaller::AutoResponse { .. }
        | PtyWriteCaller::WorkerSession
        | PtyWriteCaller::PtyTransport
        | PtyWriteCaller::ClaudeCliTransport
        | PtyWriteCaller::LaunchInitialCommand
        | PtyWriteCaller::HttpCreateInitialCommand
        | PtyWriteCaller::StewardLaunchCommand
        | PtyWriteCaller::GracefulExit
        | PtyWriteCaller::FinishTakenBack
        // The frontend's auto-approve rule, and the launch / resume lines it
        // types into a pane it created or restored.
        | PtyWriteCaller::TauriAutoApprove
        | PtyWriteCaller::TauriLaunch => None,
        // Unit-test fixtures are not a door anyone steers through.
        #[cfg(test)]
        PtyWriteCaller::Test => None,
    }
}

/// The actor class a producer's door carries, or `None` for an automated
/// producer. A projection of [`classify`], so the two cannot disagree.
pub fn actor_class_of(caller: &PtyWriteCaller) -> Option<ActorClass> {
    classify(caller).map(|d| d.actor_class)
}

// ===========================================================================
// The per-terminal episode latch
// ===========================================================================

/// Sentinel for "this channel has never opened a bucket".
const NEVER: i64 = i64::MIN;

/// One terminal's episode latch: per channel, the bucket it last emitted for.
/// Owned by the [`TerminalSession`], so it lives and dies with the terminal
/// and needs no prune. Lock-free — one atomic `swap` per input write.
/// `Relaxed` throughout: each slot is an independent value and nothing else
/// is published through it.
#[derive(Debug)]
pub struct InputEpisodes {
    last_bucket: [AtomicI64; CHANNEL_COUNT],
    /// Latches THIS terminal holds open: claimed and not rolled back — the
    /// per-terminal NET of the process-wide `latched` minus `released`
    /// counters, readable without cross-test noise.
    opened: AtomicU64,
    /// Grid reads this terminal took for `session_state_at_input` — one per
    /// ATTRIBUTED latch opening, never per keystroke.
    state_reads: AtomicU64,
    /// Episodes this terminal handed to the outbox consumer's queue — the
    /// per-terminal half of the process-wide counters, readable without
    /// another terminal's episodes moving it.
    enqueued: AtomicU64,
}

impl Default for InputEpisodes {
    fn default() -> Self {
        Self {
            last_bucket: std::array::from_fn(|_| AtomicI64::new(NEVER)),
            opened: AtomicU64::new(0),
            state_reads: AtomicU64::new(0),
            enqueued: AtomicU64::new(0),
        }
    }
}

/// When a person last used this terminal, and when it last had the keyboard in
/// the window in front (wall clock, unix millis; 0 = never). The closer of
/// finished sessions leaves a person more time with their tab than it leaves a
/// tab nobody looked at (plan `2026-12-23-finished-sessions-close-themselves`,
/// D3 row 8). Lives and dies with the terminal.
#[derive(Debug, Default)]
pub struct PersonsUse {
    used: AtomicI64,
    in_front: AtomicI64,
}

impl PersonsUse {
    /// A person started this terminal in the window, or typed in it.
    pub fn used(&self, now_ms: i64) {
        self.used.fetch_max(now_ms, Ordering::Relaxed);
    }

    pub fn last_used(&self) -> Option<i64> {
        Some(self.used.load(Ordering::Relaxed)).filter(|&ms| ms > 0)
    }

    /// The window reports that this terminal has the keyboard.
    pub fn in_front(&self, now_ms: i64) {
        self.in_front.fetch_max(now_ms, Ordering::Relaxed);
    }

    pub fn last_in_front(&self) -> Option<i64> {
        Some(self.in_front.load(Ordering::Relaxed)).filter(|&ms| ms > 0)
    }
}

/// A latch this write opened: the first input on `door.channel` in `bucket`.
/// `previous` is the bucket the slot held before, for [`InputEpisodes::release`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenedEpisode {
    pub door: Door,
    pub bucket: i64,
    pub previous: i64,
}

impl InputEpisodes {
    /// Observe one input write. Returns `Some` iff this write OPENED a
    /// `(channel, bucket)` latch: it `swap`ped a different bucket out of the
    /// channel's slot, so of the writes in one bucket only the first opens.
    /// After a backward clock step the earlier bucket re-opens (the module
    /// header says why that costs a round trip, never a row). Also tallies the
    /// write under its actor class for `/health`.
    pub fn observe(&self, caller: &PtyWriteCaller, now_unix_secs: i64) -> Option<OpenedEpisode> {
        let Some(door) = classify(caller) else {
            COUNTERS.seen_automated.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        match door.actor_class {
            ActorClass::Human => COUNTERS.seen_human.fetch_add(1, Ordering::Relaxed),
            ActorClass::Unknown => COUNTERS.seen_unknown.fetch_add(1, Ordering::Relaxed),
        };
        let bucket = epoch_bucket(now_unix_secs);
        let previous = self.last_bucket[door.channel.index()].swap(bucket, Ordering::Relaxed);
        if previous == bucket {
            return None;
        }
        self.opened.fetch_add(1, Ordering::Relaxed);
        COUNTERS.latched.fetch_add(1, Ordering::Relaxed);
        Some(OpenedEpisode {
            door,
            bucket,
            previous,
        })
    }

    /// Un-claim a latch this terminal cannot attribute (no coord session id
    /// yet), so the bucket is not burned — the same not-burned outcome #1829's
    /// operator-touch watcher gets by latching only after a successful
    /// enqueue. Only succeeds if the slot still holds this bucket; if a write
    /// has claimed another since, that claim stands and this is a no-op beyond
    /// the counters.
    pub fn release(&self, episode: OpenedEpisode) {
        let _ = self.last_bucket[episode.door.channel.index()].compare_exchange(
            episode.bucket,
            episode.previous,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        self.opened.fetch_sub(1, Ordering::Relaxed);
        COUNTERS.released.fetch_add(1, Ordering::Relaxed);
    }

    /// How many latches this terminal holds open.
    pub fn opened(&self) -> u64 {
        self.opened.load(Ordering::Relaxed)
    }

    /// How many `session_state_at_input` grid reads this terminal has taken.
    pub fn state_reads(&self) -> u64 {
        self.state_reads.load(Ordering::Relaxed)
    }

    /// How many episodes this terminal handed to the outbox consumer.
    pub fn enqueued(&self) -> u64 {
        self.enqueued.load(Ordering::Relaxed)
    }
}

// ===========================================================================
// Payload
// ===========================================================================

/// The caller-formed idempotency key: `<session_id>:input:<channel>:<bucket>`,
/// where `<session_id>` is the COORD session id. coord tenant-prefixes it
/// before storing (the operator-touch route's `stored_idempotency_key`).
pub fn idempotency_key(coord_session_id: Uuid, channel: Channel, bucket: i64) -> String {
    format!("{coord_session_id}:input:{}:{bucket}", channel.as_str())
}

/// Bucket start as RFC 3339 UTC, whole seconds.
fn bucket_start_rfc3339(bucket: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(bucket, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The `POST /coord/sessions/operator-input` body, forwarded verbatim by the
/// outbox drain. No tenant or device (coord takes both from the device JWT),
/// no content, no byte count. `claude_code_session_id` is the harness session
/// coord attributes the row to (module header, "Session attribution"),
/// omitted when unknown rather than sent empty.
pub fn input_payload(
    coord_session_id: Uuid,
    harness_session_id: Option<Uuid>,
    episode: OpenedEpisode,
    state: SessionStateAtInput,
) -> Value {
    let mut body = json!({
        "channel": episode.door.channel.as_str(),
        "actor_class": episode.door.actor_class.as_str(),
        "session_state_at_input": state.as_str(),
        "occurred_at": bucket_start_rfc3339(episode.bucket),
        "idempotency_key": idempotency_key(coord_session_id, episode.door.channel, episode.bucket),
    });
    if let Some(id) = harness_session_id {
        body["claude_code_session_id"] = Value::String(id.to_string());
    }
    body
}

// ===========================================================================
// The funnel hook
// ===========================================================================

/// Called by [`TerminalSession::write`] (for non-control-response chunks) and
/// [`TerminalSession::submit_prompt`] once the input is on the wire, under the
/// PTY writer lock. Never fails, and never waits on the PTY reader: one
/// atomic `swap` per write. On the one write per bucket that opens a latch it
/// also takes the `coord_session_id` lock (a blocking `lock()`, held by every
/// holder only for a copy), a `try_lock` grid copy, and the queue's lock for a
/// non-blocking `try_send` — and, on the process's first episode, after the
/// consumer was lost, or once a failed spawn's backoff has run out, that lock
/// also covers spawning the consumer thread.
///
/// A terminal with no coord session id yet has nothing to attribute the input
/// to — the same skip `operator_touch_watch` makes. The latch is rolled back
/// ([`InputEpisodes::release`]) so the bucket is not burned, and the write is
/// counted `unattributed` rather than silently vanishing. On such a terminal
/// every input write re-opens and re-releases, so `unattributed` counts
/// WRITES, not episodes.
pub fn on_input(session: &TerminalSession, caller: &PtyWriteCaller, now_unix_secs: i64) {
    // Operator-touch close signal (plan `2026-10-05-operator-touch-close-path`
    // Phase 3, D4): the first input after a touch opened closes it, worded
    // from this same door classification. Ahead of the latch on purpose — an
    // automated door opens no input episode but still closes a touch as
    // `self_resolved`, and every keystroke (not just the latch-opening one)
    // must see an open that appeared mid-bucket. Never blocks.
    crate::session::operator_touch_close::on_terminal_input(session.id(), caller);
    if actor_class_of(caller) == Some(ActorClass::Human) {
        session.persons_use().used(now_unix_secs * 1000);
    }
    let Some(episode) = session
        .operator_input_episodes()
        .observe(caller, now_unix_secs)
    else {
        return;
    };
    let episodes = session.operator_input_episodes();
    let Some(coord_session_id) = session.coord_session_id() else {
        episodes.release(episode);
        COUNTERS.unattributed.fetch_add(1, Ordering::Relaxed);
        return;
    };
    episodes.state_reads.fetch_add(1, Ordering::Relaxed);
    let state = SessionStateAtInput::from_snapshot(session.try_grid_text());
    let harness_session_id = Uuid::parse_str(session.pinned_session_id().trim()).ok();
    if enqueue(Pending {
        coord_session_id,
        payload: input_payload(coord_session_id, harness_session_id, episode, state),
    }) {
        episodes.enqueued.fetch_add(1, Ordering::Relaxed);
    }
}

// ===========================================================================
// Off-path queue → durable outbox
// ===========================================================================

/// Bound on events waiting for the outbox thread. At ≤1 event per terminal
/// per channel per minute this only fills if the outbox append itself is
/// wedged, and then dropping is the right answer.
pub const QUEUE_CAPACITY: usize = 256;

struct Pending {
    coord_session_id: Uuid,
    payload: Value,
}

/// How long after a FAILED consumer spawn the next episode may try again, so
/// a box that cannot spawn threads does not try on every episode. Measured on
/// the monotonic clock, so a wall-clock step cannot stretch it.
pub const RESPAWN_BACKOFF: Duration = Duration::from_secs(60);

/// The process's outbox consumer queue.
static QUEUE: Mutex<ConsumerQueue> = Mutex::new(ConsumerQueue::new());

/// Why an episode that reached attribution was lost before the outbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropReason {
    /// The consumer's queue was full.
    QueueFull,
    /// No consumer: a spawn failed, or is backing off after one that did.
    NoConsumer,
    /// The consumer had no session registry to append through.
    NoRegistry,
    /// The outbox append returned an error.
    AppendFailed,
    /// The outbox append panicked; the consumer caught it and carried on.
    AppendPanicked,
}

fn note_dropped(reason: DropReason) {
    COUNTERS.dropped.fetch_add(1, Ordering::Relaxed);
    let by_reason = match reason {
        DropReason::QueueFull => &COUNTERS.dropped_queue_full,
        DropReason::NoConsumer => &COUNTERS.dropped_no_consumer,
        DropReason::NoRegistry => &COUNTERS.dropped_no_registry,
        DropReason::AppendFailed => &COUNTERS.dropped_append_failed,
        DropReason::AppendPanicked => &COUNTERS.dropped_append_panicked,
    };
    by_reason.fetch_add(1, Ordering::Relaxed);
}

/// The outbox consumer's queue: its sender, and when a spawn last failed. The
/// process has one ([`QUEUE`]); the spawn is a parameter, so a test drives the
/// respawn and the backoff without touching the process's consumer.
struct ConsumerQueue {
    /// `None` until the first episode, and again once the consumer is found
    /// gone.
    sender: Option<SyncSender<Pending>>,
    /// When the last spawn FAILED, if one has.
    last_spawn_failure: Option<Instant>,
}

impl ConsumerQueue {
    const fn new() -> Self {
        Self {
            sender: None,
            last_spawn_failure: None,
        }
    }

    /// Hand one event to the consumer, spawning one through `spawn` when there
    /// is none. `true` iff it was queued. A consumer found gone
    /// (`Disconnected`) is replaced and the event offered to the new one, so a
    /// lost consumer costs nothing beyond the respawn.
    fn enqueue<S>(&mut self, pending: Pending, now: Instant, mut spawn: S) -> bool
    where
        S: FnMut() -> std::io::Result<SyncSender<Pending>>,
    {
        let mut pending = pending;
        // The live consumer, then — if it turns out to be gone — one fresh one.
        for _ in 0..2 {
            if self.sender.is_none() {
                self.sender = self.try_spawn(now, &mut spawn);
            }
            let Some(tx) = self.sender.as_ref() else {
                note_dropped(DropReason::NoConsumer);
                return false;
            };
            match tx.try_send(pending) {
                Ok(()) => return true,
                Err(TrySendError::Full(_)) => {
                    note_dropped(DropReason::QueueFull);
                    return false;
                }
                Err(TrySendError::Disconnected(back)) => {
                    COUNTERS.consumers_lost.fetch_add(1, Ordering::Relaxed);
                    warn!("operator_input: the outbox consumer is gone — spawning a new one");
                    self.sender = None;
                    pending = back;
                }
            }
        }
        note_dropped(DropReason::NoConsumer);
        false
    }

    /// Spawn a consumer and return its sender, or `None` when the spawn fails
    /// or a failed one is less than [`RESPAWN_BACKOFF`] before `now`.
    fn try_spawn<S>(&mut self, now: Instant, spawn: &mut S) -> Option<SyncSender<Pending>>
    where
        S: FnMut() -> std::io::Result<SyncSender<Pending>>,
    {
        if self
            .last_spawn_failure
            .is_some_and(|failed| now.saturating_duration_since(failed) < RESPAWN_BACKOFF)
        {
            return None;
        }
        match spawn() {
            Ok(tx) => {
                COUNTERS.consumers_spawned.fetch_add(1, Ordering::Relaxed);
                Some(tx)
            }
            Err(e) => {
                self.last_spawn_failure = Some(now);
                COUNTERS.spawn_failures.fetch_add(1, Ordering::Relaxed);
                warn!(
                    error = %e,
                    retry_after_secs = RESPAWN_BACKOFF.as_secs(),
                    "operator_input: the outbox consumer did not spawn — input events drop until \
                     a later spawn succeeds"
                );
                None
            }
        }
    }
}

/// Hand one event to the process's outbox consumer. `true` iff it was queued.
fn enqueue(pending: Pending) -> bool {
    QUEUE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .enqueue(pending, Instant::now(), spawn_consumer)
}

/// Spawn the consumer thread and return its sender.
fn spawn_consumer() -> std::io::Result<SyncSender<Pending>> {
    let (tx, rx) = sync_channel::<Pending>(QUEUE_CAPACITY);
    std::thread::Builder::new()
        .name("operator-input-outbox".to_string())
        .spawn(move || consume(rx))
        .map(|_| tx)
}

/// Counts a consumer as running for exactly as long as its thread runs —
/// including through an unwind, so `/health` never reports a dead consumer
/// as alive.
struct RunningConsumer;

impl RunningConsumer {
    fn enter() -> Self {
        COUNTERS.consumers_running.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for RunningConsumer {
    fn drop(&mut self) {
        COUNTERS.consumers_running.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The consumer thread: append each event until every sender is gone.
fn consume(rx: Receiver<Pending>) {
    let _running = RunningConsumer::enter();
    for pending in rx {
        append_guarded(pending, append_to_outbox);
    }
}

/// Append one event, catching a panic so it costs that event and never the
/// consumer: `OutboxWriter::record` `.expect()`s its locks, and before this a
/// single panic ended the only consumer for the rest of the process.
fn append_guarded(pending: Pending, append: fn(Pending)) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| append(pending)));
    if result.is_err() {
        note_dropped(DropReason::AppendPanicked);
        warn!(
            "operator_input: an outbox append panicked — that event dropped, the consumer runs on"
        );
    }
}

/// On the outbox thread: append one event. Best-effort, same posture as
/// `operator_touch::emit` — a failure is counted and logged, never retried
/// here (the outbox drain owns retries once a row is durable).
fn append_to_outbox(pending: Pending) {
    use tauri::Manager;
    let registry = crate::tauri_app_handle::current().and_then(|app| {
        app.try_state::<Arc<crate::session::SessionRegistry>>()
            .map(|s| s.inner().clone())
    });
    let Some(registry) = registry else {
        note_dropped(DropReason::NoRegistry);
        warn!(
            coord_session = %pending.coord_session_id,
            "operator_input: no session registry — input event dropped"
        );
        return;
    };
    match registry.coord_sync().outbox().record(
        registry.machine_id(),
        pending.coord_session_id,
        crate::session::SessionEventKind::OperatorInput,
        pending.payload,
    ) {
        Ok(_) => {
            COUNTERS.emitted.fetch_add(1, Ordering::Relaxed);
        }
        Err(e) => {
            note_dropped(DropReason::AppendFailed);
            warn!(
                coord_session = %pending.coord_session_id,
                error = %e,
                "operator_input: outbox append failed — input event dropped"
            );
        }
    }
}

// ===========================================================================
// Delivery — coord's answer to each row the outbox drain sent
// ===========================================================================

/// What became of one row the outbox drain sent to coord. `emitted` stops at
/// the durable outbox; these count coord's answer, because coord's route fails
/// OPEN (every database outcome is a 200 with `recorded` and a named
/// `outcome`), so a box whose rows all vanish otherwise reads exactly like a
/// healthy one. Counted by the drain (`session::coord_sync`) once the row's
/// outbox ACK lands, so a row re-pushed after a failed ACK counts once; read
/// in `/health` `operatorInput.delivery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// 2xx, `recorded: true`: coord inserted the row, or already had it.
    Recorded,
    /// 2xx, `recorded: false`: coord answered and stored nothing, for the
    /// `outcome` it named. Coord's own posture names the observation lost
    /// ("the observation is lost; the caller is not"). Only a
    /// `db_unavailable` answer is retried first ([`Self::retry_may_store`]),
    /// within the best-effort budget a 5xx gets.
    NotRecorded(LostOutcome),
    /// 2xx whose body does not say whether a row was stored: UNKNOWN, never
    /// counted as stored or as lost.
    Unconfirmed,
    /// A 4xx other than 409 (a 422 vocabulary refusal, a 401): the drain
    /// ACK-dropped the row.
    Refused,
    /// A 5xx or a transport failure on every attempt of the best-effort
    /// budget: the drain dropped the row.
    DroppedAfterRetries,
}

impl Delivery {
    /// Whether coord took the row: it stored it, or answered 2xx without
    /// saying. A `recorded: false` answer is coord unable to write, which says
    /// nothing about whether coord is serving other rows.
    pub fn coord_took_it(self) -> bool {
        matches!(self, Self::Recorded | Self::Unconfirmed)
    }

    /// Whether a retry could store a row coord answered this way. A database
    /// outage might clear within the best-effort budget, which is three
    /// attempts about a second apart (`coord_sync.rs`): a blip, not a
    /// failover. A pending migration or a token with no tenant cannot clear
    /// that way, and an outcome this build does not know is not guessed at.
    pub fn retry_may_store(self) -> bool {
        matches!(self, Self::NotRecorded(LostOutcome::DbUnavailable))
    }
}

/// The `outcome` of a 2xx that stored nothing — coord's `RecordOutcome` words
/// for the three losses, and any other word this build does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LostOutcome {
    /// `schema_migration_pending`: coord deployed ahead of the table.
    SchemaMigrationPending,
    /// `db_unavailable`: any other database failure.
    DbUnavailable,
    /// `token_carries_no_tenant`: coord counts this one nowhere, so this is the
    /// only place it shows.
    TokenCarriesNoTenant,
    /// `recorded: false` under an `outcome` this build does not know.
    Other,
}

/// Read coord's 2xx answer (`{ok, recorded, outcome, …}`). Only a body saying
/// `recorded: true` proves a row exists, and only `recorded: false` proves
/// none does; a body saying neither is [`Delivery::Unconfirmed`].
pub fn delivery_of_answer(answer: &Value) -> Delivery {
    match answer.get("recorded").and_then(Value::as_bool) {
        Some(true) => Delivery::Recorded,
        Some(false) => Delivery::NotRecorded(match answer.get("outcome").and_then(Value::as_str) {
            Some("schema_migration_pending") => LostOutcome::SchemaMigrationPending,
            Some("db_unavailable") => LostOutcome::DbUnavailable,
            Some("token_carries_no_tenant") => LostOutcome::TokenCarriesNoTenant,
            _ => LostOutcome::Other,
        }),
        None => Delivery::Unconfirmed,
    }
}

/// Count one row's [`Delivery`].
pub fn note_delivery(delivery: Delivery) {
    let counter = match delivery {
        Delivery::Recorded => &DELIVERY.recorded,
        Delivery::NotRecorded(LostOutcome::SchemaMigrationPending) => {
            &DELIVERY.not_recorded_schema_migration_pending
        }
        Delivery::NotRecorded(LostOutcome::DbUnavailable) => &DELIVERY.not_recorded_db_unavailable,
        Delivery::NotRecorded(LostOutcome::TokenCarriesNoTenant) => {
            &DELIVERY.not_recorded_token_carries_no_tenant
        }
        Delivery::NotRecorded(LostOutcome::Other) => &DELIVERY.not_recorded_other,
        Delivery::Unconfirmed => &DELIVERY.unconfirmed,
        Delivery::Refused => &DELIVERY.refused,
        Delivery::DroppedAfterRetries => &DELIVERY.dropped_after_retries,
    };
    counter.fetch_add(1, Ordering::Relaxed);
}

struct DeliveryCounters {
    recorded: AtomicU64,
    not_recorded_schema_migration_pending: AtomicU64,
    not_recorded_db_unavailable: AtomicU64,
    not_recorded_token_carries_no_tenant: AtomicU64,
    not_recorded_other: AtomicU64,
    unconfirmed: AtomicU64,
    refused: AtomicU64,
    dropped_after_retries: AtomicU64,
}

static DELIVERY: DeliveryCounters = DeliveryCounters {
    recorded: AtomicU64::new(0),
    not_recorded_schema_migration_pending: AtomicU64::new(0),
    not_recorded_db_unavailable: AtomicU64::new(0),
    not_recorded_token_carries_no_tenant: AtomicU64::new(0),
    not_recorded_other: AtomicU64::new(0),
    unconfirmed: AtomicU64::new(0),
    refused: AtomicU64::new(0),
    dropped_after_retries: AtomicU64::new(0),
};

// ===========================================================================
// /health
// ===========================================================================

struct Counters {
    /// Latch claims, process-wide. MONOTONIC — a rolled-back claim is not
    /// subtracted here but counted in `released`, so `latched - released` is
    /// the episodes that went on to attribution.
    latched: AtomicU64,
    /// Claims rolled back because the terminal had no coord session id yet
    /// ([`InputEpisodes::release`]). Moves with `unattributed`.
    released: AtomicU64,
    /// Appended to the durable outbox.
    emitted: AtomicU64,
    /// Opened but lost before the outbox — the sum of the `dropped_*` reasons.
    dropped: AtomicU64,
    dropped_queue_full: AtomicU64,
    dropped_no_consumer: AtomicU64,
    dropped_no_registry: AtomicU64,
    dropped_append_failed: AtomicU64,
    dropped_append_panicked: AtomicU64,
    /// Opened on a terminal with no coord session id to attribute it to.
    unattributed: AtomicU64,
    /// Input writes seen (after the control-response exclusion), by class.
    seen_human: AtomicU64,
    seen_unknown: AtomicU64,
    seen_automated: AtomicU64,
    /// Outbox consumer threads running right now (0 or 1 outside a race).
    consumers_running: AtomicU64,
    /// Consumers ever spawned; more than one means one was replaced.
    consumers_spawned: AtomicU64,
    /// Spawns that failed.
    spawn_failures: AtomicU64,
    /// Consumers found gone (`Disconnected`) and replaced.
    consumers_lost: AtomicU64,
}

static COUNTERS: Counters = Counters {
    latched: AtomicU64::new(0),
    released: AtomicU64::new(0),
    emitted: AtomicU64::new(0),
    dropped: AtomicU64::new(0),
    dropped_queue_full: AtomicU64::new(0),
    dropped_no_consumer: AtomicU64::new(0),
    dropped_no_registry: AtomicU64::new(0),
    dropped_append_failed: AtomicU64::new(0),
    dropped_append_panicked: AtomicU64::new(0),
    unattributed: AtomicU64::new(0),
    seen_human: AtomicU64::new(0),
    seen_unknown: AtomicU64::new(0),
    seen_automated: AtomicU64::new(0),
    consumers_running: AtomicU64::new(0),
    consumers_spawned: AtomicU64::new(0),
    spawn_failures: AtomicU64::new(0),
    consumers_lost: AtomicU64::new(0),
};

/// The `/health` `operatorInput` block. `emitter: true` says this build
/// carries the emitter; whether it is WORKING is the rest of the block.
/// coord's coverage read counts a device as emitting only once a row lands,
/// so this block is the place to tell a silent box from one without the
/// emitter, and one whose rows are lost from one whose rows land:
///
/// - `latched` is monotonic; `released` counts claims rolled back for want of
///   a coord session id, so `latched - released` is what reached attribution,
///   then `emitted` (appended to the durable outbox) or `dropped`, by
///   `dropped_by_reason`.
/// - `consumer` is the outbox thread: `running: false` with `spawned: 0` is a
///   box that has had no attributed episode yet; `running: false` after a
///   spawn, or `spawn_failures` / `lost` climbing, is a consumer in trouble.
/// - `delivery` is coord's answer to each row the drain sent ([`Delivery`]):
///   `recorded`, `not_recorded` by coord's `outcome`, `unconfirmed`,
///   `refused`, `dropped_after_retries`.
/// - `by_caller_class.automated` climbing while nothing is emitted for it is
///   the proof automated writers are seen and deliberately not recorded.
pub fn health_json() -> Value {
    let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
    json!({
        "emitter": true,
        "emitted": n(&COUNTERS.emitted),
        "latched": n(&COUNTERS.latched),
        "released": n(&COUNTERS.released),
        "dropped": n(&COUNTERS.dropped),
        "dropped_by_reason": {
            "queue_full": n(&COUNTERS.dropped_queue_full),
            "no_consumer": n(&COUNTERS.dropped_no_consumer),
            "no_registry": n(&COUNTERS.dropped_no_registry),
            "append_failed": n(&COUNTERS.dropped_append_failed),
            "append_panicked": n(&COUNTERS.dropped_append_panicked),
        },
        "unattributed": n(&COUNTERS.unattributed),
        "consumer": {
            "running": n(&COUNTERS.consumers_running) > 0,
            "spawned": n(&COUNTERS.consumers_spawned),
            "spawn_failures": n(&COUNTERS.spawn_failures),
            "lost": n(&COUNTERS.consumers_lost),
        },
        "delivery": {
            "recorded": n(&DELIVERY.recorded),
            "not_recorded": {
                "schema_migration_pending": n(&DELIVERY.not_recorded_schema_migration_pending),
                "db_unavailable": n(&DELIVERY.not_recorded_db_unavailable),
                "token_carries_no_tenant": n(&DELIVERY.not_recorded_token_carries_no_tenant),
                "other": n(&DELIVERY.not_recorded_other),
            },
            "unconfirmed": n(&DELIVERY.unconfirmed),
            "refused": n(&DELIVERY.refused),
            "dropped_after_retries": n(&DELIVERY.dropped_after_retries),
        },
        "by_caller_class": {
            "human": n(&COUNTERS.seen_human),
            "unknown": n(&COUNTERS.seen_unknown),
            "automated": n(&COUNTERS.seen_automated),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::input_funnel::RelayInputProvenance;

    /// A relayed frame admitted under an attach grant (the gate's `remote`
    /// arm), as opposed to `RelayInputProvenance::default()`, the
    /// operator-web path.
    fn granted() -> RelayInputProvenance {
        RelayInputProvenance {
            remote_block: true,
            ..RelayInputProvenance::default()
        }
    }

    /// Only what a person did counts as a person's use of the tab. A write of
    /// the runner's own does not, and neither does one whose author is unknown.
    #[test]
    fn only_a_persons_input_is_a_persons_use() {
        for (caller, class) in every_caller_with_expected_class() {
            let session = crate::terminal::session::tests::make_test_session_with_id("t1");
            assert_eq!(session.persons_use().last_used(), None);
            on_input(&session, &caller, 1_000);
            let expected = (class == Some(ActorClass::Human)).then_some(1_000_000);
            assert_eq!(session.persons_use().last_used(), expected, "{caller:?}");
        }
    }

    #[test]
    fn the_keyboard_in_front_is_not_a_use() {
        let tab = PersonsUse::default();
        tab.in_front(2_000);
        tab.in_front(1_000);
        assert_eq!(tab.last_in_front(), Some(2_000));
        assert_eq!(tab.last_used(), None);
    }

    /// Every [`PtyWriteCaller`] variant, with its expected actor class. The
    /// compile-time guarantee lives in [`classify`]'s wildcard-free match. The
    /// `match` below is wildcard-free too, so a new variant forces a decision
    /// here — but nothing forces it into the `callers` vec, and the length
    /// check only catches that if someone updates the number. Keep both in
    /// step with the enum by hand.
    fn every_caller_with_expected_class() -> Vec<(PtyWriteCaller, Option<ActorClass>)> {
        let callers = vec![
            PtyWriteCaller::HttpSubmitPrompt,
            PtyWriteCaller::LoopingAgentNudge,
            PtyWriteCaller::AccountMigration,
            PtyWriteCaller::SessionMessagePoller,
            PtyWriteCaller::AutoResponse {
                rule_id: "r1".to_string(),
            },
            PtyWriteCaller::WorkerSession,
            PtyWriteCaller::ReviewNotes,
            PtyWriteCaller::TauriTerminalWrite,
            PtyWriteCaller::TauriOperatorAction,
            PtyWriteCaller::TauriAutoApprove,
            PtyWriteCaller::TauriLaunch,
            PtyWriteCaller::TauriUiBridgeAction,
            PtyWriteCaller::TauriTerminalWriteUnspecified,
            PtyWriteCaller::TauriInvokeProxy,
            PtyWriteCaller::RemoteTerminalInput(RelayInputProvenance::default()),
            PtyWriteCaller::RemoteTerminalInput(granted()),
            PtyWriteCaller::HttpWrite,
            PtyWriteCaller::WebSocketInput,
            PtyWriteCaller::PtyTransport,
            PtyWriteCaller::ClaudeCliTransport,
            PtyWriteCaller::LaunchInitialCommand,
            PtyWriteCaller::HttpCreateInitialCommand,
            PtyWriteCaller::StewardLaunchCommand,
            PtyWriteCaller::GracefulExit,
            PtyWriteCaller::FinishTakenBack,
            PtyWriteCaller::Test,
        ];
        callers
            .into_iter()
            .map(|c| {
                let expected = match &c {
                    PtyWriteCaller::TauriTerminalWrite | PtyWriteCaller::TauriOperatorAction => {
                        Some(ActorClass::Human)
                    }
                    PtyWriteCaller::RemoteTerminalInput(p) if !p.remote_block => {
                        Some(ActorClass::Human)
                    }
                    PtyWriteCaller::RemoteTerminalInput(_) => Some(ActorClass::Unknown),
                    PtyWriteCaller::TauriInvokeProxy
                    | PtyWriteCaller::HttpWrite
                    | PtyWriteCaller::WebSocketInput
                    | PtyWriteCaller::HttpSubmitPrompt
                    | PtyWriteCaller::ReviewNotes
                    | PtyWriteCaller::TauriUiBridgeAction
                    | PtyWriteCaller::TauriTerminalWriteUnspecified => Some(ActorClass::Unknown),
                    PtyWriteCaller::LoopingAgentNudge
                    | PtyWriteCaller::AccountMigration
                    | PtyWriteCaller::SessionMessagePoller
                    | PtyWriteCaller::AutoResponse { .. }
                    | PtyWriteCaller::WorkerSession
                    | PtyWriteCaller::PtyTransport
                    | PtyWriteCaller::ClaudeCliTransport
                    | PtyWriteCaller::LaunchInitialCommand
                    | PtyWriteCaller::HttpCreateInitialCommand
                    | PtyWriteCaller::StewardLaunchCommand
                    | PtyWriteCaller::GracefulExit
                    | PtyWriteCaller::FinishTakenBack
                    | PtyWriteCaller::TauriAutoApprove
                    | PtyWriteCaller::TauriLaunch
                    | PtyWriteCaller::Test => None,
                };
                (c, expected)
            })
            .collect()
    }

    #[test]
    fn exactly_three_doors_are_human_eight_are_unknown_and_the_rest_emit_nothing() {
        let table = every_caller_with_expected_class();
        assert_eq!(
            table.len(),
            26,
            "24 production variants + Test, the relayed one once per gate arm"
        );
        for (caller, expected) in &table {
            assert_eq!(actor_class_of(caller), *expected, "{caller}");
        }
        let count = |want: Option<ActorClass>| {
            table
                .iter()
                .filter(|(c, _)| actor_class_of(c) == want)
                .count()
        };
        assert_eq!(count(Some(ActorClass::Human)), 3);
        assert_eq!(count(Some(ActorClass::Unknown)), 8);
        assert_eq!(count(None), 15);
    }

    #[test]
    fn channels_follow_the_door() {
        let ch = |c: PtyWriteCaller| classify(&c).map(|d| d.channel);
        for c in [
            PtyWriteCaller::TauriTerminalWrite,
            PtyWriteCaller::TauriOperatorAction,
            PtyWriteCaller::TauriTerminalWriteUnspecified,
        ] {
            assert_eq!(ch(c), Some(Channel::LocalTerminal));
        }
        // Both gate arms report under the remote channel; only the class differs.
        for p in [RelayInputProvenance::default(), granted()] {
            assert_eq!(
                ch(PtyWriteCaller::RemoteTerminalInput(p)),
                Some(Channel::RemoteTerminal)
            );
        }
        for c in [
            PtyWriteCaller::TauriInvokeProxy,
            PtyWriteCaller::HttpWrite,
            PtyWriteCaller::WebSocketInput,
            PtyWriteCaller::HttpSubmitPrompt,
            PtyWriteCaller::ReviewNotes,
            PtyWriteCaller::TauriUiBridgeAction,
        ] {
            assert_eq!(ch(c), Some(Channel::RunnerHttp));
        }
    }

    /// Every word this module sends is one coord's device door accepts: the
    /// channels against `DEVICE_POSTABLE_CHANNELS` (a device posting one of
    /// coord's own three channels is a typed 422), the classes against
    /// `ACCEPTED_ACTOR_CLASSES`, the states against `ACCEPTED_SESSION_STATES`
    /// (qontinui-coord `crates/coord/src/operator_inputs.rs`). Copied rather
    /// than imported — coord is another repo — so a drift on either side shows
    /// up here as a mismatch, not as a 422 on every POST.
    #[test]
    fn every_word_sent_is_in_coords_device_postable_vocabularies() {
        const DEVICE_POSTABLE_CHANNELS: [&str; 3] =
            ["local_terminal", "remote_terminal", "runner_http"];
        const ACCEPTED_ACTOR_CLASSES: [&str; 2] = ["human", "unknown"];
        const ACCEPTED_SESSION_STATES: [&str; 3] = ["at_prompt", "working", "unknown"];
        let channels = [
            Channel::LocalTerminal,
            Channel::RemoteTerminal,
            Channel::RunnerHttp,
        ]
        .map(Channel::as_str);
        assert_eq!(channels, DEVICE_POSTABLE_CHANNELS);
        assert_eq!(
            [ActorClass::Human, ActorClass::Unknown].map(ActorClass::as_str),
            ACCEPTED_ACTOR_CLASSES
        );
        let states = [
            SessionStateAtInput::AtPrompt,
            SessionStateAtInput::Working,
            SessionStateAtInput::Unknown,
        ]
        .map(SessionStateAtInput::as_str);
        assert_eq!(states, ACCEPTED_SESSION_STATES);
        // Every door a producer classifies into uses one of those channels.
        for (caller, _) in every_caller_with_expected_class() {
            if let Some(door) = classify(&caller) {
                assert!(
                    DEVICE_POSTABLE_CHANNELS.contains(&door.channel.as_str()),
                    "{caller}"
                );
            }
        }
    }

    #[test]
    fn five_hundred_writes_in_one_bucket_open_exactly_one_episode() {
        let latch = InputEpisodes::default();
        let bucket_start = 1_726_000_020;
        let opened = (0..500)
            .filter_map(|i| {
                latch.observe(&PtyWriteCaller::TauriTerminalWrite, bucket_start + (i % 60))
            })
            .count();
        assert_eq!(opened, 1);
        assert_eq!(latch.opened(), 1);
        // The next bucket re-arms.
        assert!(latch
            .observe(&PtyWriteCaller::TauriTerminalWrite, bucket_start + 60)
            .is_some());
    }

    /// A backward clock step re-arms the latch for the earlier bucket instead
    /// of suppressing every write until the clock passes the last claimed one:
    /// the re-opened bucket carries the key it carried before, which coord
    /// stores `ON CONFLICT DO NOTHING`, so the cost is a round trip. Within the
    /// re-armed bucket it still opens once.
    #[test]
    fn a_backward_clock_step_re_arms_the_latch_instead_of_suppressing_input() {
        let latch = InputEpisodes::default();
        let t = 1_726_000_020;
        assert!(latch
            .observe(&PtyWriteCaller::TauriTerminalWrite, t + 60)
            .is_some());
        assert!(
            latch
                .observe(&PtyWriteCaller::TauriTerminalWrite, t - 3600)
                .is_some(),
            "a write after the clock stepped back is input and must open"
        );
        assert!(
            latch
                .observe(&PtyWriteCaller::TauriTerminalWrite, t - 3590)
                .is_none(),
            "the re-armed bucket opens once, not per keystroke"
        );
        assert_eq!(latch.opened(), 2);
    }

    /// L1: a released (unattributable) opening does not burn the bucket.
    #[test]
    fn a_released_latch_re_opens_in_the_same_bucket() {
        let latch = InputEpisodes::default();
        let t = 1_726_000_020;
        let first = latch
            .observe(&PtyWriteCaller::TauriTerminalWrite, t)
            .expect("first write opens");
        assert_eq!(first.previous, NEVER);
        latch.release(first);
        assert_eq!(latch.opened(), 0);
        let again = latch
            .observe(&PtyWriteCaller::TauriTerminalWrite, t + 5)
            .expect("the bucket was not burned");
        assert_eq!(again.bucket, first.bucket);
        assert_eq!(latch.opened(), 1);
    }

    /// A release that lost the race to a LATER bucket leaves that claim alone.
    #[test]
    fn release_never_rolls_back_a_later_claim() {
        let latch = InputEpisodes::default();
        let t = 1_726_000_020;
        let stale = latch
            .observe(&PtyWriteCaller::TauriTerminalWrite, t)
            .expect("opens");
        latch
            .observe(&PtyWriteCaller::TauriTerminalWrite, t + 60)
            .expect("next bucket opens");
        latch.release(stale);
        assert!(
            latch
                .observe(&PtyWriteCaller::TauriTerminalWrite, t + 61)
                .is_none(),
            "the later bucket's claim must survive the stale release"
        );
    }

    #[test]
    fn the_latch_is_per_channel() {
        let latch = InputEpisodes::default();
        let t = 1_726_000_020;
        assert!(latch
            .observe(&PtyWriteCaller::TauriTerminalWrite, t)
            .is_some());
        assert!(latch.observe(&PtyWriteCaller::HttpWrite, t).is_some());
        assert!(latch
            .observe(
                &PtyWriteCaller::RemoteTerminalInput(RelayInputProvenance::default()),
                t
            )
            .is_some());
        // A granted relayed write is `unknown`, not `human`, but it rides the
        // same `remote_terminal` channel, so it opens no second episode in
        // that minute: the bucket's row keeps the class of the door that
        // opened it, matching coord's channel-and-bucket idempotency key.
        assert!(latch
            .observe(&PtyWriteCaller::RemoteTerminalInput(granted()), t)
            .is_none());
        // Two ambiguous doors share `runner_http` — one episode between them.
        assert!(latch.observe(&PtyWriteCaller::WebSocketInput, t).is_none());
        assert_eq!(latch.opened(), 3);
    }

    #[test]
    fn automated_writes_never_open_a_latch() {
        let latch = InputEpisodes::default();
        for (caller, expected) in every_caller_with_expected_class() {
            if expected.is_none() {
                assert!(latch.observe(&caller, 1_726_000_020).is_none(), "{caller}");
            }
        }
        assert_eq!(latch.opened(), 0);
    }

    #[test]
    fn payload_carries_the_contract_fields_and_nothing_else() {
        let sid = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let episode = OpenedEpisode {
            door: Door {
                actor_class: ActorClass::Human,
                channel: Channel::LocalTerminal,
            },
            bucket: 1_726_000_020,
            previous: NEVER,
        };
        let harness = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let body = input_payload(sid, Some(harness), episode, SessionStateAtInput::Working);
        assert_eq!(body["claude_code_session_id"], harness.to_string());
        assert_eq!(body["channel"], "local_terminal");
        assert_eq!(body["actor_class"], "human");
        assert_eq!(body["session_state_at_input"], "working");
        assert_eq!(body["occurred_at"], "2024-09-10T20:27:00Z");
        assert_eq!(
            body["idempotency_key"],
            "11111111-1111-4111-8111-111111111111:input:local_terminal:1726000020"
        );
        let mut keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "actor_class",
                "channel",
                "claude_code_session_id",
                "idempotency_key",
                "occurred_at",
                "session_state_at_input",
            ],
            "no tenant, no content, no byte count"
        );
        // An unknown harness session is OMITTED, never sent empty: coord then
        // records the row with no session (Unavailable) — the input still
        // happened, so it is counted, never guessed onto a session.
        let body = input_payload(sid, None, episode, SessionStateAtInput::Working);
        assert!(body.get("claude_code_session_id").is_none());
        assert!(
            body.get("session_id").is_none(),
            "coord reads no `session_id`"
        );
        assert_eq!(body.as_object().unwrap().len(), 5);
    }

    #[test]
    fn state_is_unknown_without_a_snapshot_and_observed_with_one() {
        assert_eq!(
            SessionStateAtInput::from_snapshot(None),
            SessionStateAtInput::Unknown
        );
        let idle = vec!["some output".to_string(), "❯ ".to_string()];
        assert_eq!(
            SessionStateAtInput::from_snapshot(Some((idle, 1))),
            SessionStateAtInput::AtPrompt
        );
        let busy = vec![
            "✻ Thinking… (esc to interrupt)".to_string(),
            "❯ ".to_string(),
        ];
        assert_eq!(
            SessionStateAtInput::from_snapshot(Some((busy, 1))),
            SessionStateAtInput::Working
        );
    }

    #[test]
    fn health_block_carries_the_declared_keys() {
        let h = health_json();
        assert_eq!(h["emitter"], true);
        for k in ["emitted", "latched", "released", "dropped", "unattributed"] {
            assert!(h[k].is_u64(), "{k}");
        }
        for k in [
            "queue_full",
            "no_consumer",
            "no_registry",
            "append_failed",
            "append_panicked",
        ] {
            assert!(h["dropped_by_reason"][k].is_u64(), "dropped_by_reason.{k}");
        }
        assert!(h["consumer"]["running"].is_boolean());
        for k in ["spawned", "spawn_failures", "lost"] {
            assert!(h["consumer"][k].is_u64(), "consumer.{k}");
        }
        for k in [
            "recorded",
            "unconfirmed",
            "refused",
            "dropped_after_retries",
        ] {
            assert!(h["delivery"][k].is_u64(), "delivery.{k}");
        }
        for k in [
            "schema_migration_pending",
            "db_unavailable",
            "token_carries_no_tenant",
            "other",
        ] {
            assert!(
                h["delivery"]["not_recorded"][k].is_u64(),
                "not_recorded.{k}"
            );
        }
        for k in ["human", "unknown", "automated"] {
            assert!(h["by_caller_class"][k].is_u64(), "{k}");
        }
    }

    // ---- delivery: coord's answer, read rather than assumed ----------------

    /// coord's route fails OPEN: every database outcome is a 200, so the
    /// answer's `recorded` is the only thing that says a row exists. The
    /// bodies are the shapes `RecordOutcome` serializes (qontinui-coord
    /// `operator_inputs.rs`).
    #[test]
    fn a_2xx_is_recorded_only_when_coord_says_so() {
        let answer = |recorded: Option<bool>, outcome: Option<&str>| {
            let mut body = json!({ "ok": true, "session_resolved": true });
            if let Some(r) = recorded {
                body["recorded"] = json!(r);
            }
            if let Some(o) = outcome {
                body["outcome"] = json!(o);
            }
            delivery_of_answer(&body)
        };
        assert_eq!(answer(Some(true), Some("inserted")), Delivery::Recorded);
        assert_eq!(answer(Some(true), Some("deduplicated")), Delivery::Recorded);
        assert_eq!(
            answer(Some(false), Some("schema_migration_pending")),
            Delivery::NotRecorded(LostOutcome::SchemaMigrationPending)
        );
        assert_eq!(
            answer(Some(false), Some("db_unavailable")),
            Delivery::NotRecorded(LostOutcome::DbUnavailable)
        );
        assert_eq!(
            answer(Some(false), Some("token_carries_no_tenant")),
            Delivery::NotRecorded(LostOutcome::TokenCarriesNoTenant)
        );
        assert_eq!(
            answer(Some(false), Some("a_word_from_a_later_coord")),
            Delivery::NotRecorded(LostOutcome::Other)
        );
        assert_eq!(
            answer(Some(false), None),
            Delivery::NotRecorded(LostOutcome::Other)
        );
        // No `recorded`: neither stored nor lost — UNKNOWN.
        assert_eq!(answer(None, Some("inserted")), Delivery::Unconfirmed);
        assert_eq!(delivery_of_answer(&Value::Null), Delivery::Unconfirmed);
        assert_eq!(
            delivery_of_answer(&json!({ "recorded": "true" })),
            Delivery::Unconfirmed,
            "a string is not the boolean coord sends"
        );
    }

    #[test]
    fn each_delivery_moves_its_own_health_counter() {
        let read = |path: &[&str]| {
            let h = health_json();
            path.iter()
                .fold(&h, |v, k| &v[*k])
                .as_u64()
                .expect("a counter")
        };
        let cases: [(Delivery, &[&str]); 8] = [
            (Delivery::Recorded, &["delivery", "recorded"]),
            (
                Delivery::NotRecorded(LostOutcome::SchemaMigrationPending),
                &["delivery", "not_recorded", "schema_migration_pending"],
            ),
            (
                Delivery::NotRecorded(LostOutcome::DbUnavailable),
                &["delivery", "not_recorded", "db_unavailable"],
            ),
            (
                Delivery::NotRecorded(LostOutcome::TokenCarriesNoTenant),
                &["delivery", "not_recorded", "token_carries_no_tenant"],
            ),
            (
                Delivery::NotRecorded(LostOutcome::Other),
                &["delivery", "not_recorded", "other"],
            ),
            (Delivery::Unconfirmed, &["delivery", "unconfirmed"]),
            (Delivery::Refused, &["delivery", "refused"]),
            (
                Delivery::DroppedAfterRetries,
                &["delivery", "dropped_after_retries"],
            ),
        ];
        for (delivery, path) in cases {
            let before = read(path);
            note_delivery(delivery);
            // Counters are process-wide and only ever grow; another test may
            // move one concurrently, never backwards.
            assert!(read(path) > before, "{delivery:?} moved {path:?}");
        }
    }

    // ---- the consumer: one bad append costs one event ----------------------

    /// `OutboxWriter::record` `.expect()`s its locks. A panic there used to
    /// end the only consumer thread, silently, for the rest of the process;
    /// now it costs that one event and is counted.
    #[test]
    fn a_panicking_append_costs_one_event_and_is_counted() {
        let read = |k: &str| health_json()["dropped_by_reason"][k].as_u64().unwrap();
        let before = read("append_panicked");
        let pending = || Pending {
            coord_session_id: Uuid::new_v4(),
            payload: json!({}),
        };
        append_guarded(pending(), |_| panic!("a poisoned outbox lock"));
        assert!(read("append_panicked") > before);
        // The guard returns normally, so the consumer's loop runs on and the
        // next event still reaches its append.
        static REACHED: AtomicU64 = AtomicU64::new(0);
        append_guarded(pending(), |_| {
            REACHED.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(REACHED.load(Ordering::Relaxed), 1);
    }

    /// The consumer counts itself running through its whole life, unwinds
    /// included, so `/health` never shows a dead consumer as alive.
    #[test]
    fn a_consumer_counts_as_running_exactly_while_its_thread_runs() {
        let running = || COUNTERS.consumers_running.load(Ordering::Relaxed);
        let (tx, rx) = sync_channel::<Pending>(1);
        let (entered_tx, entered_rx) = sync_channel::<()>(1);
        let (release_tx, release_rx) = sync_channel::<()>(1);
        let worker = std::thread::spawn(move || {
            let _running = RunningConsumer::enter();
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(rx);
            panic!("the consumer unwinds");
        });
        entered_rx.recv().unwrap();
        assert!(running() >= 1, "counted while it runs");
        release_tx.send(()).unwrap();
        assert!(worker.join().is_err(), "it did unwind");
        // Its guard was dropped during the unwind, and the channel it held is
        // gone — the `Disconnected` a later `enqueue` replaces it on
        // (`a_lost_consumer_is_replaced_and_the_event_reaches_the_new_one`).
        assert!(matches!(
            tx.try_send(Pending {
                coord_session_id: Uuid::new_v4(),
                payload: json!({}),
            }),
            Err(TrySendError::Disconnected(_))
        ));
    }

    /// A consumer spawn the test controls: each call hands out a fresh
    /// channel and keeps its receiver, or fails while `fail` is set.
    struct FakeSpawn {
        receivers: Vec<Receiver<Pending>>,
        fail: bool,
        calls: usize,
        capacity: usize,
    }

    impl FakeSpawn {
        fn new(capacity: usize) -> Self {
            Self {
                receivers: Vec::new(),
                fail: false,
                calls: 0,
                capacity,
            }
        }

        fn spawn(&mut self) -> std::io::Result<SyncSender<Pending>> {
            self.calls += 1;
            if self.fail {
                return Err(std::io::Error::other("no thread for you"));
            }
            let (tx, rx) = sync_channel(self.capacity);
            self.receivers.push(rx);
            Ok(tx)
        }
    }

    fn an_event() -> Pending {
        Pending {
            coord_session_id: Uuid::new_v4(),
            payload: json!({}),
        }
    }

    /// The fix for a consumer that died mid-process: the next event finds it
    /// gone, spawns a replacement, and is delivered to it rather than dropped.
    #[test]
    fn a_lost_consumer_is_replaced_and_the_event_reaches_the_new_one() {
        let mut queue = ConsumerQueue::new();
        let mut fake = FakeSpawn::new(4);
        let now = Instant::now();
        assert!(queue.enqueue(an_event(), now, || fake.spawn()));
        assert_eq!(fake.calls, 1);
        assert!(fake.receivers[0].try_recv().is_ok());

        drop(fake.receivers.remove(0)); // the consumer thread ends
        let event = an_event();
        let id = event.coord_session_id;
        assert!(queue.enqueue(event, now, || fake.spawn()), "re-offered");
        assert_eq!(fake.calls, 2, "one replacement");
        assert_eq!(fake.receivers[0].try_recv().unwrap().coord_session_id, id);
    }

    /// A failed spawn drops the event as `no_consumer`, and no episode tries
    /// again until the backoff has run out on the monotonic clock.
    #[test]
    fn a_failed_spawn_drops_the_event_and_backs_off_until_the_backoff_ends() {
        let no_consumer = || COUNTERS.dropped_no_consumer.load(Ordering::Relaxed);
        let mut queue = ConsumerQueue::new();
        let mut fake = FakeSpawn::new(4);
        fake.fail = true;
        let failed_at = Instant::now();
        let before = no_consumer();
        assert!(!queue.enqueue(an_event(), failed_at, || fake.spawn()));
        assert_eq!(fake.calls, 1);
        assert!(no_consumer() > before, "counted as no_consumer");

        fake.fail = false;
        let almost = failed_at + RESPAWN_BACKOFF - Duration::from_secs(1);
        assert!(!queue.enqueue(an_event(), almost, || fake.spawn()));
        assert_eq!(fake.calls, 1, "no spawn inside the backoff");

        let after = failed_at + RESPAWN_BACKOFF;
        assert!(queue.enqueue(an_event(), after, || fake.spawn()));
        assert_eq!(fake.calls, 2, "the backoff ended");
        assert!(fake.receivers[0].try_recv().is_ok());
    }

    /// A full queue drops the event without waiting, and is not mistaken for
    /// a lost consumer.
    #[test]
    fn a_full_queue_drops_without_waiting_or_respawning() {
        let mut queue = ConsumerQueue::new();
        let mut fake = FakeSpawn::new(1);
        let now = Instant::now();
        assert!(queue.enqueue(an_event(), now, || fake.spawn()));
        assert!(!queue.enqueue(an_event(), now, || fake.spawn()), "full");
        assert_eq!(fake.calls, 1);
    }

    #[test]
    fn only_a_database_outage_is_retried_and_only_a_stored_or_unsaid_row_is_taken() {
        let cases = [
            (Delivery::Recorded, true, false),
            (Delivery::Unconfirmed, true, false),
            (
                Delivery::NotRecorded(LostOutcome::DbUnavailable),
                false,
                true,
            ),
            (
                Delivery::NotRecorded(LostOutcome::SchemaMigrationPending),
                false,
                false,
            ),
            (
                Delivery::NotRecorded(LostOutcome::TokenCarriesNoTenant),
                false,
                false,
            ),
            (Delivery::NotRecorded(LostOutcome::Other), false, false),
            (Delivery::Refused, false, false),
            (Delivery::DroppedAfterRetries, false, false),
        ];
        for (delivery, took, retried) in cases {
            assert_eq!(delivery.coord_took_it(), took, "{delivery:?}");
            assert_eq!(delivery.retry_may_store(), retried, "{delivery:?}");
        }
    }

    /// Privacy pin (plan Phase 2 acceptance): no function in this module's
    /// production code takes the written bytes. Scans every `fn` signature
    /// above the test module for a byte-slice or a `data` parameter.
    #[test]
    fn no_function_here_takes_the_written_bytes() {
        let src = include_str!("operator_input.rs");
        let production = src
            .split_once("#[cfg(test)]\nmod tests")
            .expect("test module marker")
            .0;
        let mut signatures = 0;
        let mut lines = production.lines();
        while let Some(line) = lines.next() {
            let t = line.trim_start();
            let is_fn = ["fn ", "pub fn ", "pub(crate) fn ", "pub(super) fn "]
                .iter()
                .any(|p| t.starts_with(p));
            if !is_fn {
                continue;
            }
            let mut sig = t.to_string();
            while !sig.contains('{') && !sig.contains(';') {
                match lines.next() {
                    Some(next) => sig.push_str(next.trim()),
                    None => break,
                }
            }
            let params = sig
                .split_once('(')
                .and_then(|(_, rest)| rest.split_once(')'))
                .map(|(p, _)| p.to_string())
                .unwrap_or_default();
            signatures += 1;
            assert!(!params.contains("u8"), "a fn takes bytes: {sig}");
            assert!(
                !params.contains("data"),
                "a fn takes a data parameter: {sig}"
            );
            assert!(!params.contains("str"), "a fn takes text: {sig}");
        }
        assert!(
            signatures >= 8,
            "the scan found the module's functions ({signatures})"
        );
    }
}
