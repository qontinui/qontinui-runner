//! Interactive-pane transcript tailer. Plan
//! `2026-08-26-claude-code-session-repository-in-qontinui-web` Phase 2.
//!
//! ## What it does
//!
//! [`crate::terminal::transcript_watcher`] already keeps a live `notify` watch
//! over every Claude Code JSONL under every discovered config dir, and already
//! reads each append line-by-line off a byte cursor. This module is the second
//! consumer of that same read: it takes the bytes the watcher just consumed and
//! hands them to [`TranscriptEmitter::emit_to`] under the pane's
//! `claude_code_session_id`, so an operator's interactive tab reaches coord's
//! `stream='transcript'` lane the same way a workflow run already does.
//!
//! Everything downstream of that call is shipped and unchanged: the emitter
//! redacts, allocates the durable offset lane, and appends to the session
//! outbox; [`crate::session::coord_sync`] drains it to
//! `POST /sessions/:id/output`.
//!
//! ## No linkage code, by design
//!
//! Interactive panes are ALREADY registered with coord.
//! `AiCoordRegistrar::register_sniffed_session` — called from
//! `terminal::typed_resume_sniff` when the operator's `claude --resume <id>`
//! line is sniffed off the PTY — writes a `session_kind="terminal_claude"` row
//! with no `task_run_id`, anchored on `claude_code_session_id`. And
//! `AiCoordRegistrar::session_id_for` is keyed on `claude_session_id` for BOTH
//! planes. So `emit(<claude_code_session_id>, …)` resolves through the
//! existing R4 index and this module adds no registrar LINKAGE work. Its one
//! registrar call is the liveness heartbeat below.
//!
//! ## Transcript activity is liveness
//!
//! A registrar-bound row (sniffed, `transcript-bind`, or auto-bind) gets a
//! coord heartbeat only from [`AiCoordRegistrar::heartbeat_on_interaction`],
//! whose two callers until then (`send_user_message`, `drain.rs`) a
//! terminal-hosted session never reaches — so its row went `stale` at 10 min and `closed` at
//! 30 min while its transcript kept growing (plan
//! `2026-10-11-a-live-runner-sessions-coord-row-once-reaped-stays-closed-under-its-own-heartbeats`
//! Phase 3). [`SessionTranscriptTailer::admit`] therefore heartbeats every
//! BOUND key on a non-empty append, at most once per
//! [`TRANSCRIPT_HEARTBEAT_INTERVAL`] per key, **whatever Gate 1 says**: a
//! liveness heartbeat carries no transcript content, so transcript consent does
//! not govern it. An idle transcript does not grow, so an idle session still
//! ages to `stale` as before.
//!
//! A subagent SIDECHAIN append is liveness for its PARENT. Claude Code writes a
//! subagent's transcript to `<projects>/<cwd>/<sid>/subagents/<name>.jsonl`,
//! which the watcher keys by its stem `<name>` — a key nothing binds — so while
//! a session waits on background subagents its own `.jsonl` is quiet and, until
//! this, its row was autoclosed at 30 min while the subagents kept writing
//! (plan
//! `2026-11-23-coord-closes-a-session-parked-on-background-subagents-and-the-heartbeat-d2-veto-fires-its-net`
//! Phase 2). The watcher therefore also calls
//! [`SessionTranscriptTailer::note_sidechain_activity`] with the parent's key
//! ([`crate::session::transcript_autobind::sidechain_owner`]): the same
//! binding lookup and the same throttle slot as the parent's own appends, so
//! a parent plus N sidechains still heartbeats at most once per interval, and
//! no sidechain byte is emitted under the parent's key. Three further rules:
//!
//! - **An unbound parent's bind is retried from its sidechain.** A parent
//!   whose `.jsonl` is quiet gets no bind attempt of its own after tail start,
//!   so a sidechain append retries it — for the PARENT's transcript path, under
//!   the same per-session attempt throttle
//!   ([`crate::session::transcript_autobind::spawn_ensure_bound`]).
//! - **A workflow parent's sidechains are not its liveness.** The watcher
//!   never hands a workflow (`queue-operation`) transcript to this tailer, yet
//!   such a parent CAN be bound: the pinned plane's registrar key is its
//!   `task_run_id`, which the runner pins as the CLI session id
//!   (`AiCoordRegistrar::session_id_for`), so `<task_run_id>/subagents/*.jsonl`
//!   resolves to a bound key. Its sidechains carry no marker of their own, so
//!   the watcher reads the PARENT's first lines once per sidechain tail and,
//!   for a workflow parent, neither heartbeats nor binds it — the sidechain
//!   lane serves the same plane as the parent lane.
//! - **A sidechain stem is not a coverage hole.** Its own batches go through
//!   [`SessionTranscriptTailer::admit_sidechain`], which drops an unbound
//!   `agent-*` key without counting it.
//!
//! ## Coverage is the thing to watch, not liveness
//!
//! That linkage is also the failure mode. The sniffer binds only the panes it
//! actually sniffed; a pane it missed has no R4 entry, and the emitter skips it
//! **silently** — one `debug!` line per session, which is indistinguishable
//! from "no panes are active" in a log. "The tailer is running" and "the tailer
//! is reaching every pane" are different claims, and the plan makes the second
//! one a Phase 2 exit criterion.
//!
//! So this module counts, per session key, whether an append was emitted or
//! dropped for want of a binding, and logs a periodic summary naming the
//! unbound session ids (see [`SessionTranscriptTailer::start_coverage_reporter`]).
//! A session that starts unbound and is bound later — the normal ordering, since
//! the file exists before the sniffer sees the resume line — moves out of the
//! unbound set on its next append, so a *persistently* unbound id is a real
//! coverage hole rather than a startup race.
//!
//! ## Liveness, not the archive body
//!
//! Per plan §5 ("Two ingest paths, one digest") this path stays REDACTED. It
//! serves live tailing and handoff scrollback. The archive body is written
//! verbatim from disk by the Phase 1 scanner, which is the corpus's sole body
//! writer — so nothing here may bypass `redact_secrets`, and nothing here
//! computes a `content_sha256`.
//!
//! ## Binding on request, and the pre-bind prefix
//!
//! Plan `2026-09-28-an-author-session-holds-its-worktree-slot-until-its-pr-lands-so-idle-sessions-starve-coord-fixers`
//! Phase 4.4. The sniffer binds only panes it sniffed, and appends made before
//! a bind were dropped for good — Phase 0 of that plan measured transcript
//! coverage at 0 of 134 author sessions. `POST /sessions/transcript-bind`
//! (`mcp::sessions`) closes that from the session's side:
//! [`SessionTranscriptTailer::bind_and_replay`] writes the binding through the
//! registrar's ONE binder ([`AiCoordRegistrar::bind_transcript_session`]) and
//! then replays the file's un-emitted prefix through THIS module's emit path —
//! the same redaction, the same offset lane, the same outbox. There is no
//! second producer: once bound, later appends arrive from the watcher as
//! before.
//!
//! ### File marks
//!
//! Replay and live tailing must never emit the same file bytes twice or out of
//! order, so every emit goes through one path (`emit_range`) under a
//! PER-SESSION lock and advances a durable FILE MARK: the byte offset in the
//! JSONL through which the file has been handed to the emitter. Marks are keyed
//! on `(session, path)` and persisted beside the outbox (the emitter's own
//! [`TranscriptOffsetLog`] type, reused as a durable key → i64 map), so a
//! re-bind after a runner restart replays only what no process emitted.
//!
//! - **Overlap.** A watcher batch that overlaps the mark (a replay read the
//!   same lines first) is trimmed to its unseen suffix; one wholly below it is
//!   dropped.
//! - **First seen mid-file.** A session the live path meets with NO mark and
//!   a batch starting above 0 (a sniffer-bound resumed pane whose tail started
//!   at EOF) is tracked from that batch, exactly as the pre-mark tailer did,
//!   and `[0, batch start)` is recorded as its UNSENT PREFIX (below).
//! - **Gap.** A batch that starts ABOVE an EXISTING mark (a deferred or failed
//!   batch of a session already tracked) first has `[mark, batch start)` read
//!   from the file and emitted, under the same lock, so file order holds. If
//!   that fill cannot complete, the batch is not emitted either and the mark
//!   stays: the next batch or bind retries.
//! - **Rewrite.** Beside each mark sits a fingerprint of the file's first line.
//!   A mark is trusted only while the file is at least that long, the byte
//!   before the mark is a newline, and the first line still hashes the same;
//!   otherwise the file was rewritten and the mark resets to 0. The watcher's
//!   `truncated` flag alone does not reset a mark whose fingerprint still
//!   matches — a replay may already have reset and re-emitted that content.
//!
//! ### Unsent prefix — sent only on an explicit hand-off
//!
//! The live path never backfills a first-seen session's history: measured on
//! one box on 2026-09-28, the JSONLs the watcher tails at startup (24 h) were
//! 272 files / ~1.19 GiB (median ~2.9 MiB, p90 ~6.3 MiB, max ~229 MiB), and a
//! pane the pre-mark tailer had already synced would be re-sent from byte 0
//! under fresh `chunk_offset`s coord cannot dedupe. So the floor
//! (`unsent_prefix_end`) is recorded durably beside the mark, and ONLY
//! [`SessionTranscriptTailer::bind_and_replay`] sends the prefix — first,
//! under the session lock, with its own write-ahead progress record — then
//! continues from the mark, then clears the floor so a re-bind sends nothing.
//!
//! - **Arrival order, not file order.** For such a session the prefix reaches
//!   the lane AFTER the bytes the live path already sent, so `chunk_offset`
//!   order is arrival order. The bind answers `prefix_after_chunk_offset` (the
//!   lane value just before the prefix) so a reader knows where the break is.
//! - **Capped.** Only the most recent [`PREFIX_REPLAY_CAP_BYTES`] (8 MiB) of
//!   the prefix are sent, from a line boundary; older bytes are reported as
//!   `prefix_truncated_bytes`. coord's warm tier is a 10 MiB FIFO evicting in
//!   arrival order, so an uncapped prefix — arriving last — would evict the
//!   author's most recent turns; the cap also bounds one bind's volume.
//! - **Aligned.** A tail that starts inside a line (a file that ended in an
//!   unterminated fragment when the tail began) is first tracked from the next
//!   line boundary; the floor covers the straddling line, sent whole by a bind.
//! - **Consent.** A batch the watcher DELIVERS while `Settings.coord_sync_enabled`
//!   is off moves a tracked session's mark past it (`withhold_batch`), so no
//!   later gap fill or bind sends it; a gap already open below it is skipped
//!   too and counted as a `transcript_hole`. The mark is validated first: if
//!   the JSONL was rewritten while sync was off, the mark is re-anchored past
//!   the withheld batch on the NEW content (fingerprinted), never reset to 0,
//!   so the rewritten content delivered while sync was off is not sent either.
//!   A withheld batch that has to wait for a writer is recorded for the next
//!   start ([`super::withheld_ranges`]), and a bind that runs meanwhile stops
//!   at it. Text that waits keeps the coord session it was written in, so a
//!   close or a resume meanwhile neither loses nor moves it. Bytes written while
//!   sync was off but never delivered as a batch — the runner was down or ended
//!   within the moment before the record was written, or the tail was re-started
//!   past them — carry no such record and CAN be sent later by a gap fill or a bind once sync is on; so can those of
//!   a session that is not tracked yet (it has no mark), by its first bind.
//!
//! A session never tailed BY THIS BUILD has no floor and no mark, and a bind
//! replays it from 0 in file order — which, for a session a pre-mark build
//! already tailed, re-sends the bytes that build synced.
//!
//! **Crash posture — at most once across a crash, never duplicated.** The mark
//! is reserved (fsynced) BEFORE the emitter queues the bytes, mirroring the
//! emitter's own write-ahead offset lane, and rolled back on a clean outbox
//! failure. A crash between the two therefore leaves a hole of at most one
//! batch rather than re-sending bytes under fresh `chunk_offset`s, which coord
//! could not dedupe.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::claude_session::coord_register::{
    AiCoordRegistrar, CoordTarget, ResumeParams, TranscriptBindRefusal,
};

use super::transcript_emitter::{TranscriptEmitter, TranscriptOffsetLog};
use super::usage_totals::{
    usage_totals_payload, UsageLedger, USAGE_FLUSH_INTERVAL, USAGE_IDLE_EVICT,
};
use super::withheld_ranges::{Found, WithheldFile, WithheldRange};

/// How many blocking-pool threads the whole runner gives to transcript writes
/// (watcher batches, gap fills, binds with their replay). Every write goes
/// through two logs whose locks are held across an fsync, so more threads only
/// wait: after a restart 508 of the pool's 512 did, and everything else that
/// needs the pool waited behind them. Not 1: a long replay reads and redacts
/// outside those locks.
const TRANSCRIPT_WRITERS: usize = 4;

/// Upper bound on one replay emit. Each emit is one outbox append + fsync and
/// one offset reservation, so a multi-megabyte prefix is replayed as a handful
/// of batches rather than one allocation of the whole file. Batches end on a
/// line boundary; a single line longer than this is emitted alone.
const REPLAY_BATCH_BYTES: usize = 1024 * 1024;

/// Waiting transcript text past this is logged (once, until nothing waits any
/// more). There is no limit: this only makes the growth visible.
const WAITING_TEXT_NOTICE_BYTES: usize = 64 * 1024 * 1024;

/// How long a session's writer task rests after a write that panicked, so that a
/// batch which always panics does not keep a writer busy.
const RETRY_AFTER_PANIC: Duration = Duration::from_secs(1);

/// The key in the mark log that says: a runner that keeps a [`WithheldFile`] has
/// run. A start that finds the key but no file knows that it could not be written.
const WITHHELD_FILE_KEY: &str = "withheld-file";

/// Most recent bytes of an unsent prefix a bind replays (module header,
/// "Unsent prefix"). Below coord's 10 MiB warm FIFO so the prefix cannot by
/// itself evict the author's most recent turns, which arrived before it.
const PREFIX_REPLAY_CAP_BYTES: u64 = 8 * 1024 * 1024;

/// Longest first line the rewrite fingerprint reads. A longer one yields no
/// fingerprint, and the mark is then guarded by the length and newline checks.
const FINGERPRINT_LINE_CAP: u64 = 256 * 1024;

/// How far into a JSONL the ownership check looks for a `cwd` record.
const OWNERSHIP_SCAN_LINES: usize = 200;

/// How often the coverage summary is logged. Long enough that an idle fleet
/// costs one line a minute, short enough that a rebuild's recovery window is
/// covered by several samples.
const COVERAGE_REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// At most one transcript-activity heartbeat per bound session key per this
/// interval (module header, "Transcript activity is liveness"). Coord's stale
/// threshold is 10 min, so a minute is ample — and it bounds a chatty
/// transcript to one outbox row a minute rather than one per append.
pub(crate) const TRANSCRIPT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

/// Past this many keys the heartbeat throttle map drops every entry whose
/// window has already elapsed (an expired entry carries no information), so
/// it stays bounded by the sessions active within one interval.
const HEARTBEAT_THROTTLE_PRUNE_AT: usize = 256;

/// Cap on unbound session ids named in one summary line. A coverage hole is
/// actionable from a handful of ids; the count carries the magnitude.
const MAX_REPORTED_UNBOUND: usize = 16;

/// Tails watched Claude Code transcripts into the coord transcript stream.
/// Managed as Tauri state (`Arc<SessionTranscriptTailer>`) and handed to the
/// transcript watcher, which feeds it from its per-session tail loop
/// ([`Self::admit`] then [`Self::hand_batch`]; for
/// a subagent sidechain, [`Self::note_sidechain_activity`] for the parent's
/// liveness and [`Self::admit_sidechain`] under the sidechain's own key).
pub struct SessionTranscriptTailer {
    emitter: Arc<TranscriptEmitter>,
    registrar: Arc<AiCoordRegistrar>,
    coverage: Mutex<Coverage>,
    /// Per-session emit locks. Every emit — a watcher batch, a gap fill or a
    /// replay batch — holds its session's lock across the mark read, the emit
    /// and the mark write, which is what keeps the offset lane in FILE order
    /// when a replay and a live append race. One entry per session key.
    session_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Durable file marks and their fingerprints — module header, "File marks".
    marks: TranscriptOffsetLog,
    /// path as the caller spelled it → [`file_identity`], so the canonicalize
    /// syscall runs once per spelling rather than once per batch.
    identities: Mutex<HashMap<PathBuf, String>>,
    /// [`PREFIX_REPLAY_CAP_BYTES`]; a field so tests can shrink it.
    prefix_cap: u64,
    /// Session key → when it was last heartbeated for transcript activity.
    /// Two writers share each slot: [`Self::admit`] / [`Self::admit_sidechain`]
    /// for the key's own appends, and [`Self::note_sidechain_activity`] for a
    /// PARENT key whose subagent sidechain grew — one slot per parent, however
    /// many sidechains it has. Bounded: see [`HEARTBEAT_THROTTLE_PRUNE_AT`].
    heartbeat_at: Mutex<HashMap<String, Instant>>,
    /// Per-session, per-model token usage read off the same batches — plan
    /// `2026-10-09-kpi-telemetry-and-dashboards` Phase 1. Independent of the
    /// transcript emit (its own cursors, its own backfill read): usage is
    /// counted for every tailed session, bound or not, and only SHIPPED for a
    /// bound one. See [`Self::flush_usage_once`].
    usage: UsageLedger,
    /// Serialises every `usage_totals` write (periodic flush and close), so
    /// the outbox order of a session's rows is the order their snapshots were
    /// taken. Totals only grow, so the newest row (the one the drain keeps
    /// when it supersedes by seq) always carries the largest totals — a
    /// periodic row snapshotted before a close can never land after it.
    usage_emit: Mutex<()>,
    /// Who may write transcripts now: [`TRANSCRIPT_WRITERS`] permits.
    writers: Arc<tokio::sync::Semaphore>,
    /// The watcher batches that wait for a writer. Taken out only under the
    /// session lock, so a bind finds every one that was not written yet.
    waiting: Mutex<Waiting>,
    /// The withheld ranges whose mark is not durable, for the next start.
    withheld_file: WithheldFile,
    /// Those of them that wait for nothing but for a mark log that can be written
    /// again (`TranscriptOffsetLog::is_durable`).
    unmarked: Mutex<Vec<WithheldRange>>,
    probes: Probes,
}

/// Test only: what to run once at a named point.
#[cfg(test)]
type Probes = Mutex<BTreeMap<&'static str, Box<dyn FnOnce() + Send>>>;
/// Nothing. A type and not a field that only a test has, because the source
/// scanners of `scripts/` cannot tell where such a field ends.
#[cfg(not(test))]
type Probes = ();

/// See `SessionTranscriptTailer::waiting`.
#[derive(Default)]
struct Waiting {
    /// Per session key, its batches in the order they came. An entry means that
    /// one [`SessionTranscriptTailer::write_when_possible`] task runs for it, or
    /// that [`SessionTranscriptTailer::hand_batch`] is about to start it; either
    /// removes the entry. A withheld batch is in here until its mark has moved.
    sessions: BTreeMap<String, VecDeque<WatcherBatch>>,
    /// Bytes of text in `sessions`.
    text: usize,
    /// [`WAITING_TEXT_NOTICE_BYTES`] was passed and logged.
    noticed: bool,
}

impl Waiting {
    fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Let `batch` wait; `true` when `session_key` had no entry. An emit that
    /// continues the one before it joins it, up to the size of one replay batch:
    /// one write, so one round of fsyncs. A withheld range that continues the one
    /// before it joins it too, but never the first in the queue: that one may be
    /// applied just now, and what joined it would be removed with it.
    fn push(&mut self, session_key: &str, batch: WatcherBatch) -> bool {
        let vacant = !self.sessions.contains_key(session_key);
        if let WatcherBatch::Emit { text, .. } = &batch {
            self.text += text.len();
        }
        if self.text > WAITING_TEXT_NOTICE_BYTES && !self.noticed {
            self.noticed = true;
            tracing::warn!(
                bytes = self.text,
                sessions = self.sessions.len(),
                "session_transcript_tailer: much transcript text waits in memory to be written — \
                 the writes do not keep up"
            );
        }
        let batches = self.sessions.entry(session_key.to_string()).or_default();
        let first = batches.len() <= 1;
        if let (Some(WatcherBatch::Withhold(last)), WatcherBatch::Withhold(range)) =
            (batches.back_mut(), &batch)
        {
            if (!first || crate::window_thread::fault("p5-38")) && last.extend(range) {
                return vacant;
            }
        }
        if let (
            Some(WatcherBatch::Emit {
                path: last_path,
                file_start: last_start,
                text: last,
                to: last_to,
                appends: last_appends,
                ..
            }),
            WatcherBatch::Emit {
                path,
                file_start,
                text,
                truncated: false,
                to,
                appends,
            },
        ) = (batches.back_mut(), &batch)
        {
            if last_path == path
                && last_to == to
                && *last_start + last.len() as u64 == *file_start
                && (crate::window_thread::fault("p5-25")
                    || last.len() + text.len() <= REPLAY_BATCH_BYTES)
            {
                last.push_str(text);
                *last_appends += appends;
                return vacant;
            }
        }
        batches.push_back(batch);
        vacant
    }

    /// The session's next batch. An emit leaves the queue here: if its write
    /// fails, its bytes are still in the file, and the next batch's gap fill
    /// carries them. A withheld one stays, because the queue is all that keeps
    /// its bytes from that gap fill; [`Self::applied`] removes it.
    fn next(&mut self, session_key: &str) -> Option<WatcherBatch> {
        let batches = self.sessions.get_mut(session_key)?;
        if let Some(WatcherBatch::Withhold(range)) = batches.front() {
            return Some(WatcherBatch::Withhold(range.clone()));
        }
        let batch = batches.pop_front()?;
        if let WatcherBatch::Emit { text, .. } = &batch {
            self.text -= text.len();
            self.noticed &= self.text > 0;
        }
        Some(batch)
    }

    /// The withheld batch that [`Self::next`] gave has moved the mark.
    fn applied(&mut self, session_key: &str) {
        if let Some(batches) = self.sessions.get_mut(session_key) {
            if matches!(batches.front(), Some(WatcherBatch::Withhold(_))) {
                batches.pop_front();
            }
        }
    }

    fn withheld(&self) -> impl Iterator<Item = &WithheldRange> {
        self.sessions.values().flatten().filter_map(|b| match b {
            WatcherBatch::Withhold(range) => Some(range),
            WatcherBatch::Emit { .. } => None,
        })
    }
}

/// Ends the entry that [`SessionTranscriptTailer::hand_batch`] made for a
/// withheld batch: removed when nothing waits any more, else a task takes it
/// over. On drop, so that an entry without a task cannot remain after a panic.
struct HandOver<'a> {
    tailer: &'a Arc<SessionTranscriptTailer>,
    session_key: &'a str,
}

impl Drop for HandOver<'_> {
    fn drop(&mut self) {
        {
            let mut waiting = self.tailer.lock_waiting();
            if waiting
                .sessions
                .get(self.session_key)
                .is_none_or(VecDeque::is_empty)
            {
                waiting.sessions.remove(self.session_key);
                return;
            }
        }
        if !crate::window_thread::fault("p5-20") {
            self.tailer.record_withheld_soon();
        }
        self.tailer.start_writing(self.session_key);
    }
}

/// One batch the watcher read, and what to do with it.
#[derive(Debug)]
pub(crate) enum WatcherBatch {
    Emit {
        path: PathBuf,
        file_start: u64,
        text: String,
        truncated: bool,
        /// The coord session it was read for. [`SessionTranscriptTailer::hand_batch`]
        /// fills it in, because the binding may be gone when its turn comes: the
        /// session can close while it waits.
        to: Option<CoordTarget>,
        /// How many of the watcher's batches it holds.
        appends: u64,
    },
    /// Consent was withheld for these bytes.
    Withhold(WithheldRange),
}

impl WatcherBatch {
    pub(crate) fn emit(path: &Path, file_start: u64, text: &str, truncated: bool) -> Self {
        Self::Emit {
            path: path.to_path_buf(),
            file_start,
            text: text.to_string(),
            truncated,
            to: None,
            appends: 1,
        }
    }

    pub(crate) fn withhold(session_key: &str, path: &Path, file_start: u64, len: usize) -> Self {
        Self::Withhold(WithheldRange {
            session_key: session_key.to_string(),
            path: path.to_path_buf(),
            file_start,
            len: len as u64,
        })
    }
}

/// What one [`SessionTranscriptTailer::flush_usage_once`] pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct UsageFlush {
    /// `usage_totals` rows queued.
    pub queued: usize,
    /// Changed sessions with no coord binding — UNCOVERED, not zero-cost. They
    /// stay pending and ship once a binding appears.
    pub uncovered: usize,
    /// Outbox writes that failed; retried next pass.
    pub failed: usize,
    /// Idle sessions dropped from memory.
    pub evicted: usize,
}

/// What one liveness check did: whether the key is bound, and whether this
/// call RECORDED a heartbeat — bound, its throttle slot due, AND the
/// registrar wrote the `Heartbeat` outbox row
/// ([`AiCoordRegistrar::heartbeat_on_interaction`] returned `true`).
#[derive(Debug, Clone, Copy)]
struct HeartbeatOutcome {
    bound: bool,
    recorded: bool,
}

/// [`SessionTranscriptTailer::admit`]'s verdict on one batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    /// Bound and consented: emit it.
    Emit,
    /// Not bound (or empty): drop it.
    Drop,
    /// Gate 1 is off: consent withheld — mark it passed
    /// ([`SessionTranscriptTailer::withhold_batch`]) so no later fill sends it.
    Withheld,
}

/// What the caller of [`SessionTranscriptTailer::bind_and_replay`] asks for.
#[derive(Debug, Clone, Default)]
pub struct BindRequest {
    /// An existing coord session to adopt — ONLY one the caller has confirmed
    /// with coord belongs to this Claude session in this tenant.
    pub adopt: Option<Uuid>,
    /// The caller's resolved tenant, stamped on a fresh registration.
    pub tenant: Option<Uuid>,
    /// Account / config dir stamped on a FRESHLY minted coord row (an adopted
    /// row already exists, so nothing is written for it).
    pub resume: ResumeParams,
    /// `adopt` is a LIVE pane's own row that this session owns (transcript
    /// auto-bind's live-pane adoption): bind through
    /// [`AiCoordRegistrar::bind_transcript_session_on_live_pane`], stamping
    /// the row with this tenant decision (plan D3) and taking the row from the
    /// pane's pin. Ignored without `adopt`.
    pub live_pane_tenant: Option<crate::session::NewSessionTenant>,
}

/// What a successful [`SessionTranscriptTailer::bind_and_replay`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BindOutcome {
    /// The coord session the key is bound to (the existing one on a re-bind).
    pub coord_session_id: Uuid,
    /// The key was already bound before this call (by the sniffer, a workflow
    /// registration, or an earlier bind).
    pub already_bound: bool,
    /// This call bound the key to the requested existing coord session.
    pub adopted: bool,
    /// File bytes handed to the emitter by this call's replay.
    pub replayed_bytes: u64,
    /// Outbox chunks those bytes became.
    pub replayed_chunks: u64,
    /// The file offset the replay stopped at when it could not reach the last
    /// complete line (an outbox refusal, a non-UTF-8 line). `None` = complete.
    pub replay_stopped_at: Option<u64>,
    /// Older bytes of the unsent prefix NOT sent because the prefix replay is
    /// capped to its most recent `PREFIX_REPLAY_CAP_BYTES`. 0 when nothing
    /// was skipped.
    pub prefix_truncated_bytes: u64,
    /// The emitter lane value (next `chunk_offset`) just before the prefix
    /// was queued — where arrival order stops matching file order for this
    /// session. `None` when this call sent no prefix.
    pub prefix_after_chunk_offset: Option<i64>,
}

/// Why [`SessionTranscriptTailer::bind_and_replay`] refused. Typed so the
/// route can answer each with its own status and the caller never has to
/// parse prose to decide whether to retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindRefusal {
    /// Transcript sync's gate is closed (the user's toggle or the tenant's
    /// `egress_transcript_sync`). Nothing was written —
    /// not the binding, not a byte.
    SyncDisabled,
    /// The registrar declined to bind (`QONTINUI_SESSION_AUTOMATION_REGISTER`
    /// off, or its `Started` write failed).
    RegistrationDisabled,
    /// The coord session to adopt is already bound to a different key.
    CoordSessionInUse,
    /// This key is already bound to `bound`, not the `requested` row to adopt.
    /// Nothing was written.
    BoundToOtherRow { bound: Uuid, requested: Uuid },
    /// The JSONL could not be read for the replay. The binding HAS been
    /// written; later appends are tailed.
    Unreadable(String),
}

/// Why [`locate_session_jsonl`] found no file to bind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocateRefusal {
    /// The transcript watcher watches no config dir (not started, or no
    /// `projects/` root existed when it did).
    NoConfigDirs,
    /// No `<config_dir>/projects/*/<id>.jsonl` exists under any watched root.
    NotFound { searched: Vec<String> },
    /// The file carries the runner's workflow-session marker. The watcher
    /// never tails those — the executor is their transcript producer — so
    /// binding it here would be a second producer.
    WorkflowSession { path: String },
}

impl LocateRefusal {
    /// Operator-readable detail for the route's `422` body.
    pub fn detail(&self) -> String {
        match self {
            Self::NoConfigDirs => "the transcript watcher is watching no Claude config dir on \
                 this runner (it is not running, or no config dir had a projects/ root when it \
                 started), so no JSONL would be tailed after a bind"
                .to_string(),
            // Deliberately no absolute paths: this detail is answered before
            // the ownership check, so it must not map the machine's config
            // layout for a caller that may not own the session.
            Self::NotFound { searched } => format!(
                "no <config_dir>/projects/*/<claude_code_session_id>.jsonl exists under any of \
                 the {} config dir(s) the transcript watcher watches; a transcript outside them \
                 is not tailed",
                searched.len()
            ),
            Self::WorkflowSession { .. } => "this is a runner WORKFLOW session: the watcher \
                 does not tail it (the executor produces its transcript), so binding it here \
                 would be a second producer"
                .to_string(),
        }
    }
}

/// Find the Claude Code JSONL for `claude_code_session_id` under the config
/// dirs the transcript watcher ACTUALLY watches
/// (`transcript_watcher::watched_config_dirs`) — a fresh discovery could name
/// a dir added since the watcher started, whose file would then never be
/// tailed. Newest by mtime when several projects hold the id. The id must
/// already be validated as a UUID by the caller: it becomes a file name.
pub fn locate_session_jsonl(
    watched_config_dirs: &[PathBuf],
    claude_code_session_id: &str,
) -> Result<PathBuf, LocateRefusal> {
    if watched_config_dirs.is_empty() {
        return Err(LocateRefusal::NoConfigDirs);
    }
    let file_name = format!("{claude_code_session_id}.jsonl");
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for dir in watched_config_dirs {
        let Ok(projects) = std::fs::read_dir(dir.join("projects")) else {
            continue;
        };
        for project in projects.flatten() {
            let candidate = project.path().join(&file_name);
            let Ok(meta) = std::fs::metadata(&candidate) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
                best = Some((mtime, candidate));
            }
        }
    }
    let Some((_, path)) = best else {
        return Err(LocateRefusal::NotFound {
            searched: watched_config_dirs
                .iter()
                .map(|d| d.display().to_string())
                .collect(),
        });
    };
    if head_is_workflow_session(&path) {
        return Err(LocateRefusal::WorkflowSession {
            path: path.display().to_string(),
        });
    }
    Ok(path)
}

/// The watcher's own workflow test: the marker within the first five lines.
fn head_is_workflow_session(path: &Path) -> bool {
    let Ok(f) = std::fs::File::open(path) else {
        return false;
    };
    let head: String = BufReader::new(f)
        .lines()
        .take(5)
        .map_while(Result::ok)
        .map(|l| l + "\n")
        .collect();
    crate::terminal::transcript::is_workflow_session_marker(&head)
}

/// The verdict of [`jsonl_ownership`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ownership {
    /// The session's `cwd` is the workdir.
    Owned,
    /// The session's `cwd` is a different directory.
    CwdDiffers,
    /// No `cwd` record in the scanned prefix (yet) — refused, never guessed.
    NoCwdRecord,
}

/// Does the Claude Code session in `path` belong to `workdir` — the workdir a
/// proxy nonce was provisioned into? The cwd half of
/// `POST /sessions/transcript-bind`'s ownership check.
///
/// The session's own `cwd` record decides (Claude Code stamps it on every
/// user/assistant record): it must EQUAL the workdir, not merely sit under it,
/// so a nonce for a workspace root cannot claim every session in the worktrees
/// below it. A file with no `cwd` record in its first
/// [`OWNERSHIP_SCAN_LINES`] is [`Ownership::NoCwdRecord`] — FAIL CLOSED. The
/// project directory's name is deliberately NOT a fallback: Claude Code's
/// encoding maps `:` `/` `\` `_` all to `-`, so `/w/a-b` and `/w/a/b` share a
/// directory name and the fallback would over-match.
pub fn jsonl_ownership(path: &Path, workdir: &str) -> Ownership {
    let want = normalize_dir(workdir);
    if want.is_empty() {
        return Ownership::CwdDiffers;
    }
    let Ok(f) = std::fs::File::open(path) else {
        return Ownership::NoCwdRecord;
    };
    for line in BufReader::new(f.take(4 * 1024 * 1024))
        .lines()
        .take(OWNERSHIP_SCAN_LINES)
        .map_while(Result::ok)
    {
        if !line.contains("\"cwd\"") {
            continue;
        }
        if let Some(cwd) = serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .and_then(|v| v.get("cwd").and_then(|c| c.as_str()).map(str::to_string))
        {
            return if normalize_dir(&cwd) == want {
                Ownership::Owned
            } else {
                Ownership::CwdDiffers
            };
        }
    }
    Ownership::NoCwdRecord
}

/// Separator-, trailing-slash- and (on Windows) case-insensitive directory form.
fn normalize_dir(dir: &str) -> String {
    let t = dir.trim().replace('\\', "/");
    let t = t.trim_end_matches('/');
    if cfg!(windows) {
        t.to_ascii_lowercase()
    } else {
        t.to_string()
    }
}

/// SHA-256 of the file's first complete line, folded to an `i64` so it fits
/// the mark log. Stable across runner builds (unlike `DefaultHasher`), which
/// matters because it is persisted. `None` when the first line is incomplete,
/// longer than [`FINGERPRINT_LINE_CAP`], or unreadable.
fn first_line_fingerprint(path: &Path) -> Option<i64> {
    let f = std::fs::File::open(path).ok()?;
    let mut line = Vec::new();
    BufReader::new(f.take(FINGERPRINT_LINE_CAP))
        .read_until(b'\n', &mut line)
        .ok()?;
    if line.last() != Some(&b'\n') {
        return None;
    }
    let digest = Sha256::digest(&line);
    let mut eight = [0u8; 8];
    eight.copy_from_slice(&digest[..8]);
    Some(i64::from_le_bytes(eight))
}

/// Is the byte just before `offset` a newline? (`offset` > 0.)
fn newline_precedes(path: &Path, offset: u64) -> Option<bool> {
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start(offset - 1)).ok()?;
    let mut b = [0u8; 1];
    f.read_exact(&mut b).ok()?;
    Some(b[0] == b'\n')
}

/// The end of the last complete line of `path`, `0` when there is none.
fn last_line_end(path: &Path) -> std::io::Result<u64> {
    const BLOCK: u64 = 64 * 1024;
    let mut f = std::fs::File::open(path)?;
    let mut end = f.metadata()?.len();
    let mut block = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(BLOCK);
        f.seek(SeekFrom::Start(start))?;
        block.clear();
        f.by_ref().take(end - start).read_to_end(&mut block)?;
        if let Some(at) = block.iter().rposition(|b| *b == b'\n') {
            return Ok(start + at as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

/// The first line start at or after `offset` (`offset` itself when the byte
/// before it is a newline), not past `limit`.
fn next_line_start(path: &Path, offset: u64, limit: u64) -> std::io::Result<u64> {
    if offset == 0 {
        return Ok(0);
    }
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset - 1))?;
    let mut reader = BufReader::new(f.take(limit - (offset - 1)));
    let mut skipped = Vec::new();
    let n = reader.read_until(b'\n', &mut skipped)?;
    if skipped.last() == Some(&b'\n') {
        Ok((offset - 1 + n as u64).min(limit))
    } else {
        Ok(limit)
    }
}

/// One replay pass over `[from, until)`.
#[derive(Debug, Default)]
struct ReplayPass {
    bytes: u64,
    chunks: u64,
    stopped_at: Option<u64>,
}

/// The file identity marks are keyed on: the canonical path (symlinks,
/// `.`/`..` and — on macOS — `/private/var` aliases resolved), falling back to
/// the path as given when it cannot be canonicalized, and lowercased on
/// Windows like [`normalize_dir`]. The watcher reaches one file by two
/// spellings (startup discovery builds it from
/// `transcript::session_transcript_path`, a notify event carries the OS's own
/// path, the route takes the `read_dir` name), and a second spelling must not
/// read as a fresh file with mark 0.
fn file_identity(path: &Path) -> String {
    let p = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = p.display().to_string();
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

/// Unsent-prefix keys for mark `mk`: the floor (`unsent_prefix_end`, `-1` =
/// none) below which the live path never emitted, and how much of `[0, floor)`
/// a bind has sent so far (write-ahead, like the mark).
fn prefix_floor_key(mk: &str) -> String {
    format!("uf\u{1f}{mk}")
}
fn prefix_sent_key(mk: &str) -> String {
    format!("us\u{1f}{mk}")
}

/// Hole-record keys for mark `mk`: the emitter lane value before the last
/// reserved emit, and where that emit's range began.
fn hole_lane_key(mk: &str) -> String {
    format!("hl\u{1f}{mk}")
}
fn hole_from_key(mk: &str) -> String {
    format!("hf\u{1f}{mk}")
}
fn hole_end_key(mk: &str) -> String {
    format!("he\u{1f}{mk}")
}

/// The key the first-line fingerprint for mark `mk` is stored under.
fn fingerprint_key(mk: &str) -> String {
    format!("fp\u{1f}{mk}")
}

/// Mutable coverage state. Session-id sets rather than counters, because the
/// question the exit criterion asks is "which panes are we missing", not "how
/// many appends were dropped".
#[derive(Default)]
struct Coverage {
    /// Session keys at least one append was emitted for.
    tailed: HashSet<String>,
    /// Session keys seen with NO coord binding at their last append. Entries
    /// leave this set the moment a binding appears.
    unbound: BTreeSet<String>,
    appends_emitted: u64,
    bytes_emitted: u64,
    appends_skipped_unbound: u64,
    appends_skipped_gate_off: u64,
    /// Reserved ranges found never queued (see `report_hole_if_any`).
    transcript_holes: u64,
    /// First-seen batches held because their line boundary was unreadable.
    held_batches: u64,
    /// Auto-bind outcomes (unfinished-resume Phase 1): sessions bound by
    /// adopting the row coord already had, by minting a new row, and attempts
    /// that could not settle (coord unreadable, consent off, bind refused).
    autobind_adopted: u64,
    autobind_minted: u64,
    autobind_deferred: u64,
    /// Sessions bound by adopting the LIVE pane's own row, without asking
    /// coord (plan `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-a-live-pane-has-replaced` D1).
    autobind_adopted_live_pane: u64,
    /// Heartbeats [`SessionTranscriptTailer::note_sidechain_activity`]
    /// RECORDED for a parent session: bound, due (not throttled), and written
    /// to the outbox by the registrar.
    sidechain_heartbeats: u64,
    /// Transcript sync's gate (the user's toggle AND the tenant's
    /// `egress_transcript_sync`) as observed at the last append. `None` until
    /// an append is seen —
    /// which is why the report models it as an option: "no data yet" and
    /// "consent withheld" are different answers and a bare `false` conflates
    /// them.
    transcript_sync_permitted: Option<bool>,
    /// Counters at the last summary, so the reporter can stay quiet on an
    /// idle fleet without losing the ability to say "still nothing bound".
    last_reported: [u64; 10],
}

/// Point-in-time coverage snapshot. `Serialize` so a health/diagnostic surface
/// can serve it without reformatting.
#[derive(Debug, Clone, Serialize)]
pub struct CoverageReport {
    /// Transcript sync's gate (the user's toggle AND the tenant's
    /// `egress_transcript_sync`) as observed at the last append; `None` before
    /// the first one. A
    /// zero-everything report means something different in each of the three
    /// states.
    pub transcript_sync_permitted: Option<bool>,
    /// Distinct sessions with a binding and an append to send.
    pub sessions_tailed: usize,
    /// Distinct sessions currently missing a coord binding.
    pub sessions_unbound: usize,
    /// Up to [`MAX_REPORTED_UNBOUND`] of those ids, for the operator to chase.
    pub unbound_session_ids: Vec<String>,
    /// Appends whose text is in the outbox, and the bytes of it. Counted when the
    /// outbox has them, not when they are admitted: a write can wait, or fail.
    pub appends_emitted: u64,
    pub bytes_emitted: u64,
    pub appends_skipped_unbound: u64,
    pub appends_skipped_gate_off: u64,
    /// Reserved transcript ranges found never queued (`transcript_hole`).
    pub transcript_holes: u64,
    /// First-seen batches held (not emitted) because their line boundary
    /// could not be read; the next batch retries.
    pub held_batches: u64,
    /// Transcripts the watcher bound itself by adopting coord's existing row.
    pub autobind_adopted: u64,
    /// Transcripts the watcher bound by minting a new coord row (coord said
    /// `unknown`).
    pub autobind_minted: u64,
    /// Auto-bind attempts that did not bind (coord unreadable / unresolved,
    /// Gate 1 off, registrar refusal). Retried on the next throttle window.
    pub autobind_deferred: u64,
    /// Transcripts the watcher bound by adopting the row of the LIVE pane
    /// that hosts the session, without asking coord. Counted apart from
    /// `autobind_adopted` (coord's pick), so the two adoption sources stay
    /// measurable.
    pub autobind_adopted_live_pane: u64,
    /// Coord `Heartbeat` rows RECORDED in the outbox for a PARENT session
    /// because one of its subagent sidechains grew, since this runner process
    /// started. A throttled note, an unbound or workflow parent, and a
    /// heartbeat the registrar did not write (outbox write failed, binding
    /// gone) are not counted. Recorded means queued for coord: whether coord
    /// applied the row is not known here. Kept apart from every other
    /// heartbeat because the registrar logs the same debug-level
    /// `interaction heartbeat for` line whatever sent one; each counted
    /// heartbeat is also logged at INFO (see
    /// [`SessionTranscriptTailer::note_sidechain_activity`]), and every
    /// periodic coverage sample carries this count, whichever variant is
    /// written: the INFO `session_transcript_tailer: coverage` line, or the
    /// WARN `RUNNING BUT REACHING NO PANE` line of the blind state.
    pub sidechain_heartbeats: u64,
}

/// How an auto-bind attempt ended, for the coverage counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoBindKind {
    Adopted,
    /// Adopted the live pane's own row (no coord round trip).
    AdoptedLivePane,
    Minted,
    Deferred,
}

impl SessionTranscriptTailer {
    /// Is `session_key` already mapped to a coord session in this process?
    pub fn is_bound(&self, session_key: &str) -> bool {
        self.registrar.session_id_for(session_key).is_some()
    }

    /// An undelivered `Started` row for `session_key` already in the outbox
    /// (see [`AiCoordRegistrar::pending_started_session_for`]). Blocking.
    pub fn pending_started_row(&self, session_key: &str) -> Option<Uuid> {
        self.registrar.pending_started_session_for(session_key)
    }

    /// The live pane row that hosts `session_key`, by the registrar's
    /// pane-row owner rule ([`AiCoordRegistrar::live_terminal_row`]).
    pub(crate) fn live_pane_row(
        &self,
        session_key: &str,
    ) -> Option<crate::claude_session::pane_row_owner::LivePaneRow> {
        self.registrar.live_terminal_row(session_key)
    }

    /// Record that the watcher SAW `session_key` and it has no binding, so the
    /// coverage report counts it in `sessions_unbound` even before it appends
    /// a byte — an idle, closed transcript is exactly the session the
    /// unfinished-resume sweep must be able to find. A bound key is left alone.
    pub fn note_seen_unbound(&self, session_key: &str) {
        if self.is_bound(session_key) {
            return;
        }
        self.lock_coverage().unbound.insert(session_key.to_string());
    }

    /// Count one auto-bind outcome (see [`AutoBindKind`]).
    pub fn note_autobind(&self, kind: AutoBindKind) {
        let mut cov = self.lock_coverage();
        match kind {
            AutoBindKind::Adopted => cov.autobind_adopted += 1,
            AutoBindKind::AdoptedLivePane => cov.autobind_adopted_live_pane += 1,
            AutoBindKind::Minted => cov.autobind_minted += 1,
            AutoBindKind::Deferred => cov.autobind_deferred += 1,
        }
    }
}

impl SessionTranscriptTailer {
    pub fn new(emitter: Arc<TranscriptEmitter>, registrar: Arc<AiCoordRegistrar>) -> Self {
        let marks = TranscriptOffsetLog::open(emitter.file_mark_log_path());
        let (withheld_file, found) = WithheldFile::open(emitter.withheld_file_path());
        let tailer = Self {
            emitter,
            registrar,
            coverage: Mutex::new(Coverage::default()),
            session_locks: Mutex::new(HashMap::new()),
            marks,
            identities: Mutex::new(HashMap::new()),
            prefix_cap: PREFIX_REPLAY_CAP_BYTES,
            heartbeat_at: Mutex::new(HashMap::new()),
            usage: UsageLedger::new(),
            usage_emit: Mutex::new(()),
            writers: Arc::new(tokio::sync::Semaphore::new(TRANSCRIPT_WRITERS)),
            waiting: Mutex::default(),
            withheld_file,
            unmarked: Mutex::default(),
            probes: Probes::default(),
        };
        tailer.recover_withheld(found);
        tailer
    }

    /// Before anything is sent: move the marks past what the previous runner
    /// withheld but did not get to mark.
    fn recover_withheld(&self, found: Found) {
        match found {
            Found::Ranges(ranges) => {
                let known = if crate::window_thread::fault("p5-21") {
                    0
                } else {
                    ranges.len()
                };
                for r in ranges.iter().take(known) {
                    self.withhold_locked(&r.session_key, &r.path, r.file_start, r.len as usize);
                }
            }
            Found::Missing
                if !crate::window_thread::fault("p5-35")
                    && (crate::window_thread::fault("p5-22")
                        || self.marks.get(WITHHELD_FILE_KEY).is_none()) => {}
            Found::Missing | Found::Unknown => {
                self.hold_unsent();
                if !self.marks.is_durable() {
                    // The next start must find what this one found.
                    return;
                }
            }
        }
        let recorded = self.record_withheld();
        // Also when that failed: what is withheld from now on may not be recorded
        // either, and the next start must not read "nothing was withheld".
        if (recorded || !crate::window_thread::fault("p5-37"))
            && self.marks.get(WITHHELD_FILE_KEY).is_none()
        {
            self.marks.set(WITHHELD_FILE_KEY, 1);
        }
    }

    /// Which unsent bytes were withheld is not known, so none of them is sent:
    /// every mark goes to the end of its file.
    fn hold_unsent(&self) {
        let mut entries = Vec::new();
        let mut held = 0u64;
        for (mk, mark) in self.marks.entries() {
            // `<session key>\u{1f}<file>`; the other keys have more parts, or one.
            let mut parts = mk.split('\u{1f}');
            let (Some(_), Some(file), None) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let path = Path::new(file);
            let Ok(end) = last_line_end(path) else {
                continue; // no file, so nothing to send
            };
            let mark = u64::try_from(mark).unwrap_or(0);
            if end == mark {
                continue;
            }
            held += end.saturating_sub(mark);
            if let Some(fp) = first_line_fingerprint(path) {
                entries.push((fingerprint_key(&mk), fp));
            }
            entries.push((mk, end as i64));
            self.lock_coverage().transcript_holes += 1;
        }
        if entries.is_empty() {
            return;
        }
        let entries: Vec<_> = entries.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        self.marks.set_many(&entries);
        tracing::warn!(
            bytes = held,
            "transcript_hole: the record of transcript ranges written while sync was off is \
             missing or unreadable — what no earlier runner sent is held back"
        );
    }

    /// Write [`WithheldFile`] as it has to be now. Blocking.
    fn record_withheld(&self) -> bool {
        self.withheld_file.save(|| {
            // In this order a range that moves from one to the other meanwhile is
            // in both, never in neither.
            let mut ranges: Vec<_> = self.lock_waiting().withheld().cloned().collect();
            ranges.extend(self.lock_unmarked().iter().cloned());
            ranges
        })
    }

    /// [`Self::record_withheld`] on a pool thread of its own, not on one of the
    /// writers: those are what the range waits for. At most two such threads
    /// exist, one that writes and one that will write what came meanwhile.
    fn record_withheld_soon(self: &Arc<Self>) {
        if self.withheld_file.claim_save() {
            let t = self.clone();
            drop(
                qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
                    t.record_withheld()
                }),
            );
        }
    }

    fn lock_unmarked(&self) -> std::sync::MutexGuard<'_, Vec<WithheldRange>> {
        self.unmarked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Where the first withheld batch that still waits begins in
    /// `[from, until)` of `path`.
    fn waiting_withheld(
        &self,
        session_key: &str,
        path: &Path,
        from: u64,
        until: u64,
    ) -> Option<u64> {
        let ranges: Vec<_> = self
            .lock_waiting()
            .sessions
            .get(session_key)?
            .iter()
            .filter_map(|b| match b {
                WatcherBatch::Withhold(r) if r.file_start < until && r.end() > from => {
                    Some(r.clone())
                }
                _ => None,
            })
            .collect();
        ranges
            .iter()
            .filter(|r| self.mark_key(session_key, &r.path) == self.mark_key(session_key, path))
            .map(|r| r.file_start.max(from))
            .min()
    }

    #[cfg(test)]
    fn probe(&self, at: &'static str) {
        let run = self
            .probes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(at);
        if let Some(run) = run {
            run();
        }
    }

    /// Test only: run `what` once, when `at` is reached next.
    #[cfg(test)]
    fn on_probe(&self, at: &'static str, what: impl FnOnce() + Send + 'static) {
        self.probes.lock().unwrap().insert(at, Box::new(what));
    }

    /// Test only: every batch handed over so far is written.
    #[cfg(test)]
    pub(crate) fn nothing_waits(&self) -> bool {
        self.lock_waiting().is_empty()
    }

    /// Test only: no other write runs until the result drops.
    #[cfg(test)]
    pub(crate) fn hold_writers(&self) -> impl Sized {
        self.writers
            .clone()
            .try_acquire_many_owned(TRANSCRIPT_WRITERS as u32)
            .expect("no write runs")
    }

    /// Fold one watcher batch into the usage ledger, reading any history of
    /// the file this process has not counted yet. Synchronous file I/O —
    /// see [`UsageLedger::observe`]; the watcher tries
    /// [`Self::try_observe_usage`] first.
    pub fn observe_usage(&self, session_key: &str, path: &Path, file_start: u64, appended: &str) {
        self.usage.observe(session_key, path, file_start, appended);
    }

    /// Non-blocking [`Self::observe_usage`]: `false` = a file read is needed
    /// and nothing was done; run [`Self::observe_usage`] on a blocking thread.
    pub fn try_observe_usage(
        &self,
        session_key: &str,
        path: &Path,
        file_start: u64,
        appended: &str,
    ) -> bool {
        self.usage
            .try_observe(session_key, path, file_start, appended)
    }

    /// The totals counted for a session so far.
    #[cfg(test)]
    pub(crate) fn usage_models(
        &self,
        claude_session_id: &str,
    ) -> Vec<super::usage_totals::ModelUsageTotals> {
        self.usage
            .snapshot(claude_session_id)
            .map(|d| d.models)
            .unwrap_or_default()
    }

    /// The turns counted for a session so far, over all its models.
    #[cfg(test)]
    pub(crate) fn usage_turns(&self, claude_session_id: &str) -> i64 {
        self.usage_models(claude_session_id)
            .iter()
            .map(|m| m.turn_count)
            .sum()
    }

    /// Queue a `usage_totals` row for every BOUND session whose totals changed
    /// since its last row, then forget sessions idle past [`USAGE_IDLE_EVICT`].
    ///
    /// `sync_permitted` is the transcript-bytes gate
    /// ([`crate::egress::transcript_sync_permitted`]: `Settings.coord_sync_enabled`
    /// AND the tenant's `egress_transcript_sync`): when it is closed nothing is queued and the totals stay pending
    /// (they are cumulative, so the first row after consent returns carries
    /// everything). An unbound session produces no row — it is the KPI
    /// layer's "uncovered", never a $0 session — and no binding is invented.
    pub fn flush_usage_once(&self, sync_permitted: bool) -> UsageFlush {
        let mut out = UsageFlush::default();
        // Rows coord answered 404 for (it did not know the session yet) are
        // owed again, on the ledger's capped backoff.
        let now = std::time::Instant::now();
        for csid in super::coord_sync::take_usage_resend_requests() {
            self.usage.request_resend(&csid, now);
        }
        let _emit = self
            .usage_emit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sync_permitted {
            for d in self.usage.dirty() {
                if Uuid::parse_str(&d.claude_session_id).is_err() {
                    // coord keys usage on the Claude Code session UUID and
                    // answers 400 `invalid_session_id` to anything else; a
                    // non-UUID transcript stem can never be addressed.
                    self.usage.mark_emitted(&d.claude_session_id, d.version);
                    continue;
                }
                let payload = usage_totals_payload(&d.claude_session_id, &d.models);
                match self
                    .registrar
                    .record_usage_totals(&d.claude_session_id, payload)
                {
                    Ok(Some(_)) => {
                        self.usage.mark_emitted(&d.claude_session_id, d.version);
                        out.queued += 1;
                    }
                    Ok(None) => out.uncovered += 1,
                    Err(e) => {
                        out.failed += 1;
                        tracing::warn!(
                            session = %d.claude_session_id,
                            error = %e,
                            "session_transcript_tailer: usage_totals outbox write failed — retried next pass"
                        );
                    }
                }
            }
        }
        out.evicted = self
            .usage
            .evict_idle(std::time::Instant::now(), USAGE_IDLE_EVICT);
        out
    }

    /// The close hook: queue `session_key`'s final totals (whether or not they
    /// changed since the last row — a close is the last chance) and forget it.
    /// Runs from [`AiCoordRegistrar::close_session`] while the binding still
    /// resolves, so the row is QUEUED ahead of the session's `Closed` row (a
    /// lower outbox seq). Delivery order is the drain's: a `usage_totals` row
    /// on its transient-failure backoff can reach coord after the `Closed`
    /// row, which is harmless to an upsert of cumulative totals.
    pub fn flush_usage_on_close(&self, session_key: &str, sync_permitted: bool) {
        let _emit = self
            .usage_emit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sync_permitted {
            if let Some(d) = self.usage.snapshot(session_key) {
                let payload = usage_totals_payload(&d.claude_session_id, &d.models);
                if let Err(e) = self.registrar.record_usage_totals(session_key, payload) {
                    tracing::warn!(
                        session = %session_key,
                        error = %e,
                        "session_transcript_tailer: final usage_totals outbox write failed at \
                         close — this session's last totals are lost"
                    );
                }
            }
        }
        self.usage.remove(session_key);
    }

    /// Wire [`Self::flush_usage_on_close`] into the registrar's close path.
    /// Holds the tailer weakly: the registrar outlives nothing it should keep
    /// alive.
    pub fn attach_usage_close_hook(self: &Arc<Self>) {
        self.attach_usage_close_hook_gated(crate::egress::transcript_sync_permitted);
    }

    /// [`Self::attach_usage_close_hook`] with Gate 1 supplied, so tests never
    /// read the machine's real `settings.json`.
    pub(crate) fn attach_usage_close_hook_gated(self: &Arc<Self>, gate: fn() -> bool) {
        let weak = Arc::downgrade(self);
        self.registrar.attach_close_observer(move |session_key| {
            if let Some(t) = weak.upgrade() {
                t.flush_usage_on_close(session_key, gate());
            }
        });
    }

    /// Spawn the periodic usage flush. One task for the process lifetime.
    pub fn start_usage_flusher(self: &Arc<Self>) {
        let tailer = self.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(USAGE_FLUSH_INTERVAL).await;
                // Outbox fsyncs and the settings read are blocking I/O — off
                // the async runtime.
                let t = tailer.clone();
                let f = match qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(
                    move || t.flush_usage_once(crate::egress::transcript_sync_permitted()),
                )
                .await
                {
                    Ok(f) => f,
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "session_transcript_tailer: usage flush failed to run — retried next \
                             interval"
                        );
                        continue;
                    }
                };
                if f.queued + f.failed + f.evicted > 0 {
                    tracing::debug!(
                        queued = f.queued,
                        uncovered = f.uncovered,
                        failed = f.failed,
                        evicted = f.evicted,
                        "session_transcript_tailer: usage flush"
                    );
                }
            }
        });
    }

    /// Feed one batch of newly-appended transcript bytes for `session_key`
    /// (the JSONL stem — the pane's `claude_code_session_id`), BLOCKING on the
    /// session lock. The watcher does not call this from its async loop — it
    /// uses [`Self::admit`] + [`Self::hand_batch`]; this is the one-call form
    /// for synchronous callers and tests.
    ///
    /// `file_start` is the JSONL byte offset `appended` begins at, and
    /// `truncated` says the watcher saw the file shrink and restarted its
    /// cursor at 0 before this read — together they place the batch against
    /// the session's file mark (module header, "File marks").
    pub fn on_appended(
        &self,
        session_key: &str,
        path: &Path,
        file_start: u64,
        appended: &str,
        truncated: bool,
    ) {
        self.on_appended_gated(
            session_key,
            path,
            file_start,
            appended,
            truncated,
            self.transcript_sync_open(session_key),
        );
    }

    /// [`Self::on_appended`] with Gate 1 supplied, so tests can drive both
    /// arms without touching the machine's real `settings.json`.
    pub(crate) fn on_appended_gated(
        &self,
        session_key: &str,
        path: &Path,
        file_start: u64,
        appended: &str,
        truncated: bool,
        transcript_sync_permitted: bool,
    ) {
        self.observe_usage(session_key, path, file_start, appended);
        match self.admit(session_key, appended.len(), transcript_sync_permitted) {
            Admit::Emit => self.emit_batch(session_key, path, file_start, appended, truncated),
            Admit::Withheld => {
                self.withhold_batch(session_key, path, file_start, appended.len());
            }
            Admit::Drop => {}
        }
    }

    /// Transcript sync's gate for `session_key`, asked in the tenant the
    /// registrar recorded for that session — the strictest bound tenant when
    /// it recorded none (e.g. a session this process has not registered since
    /// a restart): the tenant's `egress_transcript_sync` AND the user's own
    /// toggle.
    pub(crate) fn transcript_sync_open(&self, session_key: &str) -> bool {
        crate::egress::transcript_sync_gate_session(crate::egress::SessionScope::from_lookup(
            self.registrar.recorded_tenant(session_key),
        ))
        .is_open()
    }

    /// Gate 1 and the binding, with the coverage bookkeeping. `true` = this
    /// batch should be emitted (then call [`Self::hand_batch`]);
    /// `false` = drop it. Never blocks on a session lock.
    ///
    /// The gate ([`crate::egress::transcript_sync_permitted`]: the user's
    /// `Settings.coord_sync_enabled` AND the tenant's `egress_transcript_sync`)
    /// is resolved by the caller rather
    /// than inside the emitter because the coverage summary needs its value —
    /// "off" and "on but reaching nobody" are different diagnoses. The emit
    /// path then calls `emit_to`, which by contract does NOT re-check it.
    ///
    /// A non-empty append on a BOUND key also heartbeats its coord row (at most
    /// once per [`TRANSCRIPT_HEARTBEAT_INTERVAL`]), before and regardless of
    /// Gate 1 — module header, "Transcript activity is liveness".
    pub fn admit(&self, session_key: &str, len: usize, transcript_sync_permitted: bool) -> Admit {
        self.admit_at(session_key, len, transcript_sync_permitted, Instant::now())
    }

    /// [`Self::admit`] with the clock supplied, so tests can step the
    /// heartbeat throttle window without sleeping.
    pub(crate) fn admit_at(
        &self,
        session_key: &str,
        len: usize,
        transcript_sync_permitted: bool,
        now: Instant,
    ) -> Admit {
        self.admit_inner(session_key, len, transcript_sync_permitted, now, false)
    }

    /// [`Self::admit`] for a batch of a subagent SIDECHAIN, keyed by the
    /// sidechain's own stem (`agent-<x>`) — the watcher calls it for a path
    /// [`crate::session::transcript_autobind::sidechain_owner`] recognises.
    ///
    /// Identical to `admit` for a BOUND key. An UNBOUND sidechain key — every
    /// one in practice, since nothing binds a sidechain stem — is dropped
    /// WITHOUT coverage accounting: it is not a session, so it is not a
    /// coverage hole, and counting it put one never-pruned `agent-*` id per
    /// tailed sidechain into the unbound set and `appends_skipped_unbound`,
    /// burying the real holes (module header, "Coverage is the thing to
    /// watch"). The sidechain's liveness meaning is carried separately, to
    /// its parent, by [`Self::note_sidechain_activity`].
    pub fn admit_sidechain(
        &self,
        session_key: &str,
        len: usize,
        transcript_sync_permitted: bool,
    ) -> Admit {
        self.admit_sidechain_at(session_key, len, transcript_sync_permitted, Instant::now())
    }

    /// [`Self::admit_sidechain`] with the clock supplied.
    pub(crate) fn admit_sidechain_at(
        &self,
        session_key: &str,
        len: usize,
        transcript_sync_permitted: bool,
        now: Instant,
    ) -> Admit {
        self.admit_inner(session_key, len, transcript_sync_permitted, now, true)
    }

    /// `admit` and `admit_sidechain`. `sidechain` only changes what an UNBOUND
    /// key costs: a dropped batch with no coverage accounting.
    fn admit_inner(
        &self,
        session_key: &str,
        len: usize,
        transcript_sync_permitted: bool,
        now: Instant,
        sidechain: bool,
    ) -> Admit {
        if len == 0 {
            return Admit::Drop;
        }

        // Resolve the binding HERE as well as inside the emitter. The
        // duplicate lookup is the price of coverage: the emitter's own skip is
        // a once-per-session debug line, which cannot answer "is every live
        // pane being tailed right now". Resolved BEFORE Gate 1 because the
        // liveness heartbeat does not depend on transcript consent.
        let bound = self.heartbeat_if_bound(session_key, now).bound;
        if sidechain && !bound {
            return Admit::Drop;
        }

        if !transcript_sync_permitted {
            let mut cov = self.lock_coverage();
            cov.transcript_sync_permitted = Some(false);
            cov.appends_skipped_gate_off += 1;
            return Admit::Withheld;
        }

        let mut cov = self.lock_coverage();
        cov.transcript_sync_permitted = Some(true);
        if bound {
            cov.tailed.insert(session_key.to_string());
            cov.unbound.remove(session_key);
            if crate::window_thread::fault("p5-32") {
                cov.appends_emitted += 1;
                cov.bytes_emitted += len as u64;
            }
        } else {
            cov.unbound.insert(session_key.to_string());
            cov.appends_skipped_unbound += 1;
        }
        if bound {
            Admit::Emit
        } else {
            Admit::Drop
        }
    }

    /// A subagent SIDECHAIN of `owner_key` grew by `len` bytes: liveness for
    /// the parent session (module header, "Transcript activity is liveness").
    ///
    /// The transcript watcher calls this for a
    /// `<projects>/<cwd>/<sid>/subagents/<name>.jsonl` append, with `owner_key`
    /// from [`crate::session::transcript_autobind::sidechain_owner`], BESIDE
    /// [`Self::admit_sidechain`] of the sidechain under its own key — unless
    /// the parent is a workflow session (module header).
    /// It shares `admit`'s binding lookup and heartbeat throttle, keyed by the
    /// OWNER, so a parent plus any number of sidechains still sends at most one
    /// heartbeat per [`TRANSCRIPT_HEARTBEAT_INTERVAL`]. It emits NO transcript
    /// bytes: a sidechain's content never enters the parent's transcript lane.
    /// An unbound owner heartbeats nothing. Each heartbeat the registrar
    /// RECORDS for it is counted in [`CoverageReport::sidechain_heartbeats`]
    /// and logged at INFO as `session_transcript_tailer: sidechain heartbeat
    /// recorded for parent session` with the parent's key in the structured
    /// field `owner` — at most once per parent per
    /// [`TRANSCRIPT_HEARTBEAT_INTERVAL`] — so it is observable at the runner's
    /// default log level, apart from the parent's own and the operator's
    /// heartbeats. "Recorded" means the outbox row was written; whether coord
    /// then keeps the row alive is not known here.
    pub fn note_sidechain_activity(&self, owner_key: &str, len: usize) {
        self.note_sidechain_activity_at(owner_key, len, Instant::now());
    }

    /// [`Self::note_sidechain_activity`] with the clock supplied.
    pub(crate) fn note_sidechain_activity_at(&self, owner_key: &str, len: usize, now: Instant) {
        if len == 0 {
            return;
        }
        if self.heartbeat_if_bound(owner_key, now).recorded {
            self.lock_coverage().sidechain_heartbeats += 1;
            tracing::info!(
                owner = %owner_key,
                "session_transcript_tailer: sidechain heartbeat recorded for parent session"
            );
        }
    }

    /// The liveness half of an append, shared by [`Self::admit`] /
    /// [`Self::admit_sidechain`] and [`Self::note_sidechain_activity`]: when
    /// `session_key` is BOUND and its throttle slot is due, heartbeat its coord
    /// row. Says whether the key is bound and whether the registrar RECORDED
    /// the heartbeat. One binding lookup and one throttle claim per call; an
    /// unbound key never claims the throttle slot, and a due slot stays
    /// claimed even when the registrar records nothing (the next attempt is
    /// the next window, as before).
    fn heartbeat_if_bound(&self, session_key: &str, now: Instant) -> HeartbeatOutcome {
        let bound = self.registrar.session_id_for(session_key).is_some();
        let recorded = bound
            && self.heartbeat_due(session_key, now)
            && self.registrar.heartbeat_on_interaction(session_key);
        HeartbeatOutcome { bound, recorded }
    }

    /// Claim the heartbeat slot for `session_key` at `now`: `true` (and the
    /// slot is stamped) when no heartbeat went out for it within
    /// [`TRANSCRIPT_HEARTBEAT_INTERVAL`].
    fn heartbeat_due(&self, session_key: &str, now: Instant) -> bool {
        let mut map = self
            .heartbeat_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.get(session_key).is_some_and(|last| {
            now.saturating_duration_since(*last) < TRANSCRIPT_HEARTBEAT_INTERVAL
        }) {
            return false;
        }
        if map.len() >= HEARTBEAT_THROTTLE_PRUNE_AT {
            map.retain(|_, last| {
                now.saturating_duration_since(*last) < TRANSCRIPT_HEARTBEAT_INTERVAL
            });
        }
        map.insert(session_key.to_string(), now);
        true
    }

    /// Run a transcript write on the blocking pool, at most
    /// [`TRANSCRIPT_WRITERS`] at a time; the wait for a turn is async and takes no
    /// thread. Every path that writes a transcript from the pool comes through
    /// here.
    pub(crate) async fn on_writer<R: Send + 'static>(
        self: &Arc<Self>,
        write: impl FnOnce(&Self) -> R + Send + 'static,
    ) -> Result<R, tokio::task::JoinError> {
        // The semaphore is never closed, so this is always a permit.
        let permit = if crate::window_thread::fault("p5-11") {
            None
        } else {
            Some(self.writers.clone().acquire_owned().await)
        };
        let t = self.clone();
        qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
            // Goes with the thread: an aborted caller does not stop it.
            let _held = permit;
            write(&t)
        })
        .await
    }

    /// Write one watcher batch of `session_key`: now, where that takes no wait,
    /// else from a task of the session, after the batches that wait already. The
    /// caller is NOT made to wait, because a tail that waited for other sessions'
    /// writes would send its next heartbeat late. What waits is kept in memory,
    /// which is what the session wrote meanwhile. A withheld batch that waits is
    /// recorded for the next start too ([`super::withheld_ranges`]).
    pub(crate) fn hand_batch(self: &Arc<Self>, session_key: &str, mut batch: WatcherBatch) {
        if let WatcherBatch::Emit { to, .. } = &mut batch {
            *to = self.registrar.target_for(session_key);
        }
        let withheld = matches!(batch, WatcherBatch::Withhold(_));
        let batch = {
            let mut waiting = self.lock_waiting();
            let follows = waiting.sessions.contains_key(session_key);
            // A withheld batch is made to wait before it is tried: a bind that
            // runs now has to see it.
            let batch = if follows || withheld {
                waiting.push(session_key, batch);
                None
            } else {
                Some(batch)
            };
            drop(waiting);
            if follows {
                if withheld && !crate::window_thread::fault("p5-36") {
                    self.record_withheld_soon();
                }
                return;
            }
            batch
        };
        #[cfg(test)]
        self.probe("handing");
        let Some(batch) = batch else {
            let _rest = HandOver {
                tailer: self,
                session_key,
            };
            self.try_withhold_waiting(session_key);
            return;
        };
        if let WatcherBatch::Emit {
            path,
            file_start,
            text,
            truncated,
            ..
        } = &batch
        {
            // Every permit: a write beside this one holds the logs across an
            // fsync, and this is an async worker.
            let turns = if crate::window_thread::fault("p5-26") {
                1
            } else {
                TRANSCRIPT_WRITERS as u32
            };
            let turn = self.writers.try_acquire_many(turns);
            if turn.is_ok() && self.try_emit_batch(session_key, path, *file_start, text, *truncated)
            {
                return;
            }
        }
        // Another tail of this key may have been here since the check above.
        let vacant = {
            let mut waiting = self.lock_waiting();
            if crate::window_thread::fault("p5-18") {
                waiting.sessions.remove(session_key);
            }
            waiting.push(session_key, batch)
        };
        if vacant {
            self.start_writing(session_key);
        }
    }

    fn start_writing(self: &Arc<Self>, session_key: &str) {
        tokio::spawn(self.clone().write_when_possible(session_key.to_string()));
    }

    async fn write_when_possible(self: Arc<Self>, session_key: String) {
        loop {
            let key = session_key.clone();
            let written = self
                .on_writer(move |t| {
                    {
                        let lock = t.session_lock(&key);
                        let _held = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        t.write_waiting_locked(&key);
                    }
                    // The marks have moved, so the record can forget the ranges.
                    t.record_withheld();
                })
                .await;
            if let Err(e) = written {
                tracing::warn!(
                    session_key,
                    error = %e,
                    "session_transcript_tailer: deferred transcript write failed to run (the \
                     file mark is unchanged; the next batch or a bind carries it)"
                );
                tokio::time::sleep(RETRY_AFTER_PANIC).await;
            }
            let mut waiting = self.lock_waiting();
            if waiting
                .sessions
                .get(&session_key)
                .is_none_or(VecDeque::is_empty)
            {
                waiting.sessions.remove(&session_key);
                return;
            }
        }
    }

    /// Write the batches of `session_key` that wait, in order. The caller holds
    /// the session lock.
    fn write_waiting_locked(&self, session_key: &str) {
        if crate::window_thread::fault("p5-17") {
            let all = match self.lock_waiting().sessions.get_mut(session_key) {
                Some(batches) => std::mem::take(batches),
                None => return,
            };
            for batch in all {
                self.lock_waiting().push(session_key, batch);
                if !self.write_next_locked(session_key) {
                    return;
                }
            }
            return;
        }
        while self.write_next_locked(session_key) {}
    }

    /// Write the next waiting batch; `false` when there is none. One at a time:
    /// what has not been tried yet is still in the queue when a write panics. The
    /// session's entry stays: it says that the session's task still runs.
    fn write_next_locked(&self, session_key: &str) -> bool {
        let Some(batch) = self.lock_waiting().next(session_key) else {
            return false;
        };
        #[cfg(test)]
        self.probe("batch");
        match batch {
            WatcherBatch::Emit {
                path,
                file_start,
                text,
                truncated,
                to,
                appends,
            } => {
                let to = if crate::window_thread::fault("p5-31") {
                    self.registrar.target_for(session_key)
                } else {
                    to
                };
                let sent = self.emit_locked(session_key, to, &path, file_start, &text, truncated);
                self.count_sent(appends, sent);
            }
            WatcherBatch::Withhold(r) => {
                self.withhold_locked(session_key, &r.path, r.file_start, r.len as usize);
                self.lock_waiting().applied(session_key);
            }
        }
        true
    }

    /// Move the mark past the withheld batches at the head of the queue, if that
    /// takes no wait. An emit is left to the task: it may read a gap first.
    fn try_withhold_waiting(&self, session_key: &str) {
        let Ok(_turn) = self.writers.try_acquire_many(TRANSCRIPT_WRITERS as u32) else {
            return;
        };
        if !self.logs_are_free() {
            return;
        }
        let lock = self.session_lock(session_key);
        let _held = match lock.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        let withheld_next = || {
            matches!(
                self.lock_waiting()
                    .sessions
                    .get(session_key)
                    .and_then(VecDeque::front),
                Some(WatcherBatch::Withhold(_))
            )
        };
        while withheld_next() {
            self.write_next_locked(session_key);
        }
    }

    fn lock_waiting(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queue one transcript block the RUNNER made for its own session (a workflow
    /// phase's output), if [`TranscriptEmitter::sync_open`]. Through the same few
    /// writers, off the async workers. The block is written when this returns, so a
    /// caller's blocks stay in order and a close after it finds them queued; a
    /// caller that is dropped while it waits, and then closes the session, does not
    /// lose the block.
    pub(crate) async fn emit_block(self: &Arc<Self>, session_key: &str, text: String) {
        self.write_block(session_key, text, TranscriptEmitter::sync_open)
            .await;
    }

    async fn write_block(
        self: &Arc<Self>,
        session_key: &str,
        text: String,
        sync_open: impl Fn(CoordTarget) -> bool + Send + 'static,
    ) {
        let Some(to) = self.emitter.target_for(session_key) else {
            return;
        };
        // Before the wait: a block made while sync is off is not sent, also when
        // sync is turned on meanwhile.
        if !crate::window_thread::fault("p5-33") && !sync_open(to) {
            return;
        }
        let (t, key) = (self.clone(), session_key.to_string());
        let write = move |t: &Self| {
            // And after it: sync may have been turned off.
            if crate::window_thread::fault("p5-34") || sync_open(to) {
                t.emitter.emit_to(&key, to, &text);
            }
        };
        let written = if crate::window_thread::fault("p5-29") {
            tokio::spawn(async move { t.on_writer(write).await });
            Ok(Ok(()))
        } else if crate::window_thread::fault("p5-30") {
            Ok(t.on_writer(write).await)
        } else {
            tokio::spawn(async move { t.on_writer(write).await }).await
        };
        if let Ok(Err(e)) | Err(e) = written {
            tracing::warn!(
                session_key,
                error = %e,
                "session_transcript_tailer: a transcript block was not written"
            );
        }
    }

    /// Whether a write would meet a busy log, and so wait for another session's
    /// fsync.
    fn logs_are_free(&self) -> bool {
        self.marks.is_free() && self.emitter.offsets().is_free()
    }

    /// A batch appended while Gate 1 was OFF: consent was withheld for these
    /// bytes, so a TRACKED session's mark moves past them — the gap fill must
    /// never send them later, when the toggle is back on. (An untracked
    /// session has no mark to move; its bytes are only ever sent by an
    /// explicit bind.) Blocking; the watcher hands the batch to
    /// [`Self::hand_batch`] instead.
    pub fn withhold_batch(&self, session_key: &str, path: &Path, file_start: u64, len: usize) {
        let lock = self.session_lock(session_key);
        let _held = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.withhold_locked(session_key, path, file_start, len);
    }

    fn withhold_locked(&self, session_key: &str, path: &Path, file_start: u64, len: usize) {
        self.mark_past(session_key, path, file_start, len);
        if self.marks.is_durable() {
            return;
        }
        // The mark is in memory only, so the next start needs the range.
        {
            let mut unmarked = self.lock_unmarked();
            let range = WithheldRange {
                session_key: session_key.to_string(),
                path: path.to_path_buf(),
                file_start,
                len: len as u64,
            };
            if !unmarked.iter_mut().rev().any(|r| r.extend(&range)) {
                unmarked.push(range);
            }
        }
        self.record_withheld();
    }

    fn mark_past(&self, session_key: &str, path: &Path, file_start: u64, len: usize) {
        let mk = self.mark_key(session_key, path);
        let Some(recorded) = self.marks.get(&mk).map(|m| u64::try_from(m).unwrap_or(0)) else {
            return;
        };
        let end = file_start + len as u64;
        // Validate first, exactly as an emit would: a JSONL rewritten while
        // sync is off must not keep a mark describing the OLD content, or the
        // reset that the next (sync-on) emit performs would gap-fill the new
        // content — sync-off bytes included — from 0. Re-anchor on the NEW
        // content instead: past this withheld batch, fingerprinted, so none of
        // it is ever sent.
        let mark = self.validated_mark(&mk, path, false);
        if recorded > 0 && mark == 0 {
            if let Some(fp) = first_line_fingerprint(path) {
                self.marks.set(&fingerprint_key(&mk), fp);
            }
            self.marks.set(&mk, end as i64);
            tracing::info!(
                session_key,
                anchored_at = end,
                "session_transcript_tailer: transcript rewritten while sync was off — mark \
                 re-anchored past the withheld batch on the new content"
            );
            return;
        }
        if file_start > mark {
            // A gap ABOVE the mark (a failed gap fill, a rolled-back emit, a
            // batch dropped unbound) meets a consent-off batch. Consent wins:
            // the mark still moves past both, so `[mark, file_start)` will
            // never be sent. Say so, as a hole.
            tracing::warn!(
                session_key,
                hole_from = mark,
                hole_to = file_start,
                "transcript_hole: bytes below a batch written while sync was off are skipped \
                 with it — [hole_from, hole_to) of this JSONL will not reach coord"
            );
            self.lock_coverage().transcript_holes += 1;
        }
        if end > mark {
            self.marks.set(&mk, end as i64);
        }
    }

    /// The NON-BLOCKING emit the watcher's async loop tries first. Emits and
    /// returns `true` only on the common case: the session lock and both logs are
    /// free, the watcher did not report a truncation, the batch starts exactly at
    /// the mark (no overlap to trim, no gap to fill, nothing to re-validate), and
    /// the outbox took it. Anything else returns `false` having done NOTHING, and
    /// the caller runs [`Self::emit_batch`] on a blocking thread — so a long replay holding
    /// the lock, or a gap fill reading megabytes, never stalls a runtime
    /// worker, and no batch is ever dropped for contention.
    pub fn try_emit_batch(
        &self,
        session_key: &str,
        path: &Path,
        file_start: u64,
        appended: &str,
        truncated: bool,
    ) -> bool {
        if truncated || !self.logs_are_free() {
            return false;
        }
        let lock = self.session_lock(session_key);
        let _held = match lock.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        let mk = self.mark_key(session_key, path);
        if self.current_mark(&mk) != file_start {
            return false;
        }
        let to = self.registrar.target_for(session_key);
        let sent = self.emit_range(session_key, to, &mk, path, file_start, appended);
        self.count_sent(1, sent);
        sent.is_some()
    }

    /// `appends` watcher batches were written; `sent` is [`Self::emit_range`]'s
    /// answer.
    fn count_sent(&self, appends: u64, sent: Option<(u64, u64)>) {
        if let Some((bytes @ 1.., _)) = sent {
            let mut cov = self.lock_coverage();
            cov.appends_emitted += appends;
            cov.bytes_emitted += bytes;
        }
    }

    /// The full, BLOCKING emit of one watcher batch: validate the mark
    /// against the file (rewrite detection), fill any gap below the batch from
    /// the file, then emit the batch's unseen part — all under the session
    /// lock. Synchronous file I/O; call it from a blocking context.
    pub fn emit_batch(
        &self,
        session_key: &str,
        path: &Path,
        file_start: u64,
        appended: &str,
        truncated: bool,
    ) {
        let lock = self.session_lock(session_key);
        let _held = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let to = self.registrar.target_for(session_key);
        let sent = self.emit_locked(session_key, to, path, file_start, appended, truncated);
        self.count_sent(1, sent);
    }

    /// [`Self::emit_batch`] for a caller that holds the session lock. Answers as
    /// [`Self::emit_range`] does, for the batch alone; `None` has been logged, and
    /// leaves the mark below the batch, so that the next batch or a bind sends it.
    fn emit_locked(
        &self,
        session_key: &str,
        to: Option<CoordTarget>,
        path: &Path,
        file_start: u64,
        appended: &str,
        truncated: bool,
    ) -> Option<(u64, u64)> {
        let mk = self.mark_key(session_key, path);
        if file_start > 0 && self.marks.get(&mk).is_none() {
            // FIRST SEEN on the live path, mid-file (a resumed pane whose tail
            // started at EOF): tail from here, as the pre-mark tailer did, and
            // record `[0, file_start)` as the unsent prefix. Only an explicit
            // `POST /sessions/transcript-bind` sends that prefix — backfilling
            // every sniffer-bound pane on upgrade would move ~1.2 GiB/day on
            // one box and re-send bytes the pre-mark tailer already synced.
            // H1: the watcher's tail may start INSIDE a line (a file that
            // ended in an unterminated fragment when the tail began at EOF).
            // A mark there is not on a line boundary, which `validated_mark`
            // would read as a rewrite and reset to 0 — a whole-history upload
            // with no bind. Align to the first line boundary in the batch; the
            // floor then covers the straddling line, so a later bind sends it
            // whole, and its tail fragment in this batch is dropped.
            let aligned = match newline_precedes(path, file_start) {
                Some(true) => file_start,
                Some(false) => appended
                    .find('\n')
                    .map_or(file_start + appended.len() as u64, |i| {
                        file_start + i as u64 + 1
                    }),
                None => {
                    // Cannot tell whether the tail starts mid-line (the file
                    // is unreadable right now). Fail closed: hold the batch
                    // and create NO mark, so the next batch decides again —
                    // a guessed mark mid-line would later read as a rewrite
                    // and send the whole history.
                    tracing::warn!(
                        session_key,
                        file_start,
                        "session_transcript_tailer: first-seen batch held — line boundary \
                         unreadable; the next batch retries"
                    );
                    self.lock_coverage().held_batches += 1;
                    return None;
                }
            };
            self.init_mark_at(&mk, path, aligned);
        }
        let mark = self.validated_mark(&mk, path, truncated);
        if file_start > mark {
            // Gap ABOVE an existing mark: bytes of a session already being
            // tracked that never reached the emitter (a deferred or failed
            // batch). Emit them first, from the file, so the lane stays in
            // file order.
            let gap =
                self.replay_locked(session_key, to, &mk, path, mark, Some(file_start), &|| true);
            match gap {
                Ok(pass) if pass.stopped_at.is_none() => {}
                other => {
                    tracing::warn!(
                        session_key,
                        mark,
                        file_start,
                        outcome = ?other,
                        "session_transcript_tailer: could not fill the gap below a batch — \
                         batch held back (mark unchanged; the next batch or a bind retries)"
                    );
                    return None;
                }
            }
        }
        let end = file_start + appended.len() as u64;
        if let Some(at) = self.waiting_withheld(session_key, path, file_start, end) {
            // Two tails read the same bytes, one with sync off. Consent wins.
            tracing::warn!(
                session_key,
                file_start,
                withheld_from = at,
                "session_transcript_tailer: a batch overlaps one written while sync was off — \
                 held back"
            );
            return None;
        }
        let sent = self.emit_range(session_key, to, &mk, path, file_start, appended);
        if sent.is_none() {
            tracing::warn!(
                session_key,
                file_start,
                bound = to.is_some(),
                "session_transcript_tailer: a batch was not queued — held back (mark \
                 unchanged; the next batch or a bind carries it)"
            );
        }
        sent
    }

    /// Start tracking a file mid-way: mark AND unsent-prefix floor at
    /// `offset`, fingerprint alongside, one fsync with the mark last.
    fn init_mark_at(&self, mk: &str, path: &Path, offset: u64) {
        if let Some(fp) = first_line_fingerprint(path) {
            self.marks.set(&fingerprint_key(mk), fp);
        }
        self.marks.set_many(&[
            (&prefix_floor_key(mk), offset as i64),
            (&prefix_sent_key(mk), 0),
            (mk, offset as i64),
        ]);
    }

    /// The recorded unsent-prefix floor, if any.
    fn prefix_floor(&self, mk: &str) -> Option<u64> {
        self.marks
            .get(&prefix_floor_key(mk))
            .filter(|f| *f > 0)
            .map(|f| f as u64)
    }

    /// [`Self::emit_range`] for the unsent PREFIX `[0, floor)`: the same
    /// emitter (same redaction, same lane), but its progress is the
    /// prefix-sent record rather than the mark, which already sits above the
    /// floor. Write-ahead and rolled back on a clean failure, like the mark.
    fn emit_prefix_range(
        &self,
        session_key: &str,
        to: Option<CoordTarget>,
        mk: &str,
        file_start: u64,
        text: &str,
    ) -> Option<(u64, u64)> {
        let key = prefix_sent_key(mk);
        let sent = self
            .marks
            .get(&key)
            .map(|v| u64::try_from(v).unwrap_or(0))
            .unwrap_or(0);
        let file_end = file_start + text.len() as u64;
        let from = sent.max(file_start);
        if from >= file_end {
            return Some((0, 0));
        }
        let to = to?;
        let unseen = text.get(usize::try_from(from - file_start).unwrap_or(usize::MAX)..)?;
        let lane_before = self.emitter.offsets().next_offset(session_key);
        self.report_hole_if_any(session_key, mk, lane_before);
        self.marks.set_many(&[
            (&hole_from_key(mk), from as i64),
            (&hole_end_key(mk), file_end as i64),
            (&hole_lane_key(mk), lane_before),
            (&key, file_end as i64),
        ]);
        let chunks = self.emitter.emit_to(session_key, to, unseen);
        if chunks == 0 {
            self.marks
                .set_many(&[(&key, sent as i64), (&hole_lane_key(mk), -1)]);
            return None;
        }
        Some((file_end - from, chunks as u64))
    }

    /// The mark key: session AND the file's identity ([`file_identity`]), so a
    /// re-created transcript at another path never inherits an offset and one
    /// file reached by two spellings shares one mark.
    fn mark_key(&self, session_key: &str, path: &Path) -> String {
        let mut ids = self
            .identities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = match ids.get(path) {
            Some(id) => id.clone(),
            None => {
                let id = file_identity(path);
                // Cache only a resolved identity: a path that does not exist
                // yet must be re-resolved once it does.
                if path.exists() {
                    ids.insert(path.to_path_buf(), id.clone());
                }
                id
            }
        };
        format!("{session_key}\u{1f}{id}")
    }

    /// The per-session emit lock for `session_key`.
    fn session_lock(&self, session_key: &str) -> Arc<Mutex<()>> {
        self.session_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(session_key.to_string())
            .or_default()
            .clone()
    }

    /// The mark as recorded, `0` when none.
    fn current_mark(&self, mk: &str) -> u64 {
        self.marks
            .get(mk)
            .map(|m| u64::try_from(m).unwrap_or(0))
            .unwrap_or(0)
    }

    /// The mark, trusted only if it still describes THIS file — module
    /// header, "Rewrite". A rewritten file resets the mark to 0.
    fn validated_mark(&self, mk: &str, path: &Path, truncated: bool) -> u64 {
        let mark = self.current_mark(mk);
        if mark == 0 {
            return 0;
        }
        let Ok(len) = std::fs::metadata(path).map(|m| m.len()) else {
            return mark; // unreadable now; the emit/replay reports it
        };
        let stored = self.marks.get(&fingerprint_key(mk));
        let now = first_line_fingerprint(path);
        let reason = if len < mark {
            Some("file shorter than the mark")
        } else if newline_precedes(path, mark) == Some(false) {
            Some("mark is not on a line boundary")
        } else if matches!((stored, now), (Some(s), Some(n)) if s != n) {
            Some("first line changed")
        } else if truncated && (stored.is_none() || now.is_none()) {
            // No fingerprint to overrule the watcher's own truncation report.
            Some("watcher reported truncation and no fingerprint is available")
        } else {
            None
        };
        match reason {
            Some(reason) => {
                tracing::info!(
                    mark,
                    len,
                    reason,
                    "session_transcript_tailer: transcript was rewritten — file mark reset to 0"
                );
                // The unsent-prefix record described the OLD content too.
                self.marks.set_many(&[
                    (&prefix_floor_key(mk), -1),
                    (&prefix_sent_key(mk), 0),
                    (mk, 0),
                ]);
                0
            }
            None => mark,
        }
    }

    /// Hand the file range `[file_start, file_start + text.len())` to the
    /// emitter, minus whatever the mark says is already emitted. THE one emit
    /// path for live batches, gap fills and replay. The caller holds the
    /// session lock and has already filled any gap, so the range never starts
    /// above the mark.
    ///
    /// The mark is reserved BEFORE the emit and rolled back if nothing was
    /// queued (module header, "Crash posture"). Returns `(file bytes emitted,
    /// chunks queued)`, or `None` when nothing was queued: the emitter failed, or
    /// there is no coord session to send `to`.
    fn emit_range(
        &self,
        session_key: &str,
        to: Option<CoordTarget>,
        mk: &str,
        path: &Path,
        file_start: u64,
        text: &str,
    ) -> Option<(u64, u64)> {
        let mark = self.current_mark(mk);
        let file_end = file_start + text.len() as u64;
        let from = mark.max(file_start);
        if from >= file_end {
            return Some((0, 0)); // wholly emitted already
        }
        let to = to?;
        let skip = usize::try_from(from - file_start).unwrap_or(usize::MAX);
        let Some(unseen) = text.get(skip..) else {
            // `validated_mark` keeps marks on line boundaries, which are
            // character boundaries; reaching here means the batch itself is
            // not what the file holds. Emit nothing rather than guess.
            tracing::warn!(
                session_key,
                file_start,
                mark,
                "session_transcript_tailer: mark falls inside a character of this batch — skipped"
            );
            return Some((0, 0));
        };
        if mark == 0 {
            if let Some(fp) = first_line_fingerprint(path) {
                self.marks.set(&fingerprint_key(mk), fp);
            }
        }
        let lane_before = self.emitter.offsets().next_offset(session_key);
        self.report_hole_if_any(session_key, mk, lane_before);
        // Write-ahead reservation, in one fsync, ordered range -> lane -> mark:
        // the range is written before the lane value that arms it, and the
        // mark last, so a torn append either arms nothing or arms a record
        // naming exactly the range being reserved.
        self.marks.set_many(&[
            (&hole_from_key(mk), from as i64),
            (&hole_end_key(mk), file_end as i64),
            (&hole_lane_key(mk), lane_before),
            (mk, file_end as i64),
        ]);
        let chunks = self.emitter.emit_to(session_key, to, unseen);
        if chunks == 0 {
            // Clean failure: nothing was queued. Roll the mark back and clear
            // the hole record — this is a retry, not a hole.
            self.marks
                .set_many(&[(mk, mark as i64), (&hole_lane_key(mk), -1)]);
            return None;
        }
        Some((file_end - from, chunks as u64))
    }

    /// Hole visibility (no delivery change). Every reservation — live or
    /// prefix — records the emitter's lane value before its emit and the byte
    /// range it reserved. If the lane has NOT advanced past that value by the
    /// next reservation, that emit never queued its bytes (the runner died
    /// between the reservation and the outbox), so the range never reached
    /// coord. Logged once and counted; the record is overwritten by the
    /// reservation that follows. Records are written range, then lane, then
    /// mark (rollback: mark, then lane), so a torn reservation arms either
    /// nothing or a record naming the torn range itself; in the second case
    /// the range may in fact be retried (its mark never committed), so a crash
    /// mid-append can over-report that one range.
    fn report_hole_if_any(&self, session_key: &str, mk: &str, lane_now: i64) {
        let Some(lane_then) = self.marks.get(&hole_lane_key(mk)).filter(|l| *l >= 0) else {
            return;
        };
        let get = |k: String| {
            self.marks
                .get(&k)
                .map(|v| u64::try_from(v).unwrap_or(0))
                .unwrap_or(0)
        };
        let (from, to) = (get(hole_from_key(mk)), get(hole_end_key(mk)));
        if lane_now <= lane_then && from < to {
            tracing::warn!(
                session_key,
                hole_from = from,
                hole_to = to,
                lane = lane_now,
                "transcript_hole: a reserved transcript range was never queued (the runner \
                 stopped between reserving it and the outbox write); bytes \
                 [hole_from, hole_to) of this JSONL did not reach coord"
            );
            self.lock_coverage().transcript_holes += 1;
            // Consumed: report a given hole once (only on this rare path, so
            // the steady state pays no extra fsync).
            self.marks.set(&hole_lane_key(mk), -1);
        }
    }

    /// Bind `session_key` (a Claude Code session id, the JSONL stem) into the
    /// transcript lane and replay the part of `path` not yet emitted. The
    /// route behind `POST /sessions/transcript-bind`; see the module header.
    ///
    /// `sync_open` is Gate 1, ASKED here and not passed as an answer: this call
    /// may have waited for a writer and for the session lock, and the user may
    /// have turned sync off meanwhile. It is asked under the session lock and
    /// again after each part of the file is read, before that part is sent.
    ///
    /// Order is load-bearing: the session lock first, then Gate 1 (a disabled
    /// toggle writes nothing, the binding included), then the binding, then
    /// the replay — all under the one lock a concurrent watcher batch also
    /// takes, so the lane stays in file order. The replay covers whole lines
    /// only, exactly as the watcher reads them.
    ///
    /// A key the registrar ALREADY maps is never re-registered: its existing
    /// coord session is returned (`already_bound`), whatever `req.adopt` says.
    ///
    /// Synchronous file I/O; call it from a blocking context.
    pub fn bind_and_replay(
        &self,
        session_key: &str,
        path: &Path,
        req: BindRequest,
        sync_open: &dyn Fn() -> bool,
    ) -> Result<BindOutcome, BindRefusal> {
        let lock = self.session_lock(session_key);
        let _held = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !sync_open() {
            return Err(BindRefusal::SyncDisabled);
        }
        // First what waits for a writer: a batch whose consent was withheld must
        // have moved the mark before the replay reads from it.
        if !crate::window_thread::fault("p5-12") {
            self.write_waiting_locked(session_key);
        }

        let existing = self.registrar.session_id_for(session_key);
        let already_bound = existing.is_some();
        let (coord_session_id, adopted) = match existing {
            // Already mapped: never a second row. A requested adoption of a
            // DIFFERENT row is refused rather than silently answered with the
            // mapped one, so the caller never reads back the wrong session.
            Some(id) => match req.adopt {
                Some(requested) if requested != id => {
                    return Err(BindRefusal::BoundToOtherRow {
                        bound: id,
                        requested,
                    })
                }
                requested => (id, requested == Some(id)),
            },
            None => {
                let bound = match (req.adopt, req.live_pane_tenant) {
                    (Some(row), Some(tenant)) => {
                        self.registrar.bind_transcript_session_on_live_pane(
                            session_key,
                            row,
                            tenant,
                            req.resume.clone(),
                        )
                    }
                    _ => self.registrar.bind_transcript_session(
                        session_key,
                        req.adopt,
                        req.tenant,
                        req.resume.clone(),
                    ),
                };
                let id = bound.map_err(|e| match e {
                    TranscriptBindRefusal::RegistrationDisabled => {
                        BindRefusal::RegistrationDisabled
                    }
                    TranscriptBindRefusal::CoordSessionInUse => BindRefusal::CoordSessionInUse,
                })?;
                (id, req.adopt == Some(id))
            }
        };
        {
            let mut cov = self.lock_coverage();
            cov.unbound.remove(session_key);
            cov.tailed.insert(session_key.to_string());
        }

        let to = self.registrar.target_for(session_key);
        let mk = self.mark_key(session_key, path);
        let mark = self.validated_mark(&mk, path, false);
        let unreadable =
            |e: std::io::Error| BindRefusal::Unreadable(format!("{}: {e}", path.display()));
        self.report_hole_if_any(
            session_key,
            &mk,
            self.emitter.offsets().next_offset(session_key),
        );

        // 1. The unsent prefix `[0, floor)` the live path deliberately left
        //    (module header, "Unsent prefix") — only this door sends it. Then
        //    clear the floor, so a re-bind replays nothing.
        let mut pass = ReplayPass::default();
        let mut prefix_truncated_bytes = 0u64;
        let mut prefix_after_chunk_offset = None;
        if let Some(floor) = self.prefix_floor(&mk) {
            let sent = self
                .marks
                .get(&prefix_sent_key(&mk))
                .map(|v| u64::try_from(v).unwrap_or(0))
                .unwrap_or(0);
            // M-c: only the MOST RECENT `prefix_cap` bytes of the unsent
            // prefix, starting on a line boundary. The prefix arrives after the
            // live bytes, and coord's warm FIFO evicts in arrival order, so an
            // uncapped prefix would push the author's recent work out of warm.
            let start = if floor.saturating_sub(sent) > self.prefix_cap {
                let raw = floor - self.prefix_cap;
                next_line_start(path, raw, floor).map_err(unreadable)?
            } else {
                sent
            };
            prefix_truncated_bytes = start.saturating_sub(sent);
            if prefix_truncated_bytes > 0 {
                self.marks.set(&prefix_sent_key(&mk), start as i64);
            }
            let lane_before_prefix = self.emitter.offsets().next_offset(session_key);
            pass = self
                .replay_with(
                    path,
                    start,
                    Some(floor),
                    session_key,
                    sync_open,
                    |start, text| self.emit_prefix_range(session_key, to, &mk, start, text),
                )
                .map_err(unreadable)?;
            if pass.bytes > 0 {
                prefix_after_chunk_offset = Some(lane_before_prefix);
            }
            if pass.stopped_at.is_none() {
                // Clear the floor ALONE — one entry cannot tear. Writing the
                // progress reset beside it could keep `sent = 0` with the floor
                // intact after a torn append, and the next bind would re-send
                // the whole prefix. The stale progress value is harmless: only
                // `init_mark_at` (which resets it) or a rewrite reset (which
                // resets it) can create a floor again.
                self.marks.set(&prefix_floor_key(&mk), -1);
            }
        }

        // 2. Continue from the mark through the last complete line — for a
        //    never-tailed session that is the whole file from 0.
        if pass.stopped_at.is_none() {
            let cont = self
                .replay_locked(session_key, to, &mk, path, mark, None, sync_open)
                .map_err(unreadable)?;
            pass.bytes += cont.bytes;
            pass.chunks += cont.chunks;
            pass.stopped_at = cont.stopped_at;
        }
        if self.marks.get(&mk).is_none() {
            // Bound but nothing to send yet: record the mark so later live
            // batches are a tracked session's (gap-filled from 0), never a
            // first-seen one's.
            self.marks.set(&mk, 0);
        }
        tracing::info!(
            session_key,
            coord_session = %coord_session_id,
            already_bound,
            adopted,
            replayed_bytes = pass.bytes,
            replayed_chunks = pass.chunks,
            replay_stopped_at = ?pass.stopped_at,
            path = %path.display(),
            "session_transcript_tailer: transcript bound on request"
        );
        Ok(BindOutcome {
            coord_session_id,
            already_bound,
            adopted,
            replayed_bytes: pass.bytes,
            replayed_chunks: pass.chunks,
            replay_stopped_at: pass.stopped_at,
            prefix_truncated_bytes,
            prefix_after_chunk_offset,
        })
    }

    /// Read `path` over `[from, until)` — `until = None` meaning "through the
    /// last complete line" — and feed it through [`Self::emit_range`] in
    /// bounded, line-aligned batches. Caller holds the session lock.
    ///
    /// `stopped_at` is set when the pass could not cover its range: the
    /// emitter queued nothing (the batch's start), a non-UTF-8 line, sync turned
    /// off, a withheld batch that waits ([`Self::waiting_withheld`]), or — for a
    /// bounded gap fill — the file not holding complete lines up to `until`.
    ///
    /// Both of those are asked about each batch AFTER it was read, so bytes that
    /// the watcher found to be withheld by then are not sent.
    fn replay_locked(
        &self,
        session_key: &str,
        to: Option<CoordTarget>,
        mk: &str,
        path: &Path,
        from: u64,
        until: Option<u64>,
        sync_open: &dyn Fn() -> bool,
    ) -> std::io::Result<ReplayPass> {
        self.replay_with(path, from, until, session_key, sync_open, |start, text| {
            self.emit_range(session_key, to, mk, path, start, text)
        })
    }

    /// The batching core of [`Self::replay_locked`], over any emit function.
    fn replay_with(
        &self,
        path: &Path,
        from: u64,
        until: Option<u64>,
        session_key: &str,
        sync_open: &dyn Fn() -> bool,
        emit: impl Fn(u64, &str) -> Option<(u64, u64)>,
    ) -> std::io::Result<ReplayPass> {
        let mut file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        let end = until.unwrap_or(len).min(len);
        let mut pass = ReplayPass::default();
        if from >= end {
            if until.is_some_and(|u| from < u) {
                pass.stopped_at = Some(from);
            }
            return Ok(pass);
        }
        file.seek(SeekFrom::Start(from))?;
        let mut reader = BufReader::new(file.take(end - from));

        let mut pos = from;
        let mut batch = String::new();
        let mut batch_start = pos;
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            // EOF, or an unterminated tail the writer has not finished: the
            // watcher delivers that line once its newline lands.
            let complete = n > 0 && line.last() == Some(&b'\n');
            let text = if complete {
                std::str::from_utf8(&line).ok()
            } else {
                None
            };
            if let Some(text) = text {
                batch.push_str(text);
                pos += n as u64;
            } else if complete {
                // The watcher's `read_line` stops at an invalid-UTF-8 line
                // too, so the lane never gets past it either way.
                tracing::warn!(
                    session_key,
                    offset = pos,
                    "session_transcript_tailer: replay stopped at a non-UTF-8 line"
                );
                pass.stopped_at = Some(pos);
            }
            let stop = text.is_none();
            if !batch.is_empty() && (stop || batch.len() >= REPLAY_BATCH_BYTES) {
                #[cfg(test)]
                self.probe("replay");
                if !crate::window_thread::fault("p5-16") && !sync_open() {
                    pass.stopped_at = Some(batch_start);
                    return Ok(pass);
                }
                let withheld = if crate::window_thread::fault("p5-19") {
                    None
                } else {
                    self.waiting_withheld(session_key, path, batch_start, pos)
                };
                if let Some(at) = withheld {
                    // Whole lines only: a mark inside a line reads as a rewrite.
                    let before = (at - batch_start) as usize;
                    let keep = batch.as_bytes()[..before]
                        .iter()
                        .rposition(|b| *b == b'\n')
                        .map_or(0, |i| i + 1);
                    batch.truncate(keep);
                }
                if !batch.is_empty() {
                    match emit(batch_start, &batch) {
                        Some((b, c)) => {
                            pass.bytes += b;
                            pass.chunks += c;
                        }
                        None => {
                            // Nothing queued: stop BEFORE this batch rather than
                            // skip ahead of a hole.
                            pass.stopped_at = Some(batch_start);
                            return Ok(pass);
                        }
                    }
                }
                if withheld.is_some() {
                    pass.stopped_at = Some(batch_start + batch.len() as u64);
                    return Ok(pass);
                }
                batch.clear();
                batch_start = pos;
            }
            if stop {
                break;
            }
        }
        if pass.stopped_at.is_none() && until.is_some_and(|u| pos < u) {
            pass.stopped_at = Some(pos);
        }
        Ok(pass)
    }

    /// Current coverage. Cheap; safe to call from a command handler.
    pub fn coverage(&self) -> CoverageReport {
        let cov = self.lock_coverage();
        CoverageReport {
            transcript_sync_permitted: cov.transcript_sync_permitted,
            sessions_tailed: cov.tailed.len(),
            sessions_unbound: cov.unbound.len(),
            unbound_session_ids: cov
                .unbound
                .iter()
                .take(MAX_REPORTED_UNBOUND)
                .cloned()
                .collect(),
            appends_emitted: cov.appends_emitted,
            bytes_emitted: cov.bytes_emitted,
            appends_skipped_unbound: cov.appends_skipped_unbound,
            appends_skipped_gate_off: cov.appends_skipped_gate_off,
            transcript_holes: cov.transcript_holes,
            held_batches: cov.held_batches,
            autobind_adopted: cov.autobind_adopted,
            autobind_minted: cov.autobind_minted,
            autobind_deferred: cov.autobind_deferred,
            autobind_adopted_live_pane: cov.autobind_adopted_live_pane,
            sidechain_heartbeats: cov.sidechain_heartbeats,
        }
    }

    /// Spawn the periodic coverage summary. One task for the process lifetime.
    ///
    /// It logs only when something moved since the last sample, EXCEPT that a
    /// run with unbound sessions and nothing emitted keeps reporting — that is
    /// precisely the state ("running, reaching nobody") a quiet log would hide,
    /// and it is the one the exit criterion is about. It is a `warn!` in that
    /// state and an `info!` otherwise, so the coverage hole is greppable
    /// without reading counts.
    pub fn start_coverage_reporter(self: &Arc<Self>) {
        let tailer = self.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(COVERAGE_REPORT_INTERVAL).await;
                tailer.report_coverage_once();
            }
        });
    }

    /// One summary emission. Split out from the loop so it is directly
    /// testable without a timer. Returns whether a line was logged.
    ///
    /// "Moved" counts holes and held batches as well as appends: a
    /// `transcript_hole` is the one loss this module makes visible, so a
    /// sample whose only change is a new hole must still be reported.
    fn report_coverage_once(&self) -> bool {
        let report = self.coverage();
        let counters = [
            report.appends_emitted,
            report.appends_skipped_unbound,
            report.appends_skipped_gate_off,
            report.transcript_holes,
            report.held_batches,
            report.autobind_adopted,
            report.autobind_minted,
            report.autobind_deferred,
            report.autobind_adopted_live_pane,
            report.sidechain_heartbeats,
        ];

        let mut cov = self.lock_coverage();
        let moved = counters != cov.last_reported;
        cov.last_reported = counters;
        drop(cov);

        let blind = report.sessions_unbound > 0 && report.sessions_tailed == 0;
        if !moved && !blind {
            return false;
        }

        if blind {
            tracing::warn!(
                transcript_sync_permitted = ?report.transcript_sync_permitted,
                sessions_unbound = report.sessions_unbound,
                unbound_session_ids = %report.unbound_session_ids.join(","),
                appends_skipped_unbound = report.appends_skipped_unbound,
                transcript_holes = report.transcript_holes,
                held_batches = report.held_batches,
                autobind_deferred = report.autobind_deferred,
                sidechain_heartbeats = report.sidechain_heartbeats,
                "session_transcript_tailer: RUNNING BUT REACHING NO PANE — every watched \
                 transcript lacks a coord session binding, so nothing is being synced. The \
                 watcher binds each transcript itself (transcript_autobind) and the \
                 claude --resume sniffer binds typed resumes; nothing bound here means \
                 Gate 1 is off, coord is unreadable (autobind_deferred), or registration \
                 is disabled. GET /sessions/transcript-coverage serves these counts."
            );
        } else {
            tracing::info!(
                transcript_sync_permitted = ?report.transcript_sync_permitted,
                sessions_tailed = report.sessions_tailed,
                sessions_unbound = report.sessions_unbound,
                unbound_session_ids = %report.unbound_session_ids.join(","),
                appends_emitted = report.appends_emitted,
                bytes_emitted = report.bytes_emitted,
                appends_skipped_unbound = report.appends_skipped_unbound,
                appends_skipped_gate_off = report.appends_skipped_gate_off,
                transcript_holes = report.transcript_holes,
                held_batches = report.held_batches,
                autobind_adopted = report.autobind_adopted,
                autobind_adopted_live_pane = report.autobind_adopted_live_pane,
                autobind_minted = report.autobind_minted,
                autobind_deferred = report.autobind_deferred,
                sidechain_heartbeats = report.sidechain_heartbeats,
                "session_transcript_tailer: coverage"
            );
        }
        true
    }

    fn lock_coverage(&self) -> std::sync::MutexGuard<'_, Coverage> {
        self.coverage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl std::fmt::Debug for SessionTranscriptTailer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let cov = self.lock_coverage();
        f.debug_struct("SessionTranscriptTailer")
            .field("sessions_tailed", &cov.tailed.len())
            .field("sessions_unbound", &cov.unbound.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::local_store::OutboxWriter;
    use crate::session::SessionEventKind;
    use tempfile::tempdir;
    use uuid::Uuid;

    /// A transcript path that does not exist — for the cases that exercise
    /// gating and binding but never need the file.
    const NO_FILE: &str = "/nonexistent/qontinui-tailer-test/none.jsonl";

    /// Build a tailer over a tempdir outbox, mirroring production wiring
    /// (registrar and emitter share the SAME outbox `Arc`, and the emitter
    /// derives its durable offset sidecar from that outbox's path).
    ///
    /// Calling this twice against one `dir` models a runner RESTART: fresh
    /// in-memory state everywhere, same files on disk.
    fn tailer(
        dir: &std::path::Path,
    ) -> (
        Arc<SessionTranscriptTailer>,
        Arc<AiCoordRegistrar>,
        Arc<OutboxWriter>,
    ) {
        let outbox = Arc::new(OutboxWriter::open(dir.join("outbox.jsonl")).unwrap());
        let machine_id = Uuid::new_v4();
        let registrar = Arc::new(AiCoordRegistrar::with_tenant_resolver(
            outbox.clone(),
            machine_id,
            || None,
        ));
        let emitter = Arc::new(TranscriptEmitter::new(
            outbox.clone(),
            machine_id,
            registrar.clone(),
        ));
        (
            Arc::new(SessionTranscriptTailer::new(emitter, registrar.clone())),
            registrar,
            outbox,
        )
    }

    /// Register an interactive pane exactly as `typed_resume_sniff` does.
    /// `register_sniffed_session` is gated on the process-global
    /// `QONTINUI_SESSION_AUTOMATION_REGISTER` env var that the coord_register
    /// suite toggles under its own lock, so retry briefly rather than flake.
    fn sniff_register(registrar: &AiCoordRegistrar, claude_session_id: &str) -> Uuid {
        (0..100)
            .find_map(|_| {
                registrar
                    .register_sniffed_session(claude_session_id, "Terminal 1", None)
                    .or_else(|| {
                        std::thread::sleep(Duration::from_millis(10));
                        None
                    })
            })
            .expect("register_sniffed_session")
    }

    /// Transcript chunk offsets grouped by the coord session that emitted
    /// them, in seq order within each — the grain `OutboxWriter::pending`
    /// actually guarantees. Use this wherever a case spans more than one coord
    /// session; the order BETWEEN sessions is decided by comparing two random
    /// UUIDv7 low halves and is not a property worth asserting.
    fn transcript_chunks(outbox: &OutboxWriter) -> std::collections::HashMap<Uuid, Vec<i64>> {
        let mut by_session: std::collections::HashMap<Uuid, Vec<i64>> =
            std::collections::HashMap::new();
        for r in outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::OutputChunk.as_str())
        {
            by_session
                .entry(r.session_id)
                .or_default()
                .push(r.payload["chunk_offset"].as_i64().unwrap());
        }
        by_session
    }

    fn transcript_offsets(outbox: &OutboxWriter) -> Vec<i64> {
        outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::OutputChunk.as_str())
            .map(|r| r.payload["chunk_offset"].as_i64().unwrap())
            .collect()
    }

    /// An UNBOUND pane is counted as a coverage hole rather than disappearing
    /// into a debug line, and binding it later clears the hole. This is the
    /// exit-criterion signal: "running" vs "running and reaching every pane".
    #[test]
    fn unbound_pane_is_counted_then_cleared_on_binding() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let path = jsonl(
            dir.path(),
            &csid,
            "{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n",
        );

        t.on_appended_gated(&csid, &path, 0, "{\"type\":\"user\"}\n", false, true);
        let r = t.coverage();
        assert_eq!(r.sessions_unbound, 1, "unbound pane is visible");
        assert_eq!(r.unbound_session_ids, vec![csid.clone()]);
        assert_eq!(r.sessions_tailed, 0);
        assert_eq!(r.appends_skipped_unbound, 1);
        assert!(
            transcript_offsets(&outbox).is_empty(),
            "an unbound pane writes nothing"
        );

        sniff_register(&registrar, &csid);
        t.on_appended_gated(&csid, &path, 16, "{\"type\":\"assistant\"}\n", false, true);
        let r = t.coverage();
        assert_eq!(r.sessions_unbound, 0, "binding clears the coverage hole");
        assert_eq!(r.sessions_tailed, 1);
        assert_eq!(r.appends_emitted, 1);
    }

    /// Gate 1 off: nothing is written, and the skip is counted under its OWN
    /// label so a silent run is diagnosable as consent rather than as a
    /// coverage hole.
    #[test]
    fn gate_off_writes_nothing_and_is_counted_separately() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        sniff_register(&registrar, &csid);

        t.on_appended_gated(
            &csid,
            NO_FILE.as_ref(),
            0,
            "should not leave the machine",
            false,
            false,
        );

        assert!(transcript_offsets(&outbox).is_empty());
        let r = t.coverage();
        assert_eq!(r.transcript_sync_permitted, Some(false));
        assert_eq!(r.appends_skipped_gate_off, 1);
        assert_eq!(r.appends_skipped_unbound, 0);
        assert_eq!(r.sessions_tailed, 0);
        assert_eq!(r.sessions_unbound, 0);
    }

    /// Heartbeat outbox rows written for coord session `coord`.
    fn heartbeats_for(outbox: &OutboxWriter, coord: Uuid) -> usize {
        outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| {
                r.event_kind == SessionEventKind::Heartbeat.as_str() && r.session_id == coord
            })
            .count()
    }

    fn all_heartbeats(outbox: &OutboxWriter) -> usize {
        outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Heartbeat.as_str())
            .count()
    }

    /// Phase 3 of plan
    /// `2026-10-11-a-live-runner-sessions-coord-row-once-reaped-stays-closed-under-its-own-heartbeats`:
    /// a bound session's growing transcript heartbeats its coord row — once per
    /// throttle window however many appends land in it, and again in the next.
    #[test]
    fn transcript_activity_heartbeats_a_bound_row_once_per_window() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let coord = sniff_register(&registrar, &csid);
        let before = heartbeats_for(&outbox, coord);

        let t0 = Instant::now();
        for i in 0..10u64 {
            let at = t0 + Duration::from_secs(i * 5);
            assert_eq!(t.admit_at(&csid, 8, true, at), Admit::Emit);
        }
        assert_eq!(
            heartbeats_for(&outbox, coord) - before,
            1,
            "N appends inside one window must record exactly one Heartbeat row"
        );

        // A second burst after the window records another.
        let later = t0 + TRANSCRIPT_HEARTBEAT_INTERVAL + Duration::from_secs(1);
        for i in 0..5u64 {
            t.admit_at(&csid, 8, true, later + Duration::from_secs(i));
        }
        assert_eq!(heartbeats_for(&outbox, coord) - before, 2);

        // An empty append is not activity.
        let much_later = later + TRANSCRIPT_HEARTBEAT_INTERVAL * 2;
        assert_eq!(t.admit_at(&csid, 0, true, much_later), Admit::Drop);
        assert_eq!(heartbeats_for(&outbox, coord) - before, 2);
    }

    /// An unbound session has no row to heartbeat — and must not get one. Nor
    /// may its unbound appends spend the throttle window: the first append
    /// after the key is bound heartbeats at once, not up to 60 s later.
    #[test]
    fn transcript_activity_on_an_unbound_key_heartbeats_nothing() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let t0 = Instant::now();
        for i in 0..3u64 {
            assert_eq!(
                t.admit_at(&csid, 8, true, t0 + Duration::from_secs(i)),
                Admit::Drop
            );
        }
        assert_eq!(t.admit_at(&csid, 8, false, t0), Admit::Withheld);
        assert_eq!(all_heartbeats(&outbox), 0);

        // Bound inside what would have been the throttle window.
        let coord = sniff_register(&registrar, &csid);
        let before = heartbeats_for(&outbox, coord);
        t.admit_at(&csid, 8, false, t0 + Duration::from_secs(5));
        assert_eq!(
            heartbeats_for(&outbox, coord) - before,
            1,
            "the unbound appends did not claim the throttle slot"
        );
    }

    /// Gate 1 governs transcript CONTENT, not liveness: with consent off a
    /// bound session still heartbeats (once per window), and no chunk leaves.
    #[test]
    fn transcript_activity_heartbeats_even_with_gate_1_off() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let coord = sniff_register(&registrar, &csid);
        let before = heartbeats_for(&outbox, coord);

        let t0 = Instant::now();
        for i in 0..4u64 {
            assert_eq!(
                t.admit_at(&csid, 8, false, t0 + Duration::from_secs(i)),
                Admit::Withheld
            );
        }
        assert_eq!(heartbeats_for(&outbox, coord) - before, 1);
        assert!(transcript_offsets(&outbox).is_empty(), "no content left");
    }

    /// The entry the transcript watcher calls (`admit`, on the wall clock)
    /// heartbeats a bound row too — whatever the sync gate says — and throttles
    /// a burst to one row.
    #[test]
    fn the_watcher_entry_heartbeats_a_bound_row_with_sync_withheld() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let coord = sniff_register(&registrar, &csid);
        let before = heartbeats_for(&outbox, coord);

        for _ in 0..3 {
            assert_eq!(t.admit(&csid, 8, false), Admit::Withheld);
        }
        assert_eq!(heartbeats_for(&outbox, coord) - before, 1);
    }

    /// The throttle map is bounded: once it reaches the prune threshold, keys
    /// whose window has elapsed are forgotten.
    #[test]
    fn the_heartbeat_throttle_map_prunes_expired_keys() {
        let dir = tempdir().unwrap();
        let (t, _registrar, _outbox) = tailer(dir.path());
        let t0 = Instant::now();
        for i in 0..HEARTBEAT_THROTTLE_PRUNE_AT {
            assert!(t.heartbeat_due(&format!("k{i}"), t0));
        }
        let later = t0 + TRANSCRIPT_HEARTBEAT_INTERVAL;
        assert!(t.heartbeat_due("fresh", later));
        let map = t.heartbeat_at.lock().unwrap();
        assert_eq!(map.len(), 1, "every expired key was pruned");
        assert!(map.contains_key("fresh"));
    }

    /// `<dir>/.claude/projects/-cwd/<parent>/subagents/<name>.jsonl` and the
    /// key the watcher tails it under (its stem) — the shape of a subagent
    /// sidechain, so the owner key comes from the real path parser.
    fn sidechain(dir: &std::path::Path, parent: &str, name: &str) -> (String, String) {
        let path = dir
            .join(".claude/projects/-cwd")
            .join(parent)
            .join(format!("subagents/{name}.jsonl"));
        let owner = crate::session::transcript_autobind::sidechain_owner(&path)
            .map(|o| o.key)
            .expect("a sidechain path names its parent");
        (owner, name.to_string())
    }

    /// One sidechain append as the transcript watcher handles it:
    /// `admit_sidechain` under the sidechain's own key, then the owner's
    /// liveness note.
    fn sidechain_append(t: &SessionTranscriptTailer, owner: &str, key: &str, at: Instant) -> Admit {
        let verdict = t.admit_sidechain_at(key, 8, true, at);
        t.note_sidechain_activity_at(owner, 8, at);
        verdict
    }

    /// Plan
    /// `2026-11-23-coord-closes-a-session-parked-on-background-subagents-and-the-heartbeat-d2-veto-fires-its-net`
    /// Phase 2: while a session waits on a background subagent its own
    /// `.jsonl` is quiet and only `<sid>/subagents/<name>.jsonl` grows. That
    /// growth heartbeats the BOUND parent's coord row, once per window.
    #[test]
    fn a_subagent_sidechain_append_heartbeats_the_bound_parent_once_per_window() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let coord = sniff_register(&registrar, &csid);
        let (owner, key) = sidechain(dir.path(), &csid, "agent-a1b2c3");
        assert_eq!(owner, csid);
        let before = heartbeats_for(&outbox, coord);

        let t0 = Instant::now();
        for i in 0..10u64 {
            let at = t0 + Duration::from_secs(i * 5);
            assert_eq!(sidechain_append(&t, &owner, &key, at), Admit::Drop);
        }
        assert_eq!(
            heartbeats_for(&outbox, coord) - before,
            1,
            "sidechain appends inside one window heartbeat the parent exactly once"
        );

        let later = t0 + TRANSCRIPT_HEARTBEAT_INTERVAL + Duration::from_secs(1);
        sidechain_append(&t, &owner, &key, later);
        assert_eq!(heartbeats_for(&outbox, coord) - before, 2);

        // An empty sidechain append is not activity.
        t.note_sidechain_activity_at(&owner, 0, later + TRANSCRIPT_HEARTBEAT_INTERVAL * 2);
        assert_eq!(heartbeats_for(&outbox, coord) - before, 2);
    }

    /// A parent plus N sidechains share ONE throttle slot: interleaved appends
    /// from all of them inside a window still send one heartbeat.
    #[test]
    fn parent_and_sidechain_share_one_throttle_slot() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let coord = sniff_register(&registrar, &csid);
        let (owner, a) = sidechain(dir.path(), &csid, "agent-a");
        let (_, b) = sidechain(dir.path(), &csid, "agent-b");
        let before = heartbeats_for(&outbox, coord);

        let t0 = Instant::now();
        assert_eq!(t.admit_at(&csid, 8, true, t0), Admit::Emit);
        sidechain_append(&t, &owner, &a, t0 + Duration::from_secs(1));
        sidechain_append(&t, &owner, &b, t0 + Duration::from_secs(2));
        t.admit_at(&csid, 8, true, t0 + Duration::from_secs(3));
        assert_eq!(heartbeats_for(&outbox, coord) - before, 1);

        // A sidechain that claims the slot first holds it for the parent too.
        let w2 = t0 + TRANSCRIPT_HEARTBEAT_INTERVAL + Duration::from_secs(1);
        sidechain_append(&t, &owner, &a, w2);
        t.admit_at(&csid, 8, true, w2 + Duration::from_secs(1));
        assert_eq!(heartbeats_for(&outbox, coord) - before, 2);
    }

    /// A sidechain whose parent has no binding heartbeats nothing — and does
    /// not spend the parent's throttle slot before it is bound.
    #[test]
    fn a_sidechain_of_an_unbound_parent_heartbeats_nothing() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (owner, key) = sidechain(dir.path(), &csid, "agent-x");
        let t0 = Instant::now();
        for i in 0..3u64 {
            sidechain_append(&t, &owner, &key, t0 + Duration::from_secs(i));
        }
        assert_eq!(all_heartbeats(&outbox), 0);

        let coord = sniff_register(&registrar, &csid);
        let before = heartbeats_for(&outbox, coord);
        sidechain_append(&t, &owner, &key, t0 + Duration::from_secs(5));
        assert_eq!(
            heartbeats_for(&outbox, coord) - before,
            1,
            "the unbound sidechain appends did not claim the parent's slot"
        );
    }

    /// Review fix (runner review r1, finding 3): a sidechain's own key is not
    /// a session, so its unbound batches are dropped WITHOUT coverage
    /// accounting — whatever Gate 1 says — while the parent lane's unbound
    /// accounting is unchanged.
    #[test]
    fn a_sidechain_stem_is_not_counted_as_a_coverage_hole() {
        let dir = tempdir().unwrap();
        let (t, _registrar, _outbox) = tailer(dir.path());
        let t0 = Instant::now();
        for i in 0..3u64 {
            assert_eq!(
                t.admit_sidechain_at("agent-x", 8, true, t0 + Duration::from_secs(i)),
                Admit::Drop
            );
        }
        assert_eq!(t.admit_sidechain_at("agent-y", 8, false, t0), Admit::Drop);
        let r = t.coverage();
        assert!(
            r.unbound_session_ids.is_empty(),
            "no sidechain stem is reported as a coverage hole: {:?}",
            r.unbound_session_ids
        );
        assert_eq!(r.sessions_unbound, 0);
        assert_eq!(r.appends_skipped_unbound, 0);
        assert_eq!(r.appends_skipped_gate_off, 0);

        // The parent lane is unchanged: an unbound SESSION key is still a hole.
        let csid = Uuid::new_v4().to_string();
        assert_eq!(t.admit_at(&csid, 8, true, t0), Admit::Drop);
        let r = t.coverage();
        assert_eq!(r.unbound_session_ids, vec![csid]);
        assert_eq!(r.appends_skipped_unbound, 1);
    }

    /// Plan Phase 2 sentinel: every heartbeat a sidechain note SENDS is counted
    /// apart from every other heartbeat — once per window however many
    /// sidechain batches land in it, and never for the parent's own append.
    #[test]
    fn sidechain_heartbeats_counts_each_heartbeat_a_sidechain_sends() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let coord = sniff_register(&registrar, &csid);
        let before = heartbeats_for(&outbox, coord);
        assert_eq!(t.coverage().sidechain_heartbeats, 0);

        // Two sidechain batches inside one window: one heartbeat, one count.
        let t0 = Instant::now();
        t.note_sidechain_activity_at(&csid, 8, t0);
        t.note_sidechain_activity_at(&csid, 8, t0 + Duration::from_secs(5));
        assert_eq!(heartbeats_for(&outbox, coord) - before, 1);
        assert_eq!(t.coverage().sidechain_heartbeats, 1);

        // The parent's OWN append in the next window heartbeats, but is not a
        // sidechain heartbeat; a sidechain note behind it is throttled.
        let w2 = t0 + TRANSCRIPT_HEARTBEAT_INTERVAL + Duration::from_secs(1);
        assert_eq!(t.admit_at(&csid, 8, false, w2), Admit::Withheld);
        t.note_sidechain_activity_at(&csid, 8, w2 + Duration::from_secs(1));
        assert_eq!(heartbeats_for(&outbox, coord) - before, 2);
        assert_eq!(t.coverage().sidechain_heartbeats, 1);

        // The next window's first sidechain note sends, and counts.
        let w3 = w2 + TRANSCRIPT_HEARTBEAT_INTERVAL + Duration::from_secs(1);
        t.note_sidechain_activity_at(&csid, 8, w3);
        assert_eq!(heartbeats_for(&outbox, coord) - before, 3);
        assert_eq!(t.coverage().sidechain_heartbeats, 2);
    }

    /// Review fix (runner review r4, finding 2): the count is of heartbeats the
    /// registrar RECORDED, not of ones handed to it. With the outbox unwritable
    /// — the write fails, so `heartbeat_on_interaction` records no row — a
    /// bound, due sidechain note counts nothing.
    #[test]
    fn a_sidechain_heartbeat_the_registrar_does_not_record_is_not_counted() {
        let dir = tempdir().unwrap();
        let (t, registrar, _outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        sniff_register(&registrar, &csid);

        // A writable outbox: the heartbeat is recorded and counted.
        let t0 = Instant::now();
        t.note_sidechain_activity_at(&csid, 8, t0);
        assert_eq!(t.coverage().sidechain_heartbeats, 1);

        // The outbox becomes unwritable (its path is now a directory), so the
        // next window's heartbeat is attempted but not recorded.
        let outbox_path = dir.path().join("outbox.jsonl");
        std::fs::remove_file(&outbox_path).unwrap();
        std::fs::create_dir(&outbox_path).unwrap();
        let w2 = t0 + TRANSCRIPT_HEARTBEAT_INTERVAL + Duration::from_secs(1);
        assert!(t.is_bound(&csid), "still bound: the heartbeat is due");
        t.note_sidechain_activity_at(&csid, 8, w2);
        assert_eq!(
            t.coverage().sidechain_heartbeats,
            1,
            "a heartbeat no outbox row carries is not counted"
        );
    }

    /// Review fix (runner review r4, finding 1): a sample whose ONLY change is
    /// a recorded sidechain heartbeat moves the periodic coverage summary, so
    /// the INFO `session_transcript_tailer: coverage` line carries it.
    #[test]
    fn a_sidechain_heartbeat_alone_moves_the_coverage_summary() {
        let dir = tempdir().unwrap();
        let (t, registrar, _outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        sniff_register(&registrar, &csid);
        assert!(!t.report_coverage_once(), "nothing has moved yet");

        t.note_sidechain_activity_at(&csid, 8, Instant::now());
        assert_eq!(t.coverage().sidechain_heartbeats, 1);
        assert!(
            t.report_coverage_once(),
            "a sidechain heartbeat alone must be reported"
        );
        assert!(!t.report_coverage_once(), "and only once");
    }

    /// The lines of `logs` containing `needle`. `logs` comes from
    /// [`crate::resource_guard::capture_logs`] (INFO and above, ANSI off, so a
    /// field renders as plain `name=value`), which a bin-crate log assertion
    /// goes through so a parallel subscriber-less test cannot cache `never`
    /// for the call site under test.
    fn lines_with(logs: &str, needle: &str) -> Vec<String> {
        logs.lines()
            .filter(|l| l.contains(needle))
            .map(str::to_string)
            .collect()
    }

    /// Runner review r5, finding 2: a RECORDED sidechain heartbeat writes one
    /// INFO event — at the runner's default level — with the exact message and
    /// the parent's key in the structured field `owner`; a throttled note
    /// writes none.
    #[test]
    fn a_recorded_sidechain_heartbeat_logs_an_info_line_naming_its_owner() {
        let dir = tempdir().unwrap();
        let (t, registrar, _outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        sniff_register(&registrar, &csid);

        let ((), logs) = crate::resource_guard::capture_logs(|| {
            let t0 = Instant::now();
            t.note_sidechain_activity_at(&csid, 8, t0);
            t.note_sidechain_activity_at(&csid, 8, t0 + Duration::from_secs(5));
        });
        let lines = lines_with(
            &logs,
            "session_transcript_tailer: sidechain heartbeat recorded for parent session",
        );
        assert_eq!(lines.len(), 1, "one line per recorded heartbeat: {lines:?}");
        assert!(lines[0].contains(" INFO "), "INFO level: {}", lines[0]);
        assert!(
            lines[0].contains(&format!("owner={csid}")),
            "the parent key is the `owner` field: {}",
            lines[0]
        );
    }

    /// Runner review r5, finding 2: the INFO coverage line carries
    /// `sidechain_heartbeats`.
    #[test]
    fn the_info_coverage_line_carries_sidechain_heartbeats() {
        let dir = tempdir().unwrap();
        let (t, registrar, _outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        sniff_register(&registrar, &csid);
        t.note_sidechain_activity_at(&csid, 8, Instant::now());

        let (reported, logs) = crate::resource_guard::capture_logs(|| t.report_coverage_once());
        assert!(reported);
        let lines = lines_with(&logs, "session_transcript_tailer: coverage");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(" INFO "), "{}", lines[0]);
        assert!(
            lines[0].contains("sidechain_heartbeats=1"),
            "the INFO coverage line carries the count: {}",
            lines[0]
        );
    }

    /// Runner review r5, finding 1: in the blind state (an unbound session and
    /// none tailed) `report_coverage_once` writes only the WARN line, and that
    /// line carries `sidechain_heartbeats` too.
    #[test]
    fn the_blind_warn_coverage_line_carries_sidechain_heartbeats() {
        let dir = tempdir().unwrap();
        let (t, registrar, _outbox) = tailer(dir.path());
        let parent = Uuid::new_v4().to_string();
        sniff_register(&registrar, &parent);
        let t0 = Instant::now();
        t.note_sidechain_activity_at(&parent, 8, t0);
        // One unbound session, none tailed: the blind state.
        let unbound = Uuid::new_v4().to_string();
        assert_eq!(t.admit_at(&unbound, 8, true, t0), Admit::Drop);
        let r = t.coverage();
        assert!(r.sessions_unbound > 0 && r.sessions_tailed == 0, "blind");

        let (reported, logs) = crate::resource_guard::capture_logs(|| t.report_coverage_once());
        assert!(reported);
        let lines = lines_with(&logs, "RUNNING BUT REACHING NO PANE");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(" WARN "), "{}", lines[0]);
        assert!(
            lines[0].contains("sidechain_heartbeats=1"),
            "the blind WARN line carries the count: {}",
            lines[0]
        );
    }

    /// A sidechain note for an UNBOUND parent sends nothing, so counts nothing.
    #[test]
    fn sidechain_heartbeats_does_not_count_an_unbound_parent() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let t0 = Instant::now();
        for i in 0..3u64 {
            t.note_sidechain_activity_at(
                "7e0b5d6a-9b8e-4f2c-a3d1-c1d9f0e7a2b4",
                8,
                t0 + Duration::from_secs(i * 61),
            );
        }
        assert_eq!(all_heartbeats(&outbox), 0);
        assert_eq!(t.coverage().sidechain_heartbeats, 0);
    }

    /// The liveness note carries no content: a sidechain append emits no
    /// transcript chunk under the parent's coord session (nor anywhere, since
    /// the sidechain's own key is unbound), and counts no parent coverage.
    #[test]
    fn a_sidechain_append_emits_no_transcript_bytes_under_the_parent_key() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let coord = sniff_register(&registrar, &csid);
        let (owner, key) = sidechain(dir.path(), &csid, "agent-y");
        let before = heartbeats_for(&outbox, coord);

        let t0 = Instant::now();
        for i in 0..4u64 {
            sidechain_append(&t, &owner, &key, t0 + Duration::from_secs(i));
        }
        assert_eq!(
            heartbeats_for(&outbox, coord) - before,
            1,
            "liveness did land"
        );
        assert!(
            !transcript_chunks(&outbox).contains_key(&coord),
            "no sidechain byte reached the parent's transcript lane"
        );
        assert!(transcript_offsets(&outbox).is_empty());
        let cov = t.lock_coverage();
        assert!(
            !cov.tailed.contains(&csid),
            "the parent was not counted as tailed"
        );
        assert_eq!(cov.appends_emitted, 0);
        assert_eq!(cov.bytes_emitted, 0);
    }

    /// A bound pane's appends land as transcript chunks with the emitter's
    /// monotonic offsets — the end-to-end Phase 2 path, minus the drain.
    #[test]
    fn bound_pane_appends_reach_the_outbox() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        sniff_register(&registrar, &csid);

        t.on_appended_gated(&csid, NO_FILE.as_ref(), 0, "aaaa", false, true);
        t.on_appended_gated(&csid, NO_FILE.as_ref(), 4, "bb", false, true);

        assert_eq!(transcript_offsets(&outbox), vec![0, 4]);
        let r = t.coverage();
        assert_eq!(r.appends_emitted, 2);
        assert_eq!(r.bytes_emitted, 6);
        assert_eq!(r.transcript_sync_permitted, Some(true));
    }

    /// **Restart mid-session** — the Phase 2(a) case. A pane is tailed, the
    /// runner process dies (a new tailer + emitter + registrar over the SAME
    /// outbox dir), the operator re-opens the pane so the sniffer registers it
    /// again — which mints a DIFFERENT coord session id — and tailing resumes.
    /// The offsets must continue past every byte already emitted rather than
    /// restarting at 0.
    #[test]
    fn restart_mid_session_resumes_the_offset_lane() {
        let dir = tempdir().unwrap();
        let csid = Uuid::new_v4().to_string();

        // ── Process 1 ────────────────────────────────────────────────────
        let first_coord_id = {
            let (t, registrar, outbox) = tailer(dir.path());
            let sid = sniff_register(&registrar, &csid);
            t.on_appended_gated(&csid, NO_FILE.as_ref(), 0, "0123456789", false, true);
            assert_eq!(transcript_offsets(&outbox), vec![0]);
            sid
        };

        // ── Process 2: same machine, same outbox, brand-new in-memory state ─
        let (t2, registrar2, outbox2) = tailer(dir.path());
        let second_coord_id = sniff_register(&registrar2, &csid);
        assert_ne!(
            first_coord_id, second_coord_id,
            "the registrar mints a fresh coord session id per process — which is \
             exactly why the lane cannot be keyed on it"
        );
        t2.on_appended_gated(&csid, NO_FILE.as_ref(), 10, "abcde", false, true);

        // The post-restart chunk continues the lane at 10, NOT at 0. At 0 it
        // would collide with the pre-restart chunk under any read that joins
        // the two coord sessions by claude_code_session_id, and coord's
        // ON CONFLICT DO NOTHING would silently drop it.
        //
        // Joined by SESSION rather than compared as a flat list, because the
        // flat comparison was a coin flip per run (observed on
        // qontinui-runner#1583 as `left: [10, 0]`, coord finding `805876ba`).
        // The cause is NOT test-run order and NOT append order:
        // `OutboxWriter::pending` sorts by `(session_id, seq)`
        // (`session/local_store.rs`), so the order between two sessions is
        // decided entirely by comparing their two ids — and both are UUIDv7s
        // from `session::uuid_v7()`, which uses `uuid::NoContext`
        // (`usable_bits() == 0`), so two minted in the SAME MILLISECOND differ
        // only in 74 RANDOM low bits. The registrar mints one per
        // process and this test runs both within a millisecond on a fast
        // filesystem, so which id sorts first is random per run. Running the
        // test alone therefore neither reproduces the failure nor proves a
        // fix.
        //
        // Joining by session is also STRICTER than sorting: it pins that the
        // post-restart chunk is the one at 10, which is the property the
        // test's name claims. A sorted `vec![0, 10]` would still pass if the
        // two offsets had swapped owners.
        let by_session = transcript_chunks(&outbox2);
        assert_eq!(
            by_session.get(&first_coord_id).map(Vec::as_slice),
            Some(&[0][..])
        );
        assert_eq!(
            by_session.get(&second_coord_id).map(Vec::as_slice),
            Some(&[10][..]),
            "offset lane survives the restart"
        );
        assert_eq!(t2.coverage().appends_emitted, 1);
    }

    // ── Phase 4.4: POST /sessions/transcript-bind ────────────────────────

    /// A Claude Code JSONL at `<dir>/cfg/projects/proj/<csid>.jsonl`, the
    /// layout `locate_session_jsonl` searches.
    fn jsonl(dir: &std::path::Path, csid: &str, body: &str) -> PathBuf {
        let p = dir.join("cfg").join("projects").join("proj");
        std::fs::create_dir_all(&p).unwrap();
        let f = p.join(format!("{csid}.jsonl"));
        std::fs::write(&f, body).unwrap();
        f
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    /// `bind_and_replay` with Gate 1 on, retried across the process-global
    /// registration kill switch the coord_register suite toggles (the same
    /// reason `sniff_register` retries).
    fn bind(t: &SessionTranscriptTailer, csid: &str, path: &Path) -> BindOutcome {
        bind_in(t, csid, path, None)
    }

    /// [`bind`], with the new coord session in `tenant`.
    fn bind_in(
        t: &SessionTranscriptTailer,
        csid: &str,
        path: &Path,
        tenant: Option<Uuid>,
    ) -> BindOutcome {
        for _ in 0..200 {
            let req = BindRequest {
                tenant,
                ..BindRequest::default()
            };
            match t.bind_and_replay(csid, path, req, &|| true) {
                Ok(o) => return o,
                Err(BindRefusal::RegistrationDisabled) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("bind refused: {e:?}"),
            }
        }
        panic!("registration stayed disabled")
    }

    /// Every transcript chunk queued for `coord`, in the outbox's own (seq)
    /// order, as `(chunk_offset, decoded text)`.
    fn chunks_for(outbox: &OutboxWriter, coord: Uuid) -> Vec<(i64, String)> {
        use base64::Engine as _;
        outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| {
                r.event_kind == SessionEventKind::OutputChunk.as_str() && r.session_id == coord
            })
            .map(|r| {
                let b = base64::engine::general_purpose::STANDARD
                    .decode(r.payload["payload_b64"].as_str().unwrap())
                    .unwrap();
                (
                    r.payload["chunk_offset"].as_i64().unwrap(),
                    String::from_utf8(b).unwrap(),
                )
            })
            .collect()
    }

    /// The transcript as the outbox will deliver it: chunks concatenated in
    /// QUEUE order, with the offset lane asserted contiguous and ascending in
    /// that same order — so a reordered or duplicated range fails here.
    fn delivered(outbox: &OutboxWriter, coord: Uuid) -> String {
        let mut next = None;
        let mut out = String::new();
        for (offset, text) in chunks_for(outbox, coord) {
            if let Some(n) = next {
                assert_eq!(offset, n, "offset lane out of order or gapped");
            }
            next = Some(offset + text.len() as i64);
            out.push_str(&text);
        }
        out
    }

    /// The replayed prefix goes through the emitter's redaction: a secret in
    /// the pre-bind part of the JSONL never reaches the outbox file.
    #[test]
    fn replayed_prefix_is_redacted() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let path = jsonl(
            dir.path(),
            &csid,
            "{\"type\":\"user\",\"text\":\"API_KEY=sk-oops-planted password: hunter2\"}\n",
        );

        let o = bind(&t, &csid, &path);
        assert!(!o.already_bound);
        assert!(o.replayed_chunks >= 1 && o.replayed_bytes > 0);

        let text = delivered(&outbox, o.coord_session_id);
        assert!(
            text.contains("\"type\":\"user\""),
            "the prefix was replayed: {text}"
        );
        assert!(!text.contains("sk-oops-planted"), "got: {text}");
        assert!(!text.contains("hunter2"), "got: {text}");
        let raw = std::fs::read_to_string(dir.path().join("outbox.jsonl")).unwrap();
        assert!(
            !raw.contains("sk-oops-planted"),
            "secret reached the outbox file"
        );
    }

    /// Bind, then the watcher's next batch: each file byte reaches the outbox
    /// exactly once and in file order. The watcher's batch deliberately
    /// OVERLAPS the replayed prefix (its cursor sat inside it — it read those
    /// lines while the session was unbound), which is the race the file mark
    /// exists for.
    #[test]
    fn bind_then_append_yields_each_byte_once_in_order() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (l1, l2, l3) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, &format!("{l1}{l2}"));

        // Pre-bind: the watcher read l1 and dropped it (unbound).
        t.on_appended_gated(&csid, &path, 0, l1, false, true);
        assert!(transcript_offsets(&outbox).is_empty());

        let o = bind(&t, &csid, &path);
        assert_eq!(o.replayed_bytes, (l1.len() + l2.len()) as u64);

        // The writer appends l3; the watcher's cursor was after l1, so its
        // batch is l2 + l3 starting at l1.len().
        append(&path, l3);
        t.on_appended_gated(
            &csid,
            &path,
            l1.len() as u64,
            &format!("{l2}{l3}"),
            false,
            true,
        );
        // A re-delivery of an old batch is inert.
        t.on_appended_gated(&csid, &path, 0, l1, false, true);

        assert_eq!(
            delivered(&outbox, o.coord_session_id),
            std::fs::read_to_string(&path).unwrap()
        );
    }

    /// The same property under a REAL race: a writer thread appends lines and
    /// plays the watcher (cursor-based batches) while the main thread binds
    /// mid-stream. Whatever the interleaving, the delivered transcript is the
    /// file, once, in order — which holds only because the replay and the
    /// live path share the per-session lock and the mark.
    #[test]
    fn concurrent_bind_and_tail_never_duplicate_or_reorder() {
        for round in 0..25 {
            let dir = tempdir().unwrap();
            let (t, _registrar, outbox) = tailer(dir.path());
            let csid = Uuid::new_v4().to_string();
            let path = jsonl(dir.path(), &csid, "");

            let writer = {
                let (t, csid, path) = (t.clone(), csid.clone(), path.clone());
                std::thread::spawn(move || {
                    let mut cursor = 0u64;
                    for i in 0..200 {
                        let line = format!("{{\"round\":{round},\"i\":{i}}}\n");
                        append(&path, &line);
                        t.on_appended_gated(&csid, &path, cursor, &line, false, true);
                        cursor += line.len() as u64;
                    }
                })
            };
            std::thread::sleep(Duration::from_micros(200 * (round % 5)));
            let o = bind(&t, &csid, &path);
            writer.join().unwrap();

            assert_eq!(
                delivered(&outbox, o.coord_session_id),
                std::fs::read_to_string(&path).unwrap(),
                "round {round}"
            );
        }
    }

    /// Re-bind replays nothing: in the same process (already bound) AND after
    /// a restart (fresh registrar, same durable marks).
    #[test]
    fn rebind_replays_nothing() {
        let dir = tempdir().unwrap();
        let csid = Uuid::new_v4().to_string();
        let path = jsonl(dir.path(), &csid, "{\"n\":1}\n{\"n\":2}\n");
        {
            let (t, _registrar, outbox) = tailer(dir.path());
            let first = bind(&t, &csid, &path);
            assert!(first.replayed_bytes > 0);
            let rows = transcript_offsets(&outbox).len();

            let again = bind(&t, &csid, &path);
            assert!(again.already_bound);
            assert_eq!(again.coord_session_id, first.coord_session_id);
            assert_eq!((again.replayed_bytes, again.replayed_chunks), (0, 0));
            assert_eq!(transcript_offsets(&outbox).len(), rows);
        }
        // Restart: the index is empty again, the marks are not.
        let (t2, _registrar2, outbox2) = tailer(dir.path());
        let rows = transcript_offsets(&outbox2).len();
        let after_restart = bind(&t2, &csid, &path);
        assert!(!after_restart.already_bound, "a fresh process binds anew");
        assert_eq!(
            after_restart.replayed_bytes, 0,
            "but replays nothing already sent"
        );
        assert_eq!(transcript_offsets(&outbox2).len(), rows);

        // Bytes appended while no process carried them ARE replayed.
        append(&path, "{\"n\":3}\n");
        let (t3, _r3, _o3) = tailer(dir.path());
        assert_eq!(bind(&t3, &csid, &path).replayed_bytes, 8);
    }

    /// Gate 1 off: the bind refuses before anything — no binding, no
    /// `Started` row, no chunk.
    #[test]
    fn disabled_toggle_writes_nothing() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let path = jsonl(dir.path(), &csid, "{\"n\":1}\n");

        assert_eq!(
            t.bind_and_replay(&csid, &path, BindRequest::default(), &|| false),
            Err(BindRefusal::SyncDisabled)
        );
        assert!(
            registrar.session_id_for(&csid).is_none(),
            "no binding written"
        );
        assert!(
            outbox.pending().unwrap().is_empty(),
            "no outbox row of any kind"
        );
    }

    /// A supplied coord session id is ADOPTED: the index points at it and no
    /// `Started` row is minted beside the row that already exists.
    #[test]
    fn supplied_coord_session_id_is_adopted_without_a_started_row() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let existing = Uuid::new_v4();
        let path = jsonl(dir.path(), &csid, "{\"n\":1}\n");

        let o = (0..200)
            .find_map(|_| {
                match t.bind_and_replay(
                    &csid,
                    &path,
                    BindRequest {
                        adopt: Some(existing),
                        tenant: None,
                        ..BindRequest::default()
                    },
                    &|| true,
                ) {
                    Ok(o) => Some(o),
                    Err(BindRefusal::RegistrationDisabled) => {
                        std::thread::sleep(Duration::from_millis(10));
                        None
                    }
                    Err(e) => panic!("{e:?}"),
                }
            })
            .expect("bind");
        assert_eq!(o.coord_session_id, existing);
        assert!(o.adopted);
        assert_eq!(registrar.session_id_for(&csid), Some(existing));
        let started = outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Started.as_str())
            .count();
        assert_eq!(started, 0);
        assert_eq!(delivered(&outbox, existing), "{\"n\":1}\n");
    }

    /// Adopting a coord session another key already holds is refused, and
    /// the holder's mapping is untouched.
    #[test]
    fn adopting_an_already_mapped_coord_session_is_refused() {
        let dir = tempdir().unwrap();
        let (t, registrar, _outbox) = tailer(dir.path());
        let (a, b) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
        let pa = jsonl(dir.path(), &a, "{\"n\":1}\n");
        let pb = jsonl(dir.path(), &b, "{\"n\":2}\n");
        let held = bind(&t, &a, &pa).coord_session_id;

        let refused = (0..200)
            .find_map(|_| {
                match t.bind_and_replay(
                    &b,
                    &pb,
                    BindRequest {
                        adopt: Some(held),
                        tenant: None,
                        ..BindRequest::default()
                    },
                    &|| true,
                ) {
                    Err(BindRefusal::RegistrationDisabled) => {
                        std::thread::sleep(Duration::from_millis(10));
                        None
                    }
                    other => Some(other),
                }
            })
            .expect("a verdict");
        assert_eq!(refused, Err(BindRefusal::CoordSessionInUse));
        assert_eq!(registrar.session_id_for(&a), Some(held));
        assert_eq!(registrar.session_id_for(&b), None);
    }

    /// A session bound by the SNIFFER while its file already held content (a
    /// resumed pane: the watcher's tail started at EOF). The live path emits
    /// NOTHING below the batch it first meets — no upgrade backfill. The
    /// explicit bind then sends exactly the unsent prefix, once, before live
    /// tailing continues; a re-bind sends nothing.
    #[test]
    fn first_seen_pane_live_path_sends_no_prefix_and_bind_sends_it_once() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (l1, l2, l3, l4) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n", "{\"n\":4}\n");
        let path = jsonl(dir.path(), &csid, &format!("{l1}{l2}"));
        let coord = sniff_register(&registrar, &csid);
        let floor = (l1.len() + l2.len()) as u64;

        append(&path, l3);
        t.on_appended_gated(&csid, &path, floor, l3, false, true);
        assert_eq!(
            delivered(&outbox, coord),
            l3,
            "the live path sends nothing below the first batch it meets"
        );

        let o = bind(&t, &csid, &path);
        assert!(o.already_bound);
        assert_eq!(
            o.coord_session_id, coord,
            "no second row for a mapped session"
        );
        assert_eq!(o.replayed_bytes, floor, "exactly the unsent prefix");
        assert_eq!(delivered(&outbox, coord), format!("{l3}{l1}{l2}"));

        // Live continues from the mark: no duplicate of l3, nothing reordered.
        append(&path, l4);
        t.on_appended_gated(&csid, &path, floor + l3.len() as u64, l4, false, true);
        assert_eq!(delivered(&outbox, coord), format!("{l3}{l1}{l2}{l4}"));

        let again = bind(&t, &csid, &path);
        assert_eq!((again.replayed_bytes, again.replayed_chunks), (0, 0));
        assert_eq!(delivered(&outbox, coord), format!("{l3}{l1}{l2}{l4}"));
        // A restart (fresh index, same durable marks): the cleared floor is
        // still cleared, so the prefix is not sent again.
        let (t2, _r2, _o2) = tailer(dir.path());
        let after_restart = bind(&t2, &csid, &path);
        assert_eq!(after_restart.replayed_bytes, 0);
    }

    /// H1: the tail starts INSIDE a line (the file ended in an unterminated
    /// fragment). The live path aligns to the next line boundary and sends
    /// nothing below it; a later bind sends `[0, aligned floor)` — the
    /// straddling line whole — exactly once.
    #[test]
    fn a_mid_line_first_batch_sends_nothing_below_it_and_bind_sends_the_line_whole() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let l1 = "{\"n\":1}\n";
        let (head, rest) = ("{\"n\":2,", "\"x\":1}\n");
        let l3 = "{\"n\":3}\n";
        let path = jsonl(dir.path(), &csid, &format!("{l1}{head}"));
        let coord = sniff_register(&registrar, &csid);
        let tail_start = (l1.len() + head.len()) as u64;

        append(&path, &format!("{rest}{l3}"));
        t.on_appended_gated(
            &csid,
            &path,
            tail_start,
            &format!("{rest}{l3}"),
            false,
            true,
        );
        assert_eq!(
            delivered(&outbox, coord),
            l3,
            "nothing below the aligned batch"
        );

        let o = bind(&t, &csid, &path);
        assert_eq!(
            o.replayed_bytes,
            (l1.len() + head.len() + rest.len()) as u64
        );
        assert_eq!(delivered(&outbox, coord), format!("{l3}{l1}{head}{rest}"));
        assert_eq!(bind(&t, &csid, &path).replayed_bytes, 0);
    }

    /// Fail closed: a first-seen mid-file batch whose line boundary cannot be
    /// read (the file is unreadable — here, absent) is held, and NO mark is
    /// created, so the next batch decides again.
    #[test]
    fn a_first_seen_batch_with_an_unreadable_boundary_is_held_without_a_mark() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        sniff_register(&registrar, &csid);
        let missing: &Path = NO_FILE.as_ref();

        t.on_appended_gated(&csid, missing, 16, "{\"n\":3}\n", false, true);

        assert!(transcript_offsets(&outbox).is_empty(), "batch held");
        assert!(
            t.marks.get(&t.mark_key(&csid, missing)).is_none(),
            "no mark created"
        );
        let cov = t.coverage();
        assert_eq!(cov.held_batches, 1);
        assert_eq!(
            (cov.appends_emitted, cov.bytes_emitted),
            (0, 0),
            "held is not emitted"
        );
    }

    /// A JSONL rewritten while sync is off: the withheld (rewritten) content
    /// is never sent after sync returns — the mark re-anchors on the new
    /// content instead of resetting to 0.
    #[test]
    fn a_rewrite_while_sync_is_off_is_never_sent_after_sync_returns() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let l1 = "{\"v\":\"a1\"}\n";
        let path = jsonl(dir.path(), &csid, l1);
        let coord = bind(&t, &csid, &path).coord_session_id;

        // Sync off: the file is rewritten (new first line, longer), and the
        // watcher delivers its truncated re-read.
        let b = "{\"v\":\"b1-rewritten\"}\n{\"v\":\"b2\"}\n";
        std::fs::write(&path, b).unwrap();
        t.on_appended_gated(&csid, &path, 0, b, true, false);

        // Sync on again.
        let b3 = "{\"v\":\"b3\"}\n";
        append(&path, b3);
        t.on_appended_gated(&csid, &path, b.len() as u64, b3, false, true);

        assert_eq!(delivered(&outbox, coord), format!("{l1}{b3}"));
    }

    /// A sync-off batch arriving above an open gap: consent wins — the mark
    /// moves past both, the gap is counted as a hole, and neither is sent.
    #[test]
    fn a_sync_off_batch_above_a_gap_skips_the_gap_as_a_hole() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (l1, l2, l3, l4) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n", "{\"n\":4}\n");
        let path = jsonl(dir.path(), &csid, l1);
        let coord = bind(&t, &csid, &path).coord_session_id;
        assert_eq!(t.coverage().transcript_holes, 0);

        append(&path, &format!("{l2}{l3}"));
        // l2's batch never arrived (the gap); l3 arrives while sync is off.
        t.on_appended_gated(&csid, &path, (l1.len() + l2.len()) as u64, l3, false, false);
        assert_eq!(t.coverage().transcript_holes, 1);

        append(&path, l4);
        let at = (l1.len() + l2.len() + l3.len()) as u64;
        t.on_appended_gated(&csid, &path, at, l4, false, true);
        assert_eq!(delivered(&outbox, coord), format!("{l1}{l4}"));
    }

    /// M-b: a batch appended while Gate 1 is OFF never reaches the outbox,
    /// even though the gap fill would otherwise carry it once sync is back on.
    #[test]
    fn a_batch_written_while_sync_was_off_is_never_sent() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (l1, l2, l3) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, l1);
        let coord = bind(&t, &csid, &path).coord_session_id;

        append(&path, l2);
        t.on_appended_gated(&csid, &path, l1.len() as u64, l2, false, false);
        append(&path, l3);
        t.on_appended_gated(&csid, &path, (l1.len() + l2.len()) as u64, l3, false, true);

        assert_eq!(delivered(&outbox, coord), format!("{l1}{l3}"));
    }

    /// M-c: a bind sends only the most recent `prefix_cap` bytes of the unsent
    /// prefix, from a line boundary, and reports what it skipped and where the
    /// ordering break sits.
    #[test]
    fn the_prefix_replay_is_capped_to_its_most_recent_bytes() {
        let dir = tempdir().unwrap();
        let (mut t, registrar, outbox) = tailer(dir.path());
        Arc::get_mut(&mut t).unwrap().prefix_cap = 20;
        let csid = Uuid::new_v4().to_string();
        let lines: Vec<String> = (1..=6).map(|n| format!("{{\"n\":{n}}}\n")).collect();
        assert!(lines.iter().all(|l| l.len() == 8));
        let path = jsonl(dir.path(), &csid, &lines[..5].concat());
        let coord = sniff_register(&registrar, &csid);

        append(&path, &lines[5]);
        t.on_appended_gated(&csid, &path, 40, &lines[5], false, true);
        let lane_before_prefix = t.emitter.offsets().next_offset(&csid);

        let o = bind(&t, &csid, &path);
        // cap 20 of a 40-byte prefix -> raw start 20 -> next line start 24.
        assert_eq!(o.prefix_truncated_bytes, 24);
        assert_eq!(o.replayed_bytes, 16);
        assert_eq!(o.prefix_after_chunk_offset, Some(lane_before_prefix));
        assert_eq!(
            delivered(&outbox, coord),
            format!("{}{}{}", lines[5], lines[3], lines[4])
        );
        assert_eq!(bind(&t, &csid, &path).replayed_bytes, 0);
    }

    /// A gap ABOVE an existing mark — a batch of an already-tracked session
    /// that never reached the emitter — is still filled from the file, in
    /// file order.
    #[test]
    fn a_gap_above_an_existing_mark_is_filled_in_order() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (l1, l2, l3) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, l1);
        let coord = bind(&t, &csid, &path).coord_session_id;

        append(&path, l2);
        append(&path, l3);
        // Only l3's batch arrives (l2's was deferred and lost to a restart).
        t.on_appended_gated(&csid, &path, (l1.len() + l2.len()) as u64, l3, false, true);
        assert_eq!(delivered(&outbox, coord), format!("{l1}{l2}{l3}"));
    }

    /// A rewritten transcript (different first line) resets the mark; the
    /// replay that notices it re-sends the NEW content once, and the watcher's
    /// later `truncated` batch of the same content does not send it again.
    #[test]
    fn rewrite_is_detected_and_not_double_emitted() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let a = "{\"v\":\"a1\"}\n{\"v\":\"a2\"}\n";
        let path = jsonl(dir.path(), &csid, a);
        let coord = bind(&t, &csid, &path).coord_session_id;

        // Rewritten LONGER, so no shrink is visible — only the fingerprint
        // tells the old mark does not describe this file.
        let c = "{\"v\":\"c1-longer-line\"}\n{\"v\":\"c2\"}\n";
        std::fs::write(&path, c).unwrap();
        let again = bind(&t, &csid, &path);
        assert_eq!(again.replayed_bytes, c.len() as u64);
        // The watcher now reports the truncation it saw, with the same bytes.
        t.on_appended_gated(&csid, &path, 0, c, true, true);

        assert_eq!(delivered(&outbox, coord), format!("{a}{c}"));
    }

    /// Under contention the non-blocking path does NOTHING (so the async
    /// watcher never waits on a replay), and the blocking path then carries
    /// the batch — nothing is lost.
    #[test]
    fn contended_batch_is_deferred_not_dropped() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let l1 = "{\"n\":1}\n";
        let path = jsonl(dir.path(), &csid, "");
        let coord = bind(&t, &csid, &path).coord_session_id;

        append(&path, l1);
        let lock = t.session_lock(&csid);
        {
            let _held = lock.lock().unwrap();
            assert!(!t.try_emit_batch(&csid, &path, 0, l1, false));
        }
        assert!(transcript_offsets(&outbox).is_empty());
        t.emit_batch(&csid, &path, 0, l1, false);
        assert_eq!(delivered(&outbox, coord), l1);
        // Uncontended and exactly at the mark: the fast path takes it.
        let l2 = "{\"n\":2}\n";
        append(&path, l2);
        assert!(t.try_emit_batch(&csid, &path, l1.len() as u64, l2, false));
        assert_eq!(delivered(&outbox, coord), format!("{l1}{l2}"));
    }

    fn emit_of(path: &Path, file_start: usize, text: &str) -> WatcherBatch {
        WatcherBatch::emit(path, file_start as u64, text, false)
    }

    /// Wait until `done` holds; `false` after 30 s.
    async fn eventually(mut done: impl FnMut() -> bool) -> bool {
        for _ in 0..3000 {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// More sessions write than there are writers, and no write ends. The pool has
    /// ONE thread more than there are writers, so unrelated work runs only if the
    /// writes keep to their number. Fault: a write that goes to the pool without a
    /// permit, as before. The sessions' tails are never held up
    /// (`hand_batch` does not wait), and once the writes run, every session has
    /// its bytes once and in order.
    #[test]
    fn transcript_writes_take_a_few_pool_threads_however_many_sessions_write() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let (l1, l2, l3) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let sessions: Vec<_> = (0..2 * TRANSCRIPT_WRITERS + 1)
            .map(|_| {
                let csid = Uuid::new_v4().to_string();
                let path = jsonl(dir.path(), &csid, "");
                let coord = bind(&t, &csid, &path).coord_session_id;
                (csid, path, coord)
            })
            .collect();
        let pool = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(TRANSCRIPT_WRITERS + 1)
            .build()
            .unwrap();
        pool.block_on(async {
            let stuck = t.emitter.offsets().hold();
            for (csid, path, _) in &sessions {
                for (start, line) in [(0, l1), (l1.len(), l2), (l1.len() + l2.len(), l3)] {
                    append(path, line);
                    t.hand_batch(csid, emit_of(path, start, line));
                }
            }
            // A bind, whose replay needs the same log.
            let (csid, path, _) = &sessions[0];
            let (csid, path) = (csid.clone(), path.clone());
            let bound = {
                let t = t.clone();
                tokio::spawn(async move {
                    t.on_writer(move |t| {
                        t.bind_and_replay(&csid, &path, BindRequest::default(), &|| true)
                            .is_ok()
                    })
                    .await
                })
            };
            let all_busy = eventually(|| t.writers.available_permits() == 0).await;
            let unrelated =
                tokio::time::timeout(Duration::from_secs(30), tokio::task::spawn_blocking(|| ()))
                    .await
                    .is_ok();
            // Before any assertion: a failure must not leave the threads stuck.
            drop(stuck);
            assert!(unrelated, "the writes took every thread of the pool");
            assert!(all_busy, "no write reached the pool");
            assert!(
                eventually(|| t.nothing_waits()).await,
                "a batch still waits"
            );
            assert!(bound.await.unwrap().unwrap(), "the bind ran");
        });
        for (_, _, coord) in &sessions {
            assert_eq!(delivered(&outbox, *coord), format!("{l1}{l2}{l3}"));
        }
    }

    /// A batch whose consent was withheld waits for a writer when a bind comes
    /// with sync on again. The bind sends none of it. Fault: a bind that leaves
    /// the waiting batches alone, and so replays the file from the old mark.
    #[tokio::test]
    async fn a_bind_never_sends_a_withheld_batch_that_still_waits() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (sent, private, later) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, sent);
        let coord = bind(&t, &csid, &path).coord_session_id;
        assert_eq!(delivered(&outbox, coord), sent);

        let others = t
            .writers
            .acquire_many(TRANSCRIPT_WRITERS as u32)
            .await
            .unwrap();
        append(&path, private);
        t.hand_batch(
            &csid,
            WatcherBatch::withhold(&csid, &path, sent.len() as u64, private.len()),
        );
        append(&path, later);
        t.hand_batch(&csid, emit_of(&path, sent.len() + private.len(), later));
        bind(&t, &csid, &path);
        assert_eq!(delivered(&outbox, coord), format!("{sent}{later}"));
        drop(others);
        assert!(eventually(|| t.nothing_waits()).await);
        assert_eq!(delivered(&outbox, coord), format!("{sent}{later}"));
    }

    /// The watcher finds a batch to be withheld while a bind replays the same
    /// part of the file. Fault: a replay that looks at the waiting batches only
    /// before it starts.
    #[tokio::test]
    async fn a_replay_stops_at_a_batch_that_is_withheld_while_it_runs() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (sent, more, private) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, sent);
        let coord = bind(&t, &csid, &path).coord_session_id;
        append(&path, more);
        append(&path, private);

        let at = (sent.len() + more.len()) as u64;
        let batch = WatcherBatch::withhold(&csid, &path, at, private.len());
        t.on_probe("replay", {
            let (t, csid) = (t.clone(), csid.clone());
            move || t.hand_batch(&csid, batch)
        });
        let replay = bind(&t, &csid, &path);
        assert_eq!(delivered(&outbox, coord), format!("{sent}{more}"));
        assert_eq!(replay.replay_stopped_at, Some(at));

        assert!(eventually(|| t.nothing_waits()).await);
        let later = "{\"n\":4}\n";
        append(&path, later);
        bind(&t, &csid, &path);
        assert_eq!(delivered(&outbox, coord), format!("{sent}{more}{later}"));
    }

    /// Sync is turned off while a bind replays. Fault: the gate asked only before
    /// the replay.
    #[test]
    fn a_replay_stops_when_sync_is_turned_off() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let sent = "{\"n\":1}\n";
        let path = jsonl(dir.path(), &csid, sent);
        let coord = bind(&t, &csid, &path).coord_session_id;
        append(&path, "{\"n\":2}\n");

        let open = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let asked = open.clone();
        t.on_probe("replay", move || {
            open.store(false, std::sync::atomic::Ordering::SeqCst)
        });
        let replay = t
            .bind_and_replay(&csid, &path, BindRequest::default(), &|| {
                asked.load(std::sync::atomic::Ordering::SeqCst)
            })
            .unwrap();
        assert_eq!(replay.replay_stopped_at, Some(sent.len() as u64));
        assert_eq!(delivered(&outbox, coord), sent);
    }

    /// A write panics, and behind it waits a withheld batch. It is applied all the
    /// same, so the next batch's gap fill does not send it. Fault: the whole list
    /// taken before its first batch is written.
    #[tokio::test]
    async fn a_panic_between_waiting_batches_loses_no_withheld_one() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (sent, lost, private) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, sent);
        let coord = bind(&t, &csid, &path).coord_session_id;

        let held = t.hold_writers();
        append(&path, lost);
        t.hand_batch(&csid, emit_of(&path, sent.len(), lost));
        append(&path, private);
        let at = (sent.len() + lost.len()) as u64;
        t.hand_batch(
            &csid,
            WatcherBatch::withhold(&csid, &path, at, private.len()),
        );
        t.on_probe("batch", || panic!("the write of the first batch (test)"));
        drop(held);
        assert!(eventually(|| t.nothing_waits()).await);

        let later = "{\"n\":4}\n";
        append(&path, later);
        t.hand_batch(&csid, emit_of(&path, at as usize + private.len(), later));
        assert!(eventually(|| t.nothing_waits()).await);
        let got = delivered(&outbox, coord);
        assert!(!got.contains(private), "{got}");
        assert!(got.ends_with(later), "{got}");
    }

    /// Two tails hand over batches of one key at the same moment, and neither can
    /// be written. Both wait. Fault: the second one starts a list of its own in
    /// place of the first one's, which held a withheld batch.
    #[tokio::test]
    async fn two_tails_of_one_key_lose_no_waiting_batch() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (sent, private, later) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, sent);
        let coord = bind(&t, &csid, &path).coord_session_id;
        append(&path, private);
        append(&path, later);

        let held = t.hold_writers();
        let other = WatcherBatch::withhold(&csid, &path, sent.len() as u64, private.len());
        t.on_probe("handing", {
            let (t, csid) = (t.clone(), csid.clone());
            move || t.hand_batch(&csid, other)
        });
        t.hand_batch(&csid, emit_of(&path, sent.len() + private.len(), later));
        drop(held);
        assert!(eventually(|| t.nothing_waits()).await);
        assert_eq!(delivered(&outbox, coord), format!("{sent}{later}"));
    }

    /// What the record of `t` holds for the next start.
    fn recorded(t: &SessionTranscriptTailer) -> Found {
        WithheldFile::open(t.emitter.withheld_file_path()).1
    }

    /// The runner ends while a withheld batch waits. The next one, with sync on
    /// again, sends what came later and not that batch. Faults: the batch not
    /// recorded when it has to wait; the record not applied at the start.
    #[tokio::test]
    async fn a_restart_remembers_a_withheld_batch_that_waited() {
        let dir = tempdir().unwrap();
        let (t, _registrar, _outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (sent, private, later) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, sent);
        bind(&t, &csid, &path);
        assert_eq!(recorded(&t), Found::Ranges(vec![]));

        // Until the end: this runner never writes the mark.
        let _held = t.hold_writers();
        append(&path, private);
        t.hand_batch(
            &csid,
            WatcherBatch::withhold(&csid, &path, sent.len() as u64, private.len()),
        );
        assert!(
            eventually(|| matches!(recorded(&t), Found::Ranges(r) if r.len() == 1)).await,
            "the waiting range is recorded"
        );

        let (t2, _registrar, outbox) = tailer(dir.path());
        append(&path, later);
        let coord = bind(&t2, &csid, &path).coord_session_id;
        assert_eq!(delivered(&outbox, coord), later);
        assert_eq!(
            recorded(&t2),
            Found::Ranges(vec![]),
            "the mark has it, so the record does not keep it"
        );
    }

    /// The same when the range cannot be recorded. The next start does not know
    /// what was withheld, and sends nothing that was not sent before it. Fault: a
    /// record that is missing read as "nothing was withheld".
    #[tokio::test]
    async fn a_restart_holds_back_what_it_has_no_record_of() {
        let dir = tempdir().unwrap();
        let (t, _registrar, _outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (sent, private, later) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, sent);
        bind(&t, &csid, &path);

        let _held = t.hold_writers();
        let blocker = t.emitter.withheld_file_path().with_extension("json.new");
        std::fs::create_dir(&blocker).unwrap();
        append(&path, private);
        t.hand_batch(
            &csid,
            WatcherBatch::withhold(&csid, &path, sent.len() as u64, private.len()),
        );
        assert!(eventually(|| recorded(&t) == Found::Missing).await);
        std::fs::remove_dir(&blocker).unwrap();

        let (t2, _registrar, outbox) = tailer(dir.path());
        append(&path, later);
        let coord = bind(&t2, &csid, &path).coord_session_id;
        assert_eq!(delivered(&outbox, coord), later);
        assert_eq!(t2.coverage().transcript_holes, 1, "and says so");
    }

    /// A session closes while its last batch waits, and is resumed: the batch goes
    /// to the coord session it was written in, under that one's tenant, and what
    /// comes after it to the new one. Neither counts as sent before it is queued.
    /// Faults: the coord session looked up when the batch's turn comes (nothing is
    /// sent, or it lands in the wrong one); an append counted when it is admitted.
    #[tokio::test]
    async fn a_batch_that_waits_while_its_session_closes_is_still_sent() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (last, resumed) = ("{\"n\":1}\n", "{\"n\":2}\n");
        let path = jsonl(dir.path(), &csid, "");
        let tenant = Uuid::new_v4();
        let old = bind_in(&t, &csid, &path, Some(tenant)).coord_session_id;

        let held = t.hold_writers();
        append(&path, last);
        assert_eq!(t.admit(&csid, last.len(), true), Admit::Emit);
        t.hand_batch(&csid, emit_of(&path, 0, last));
        registrar.close_session(&csid);
        let new = sniff_register(&registrar, &csid);
        assert_ne!(old, new);
        append(&path, resumed);
        t.hand_batch(&csid, emit_of(&path, last.len(), resumed));
        assert_eq!(t.coverage().appends_emitted, 0, "nothing is queued yet");
        drop(held);
        assert!(eventually(|| t.nothing_waits()).await);

        assert_eq!(delivered(&outbox, old), last);
        assert_eq!(delivered(&outbox, new), resumed);
        let chunk = outbox
            .pending()
            .unwrap()
            .into_iter()
            .find(|r| r.session_id == old && r.event_kind == SessionEventKind::OutputChunk.as_str())
            .unwrap();
        assert_eq!(chunk.payload["tenant_id"], serde_json::json!(tenant));
        let sent = t.coverage();
        assert_eq!((sent.appends_emitted, sent.bytes_emitted), (2, 16));
    }

    /// The first start of a build that keeps the record finds none, which says
    /// nothing was withheld: unsent text is sent. Fault: held back there as well.
    #[test]
    fn a_first_start_without_a_record_sends_what_is_unsent() {
        let dir = tempdir().unwrap();
        let (t, _registrar, _outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (sent, unsent) = ("{\"n\":1}\n", "{\"n\":2}\n");
        let path = jsonl(dir.path(), &csid, sent);
        bind(&t, &csid, &path);
        append(&path, unsent);
        // As the build before left it: marks, and no trace of a record.
        let (marks, record) = (
            t.emitter.file_mark_log_path(),
            t.emitter.withheld_file_path(),
        );
        drop(t);
        std::fs::remove_file(record).unwrap();
        let log = std::fs::read_to_string(&marks).unwrap();
        let (key, rest): (Vec<_>, Vec<_>) =
            log.lines().partition(|l| l.contains(WITHHELD_FILE_KEY));
        assert_eq!(key.len(), 1);
        std::fs::write(&marks, rest.join("\n") + "\n").unwrap();

        let (t2, _registrar, outbox) = tailer(dir.path());
        let coord = bind(&t2, &csid, &path).coord_session_id;
        assert_eq!(delivered(&outbox, coord), unsent);
        assert_eq!(t2.coverage().transcript_holes, 0);
    }

    /// The very first record could not be written, and neither could the one of a
    /// batch withheld later. The next start holds that batch back. Fault: the key
    /// set only once a record was written, so that this reads as a first start.
    #[tokio::test]
    async fn a_first_record_that_fails_is_not_read_as_nothing_withheld() {
        let dir = tempdir().unwrap();
        // Where the emitter of `tailer` keeps it.
        let record = {
            let elsewhere = tempdir().unwrap();
            let (t, _registrar, _outbox) = tailer(elsewhere.path());
            let name = t.emitter.withheld_file_path();
            dir.path().join(name.file_name().unwrap())
        };
        let blocker = record.with_extension("json.new");
        std::fs::create_dir(&blocker).unwrap();
        let (t, _registrar, _outbox) = tailer(dir.path());
        assert_eq!(t.emitter.withheld_file_path(), record);
        let csid = Uuid::new_v4().to_string();
        let (sent, private, later) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, sent);
        bind(&t, &csid, &path);
        let _held = t.hold_writers();
        append(&path, private);
        t.hand_batch(
            &csid,
            WatcherBatch::withhold(&csid, &path, sent.len() as u64, private.len()),
        );
        assert_eq!(recorded(&t), Found::Missing);

        let (t2, _registrar, outbox) = tailer(dir.path());
        append(&path, later);
        let coord = bind(&t2, &csid, &path).coord_session_id;
        assert_eq!(delivered(&outbox, coord), later);
    }

    /// A withheld batch that comes while others wait is recorded too. Fault:
    /// recorded only when it is the one that starts the queue.
    #[tokio::test]
    async fn a_withheld_batch_that_joins_a_queue_is_recorded() {
        let dir = tempdir().unwrap();
        let (t, _registrar, _outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (open, private) = ("{\"n\":1}\n", "{\"n\":2}\n");
        let path = jsonl(dir.path(), &csid, "");
        bind(&t, &csid, &path);

        let _held = t.hold_writers();
        append(&path, open);
        t.hand_batch(&csid, emit_of(&path, 0, open));
        append(&path, private);
        t.hand_batch(
            &csid,
            WatcherBatch::withhold(&csid, &path, open.len() as u64, private.len()),
        );
        assert!(
            eventually(|| matches!(recorded(&t), Found::Ranges(r) if r.len() == 1)).await,
            "the joining range is recorded"
        );
    }

    /// Withheld batches that follow each other wait as one range, but the first in
    /// the queue keeps to itself, because it may be applied meanwhile. Fault: a
    /// range that joins that one, and is then removed with it unmarked.
    #[test]
    fn withheld_batches_join_but_never_the_one_that_is_applied() {
        let mut waiting = Waiting::default();
        let path = Path::new("/t/s.jsonl");
        let batch = |start| WatcherBatch::withhold("s", path, start, 8);
        waiting.push("s", batch(0));
        assert!(waiting.next("s").is_some(), "being applied");
        waiting.push("s", batch(8));
        waiting.push("s", batch(16));
        waiting.push("s", batch(32));
        waiting.applied("s");
        let left: Vec<_> = waiting.withheld().map(|r| (r.file_start, r.len)).collect();
        assert_eq!(left, [(8, 16), (32, 8)]);
    }

    /// Batches that wait are joined up to the size of one replay batch, and not
    /// past it. Fault: no limit, so a long wait ends in one huge write.
    #[test]
    fn a_joined_batch_keeps_to_the_replay_batch_size() {
        let mut waiting = Waiting::default();
        let (part, path) = ("x".repeat(REPLAY_BATCH_BYTES / 2), Path::new("/t/s.jsonl"));
        assert!(waiting.push("s", emit_of(path, 0, &part)));
        for n in 1..5 {
            assert!(!waiting.push("s", emit_of(path, n * part.len(), &part)));
        }
        let sizes: Vec<_> = std::iter::from_fn(|| waiting.next("s"))
            .map(|b| match b {
                WatcherBatch::Emit { text, .. } => text.len(),
                WatcherBatch::Withhold(_) => 0,
            })
            .collect();
        assert_eq!(sizes, [REPLAY_BATCH_BYTES, REPLAY_BATCH_BYTES, part.len()]);
        assert_eq!(waiting.text, 0);
    }

    /// While any other write runs, a batch is not written on the caller's async
    /// worker, which would wait for that write's fsync. Fault: one free permit is
    /// enough.
    #[tokio::test]
    async fn a_batch_is_written_inline_only_when_no_other_write_runs() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (l1, l2) = ("{\"n\":1}\n", "{\"n\":2}\n");
        let path = jsonl(dir.path(), &csid, "");
        let coord = bind(&t, &csid, &path).coord_session_id;

        let other = t.writers.clone().try_acquire_owned().unwrap();
        append(&path, l1);
        t.hand_batch(&csid, emit_of(&path, 0, l1));
        assert_eq!(
            delivered(&outbox, coord),
            "",
            "written beside another write"
        );
        drop(other);
        assert!(eventually(|| t.nothing_waits()).await);
        // The task's permit goes back a moment after its last batch is written.
        assert!(eventually(|| t.writers.available_permits() == TRANSCRIPT_WRITERS).await);
        append(&path, l2);
        t.hand_batch(&csid, emit_of(&path, l1.len(), l2));
        assert_eq!(delivered(&outbox, coord), format!("{l1}{l2}"));
    }

    /// A block the runner made itself waits for a writer without a thread, is
    /// written when the call returns, and is written too when the caller went away
    /// meanwhile. Faults: a write that is not waited for (a close right after it
    /// would find nothing queued); one that ends with its caller.
    #[tokio::test]
    async fn a_block_is_written_when_the_call_returns_or_its_caller_left() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let key = Uuid::new_v4().to_string();
        let coord = sniff_register(&registrar, &key);
        let write = |text: &'static str| {
            let (t, key) = (t.clone(), key.clone());
            tokio::spawn(async move { t.write_block(&key, text.to_string(), |_| true).await })
        };
        let held = t.hold_writers();
        let gone = write("a");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!gone.is_finished(), "returned before the block was written");
        gone.abort();
        assert!(gone.await.unwrap_err().is_cancelled());
        drop(held);
        write("b").await.unwrap();
        assert_eq!(delivered(&outbox, coord), "ab");
    }

    /// A block is sent only if sync is on when it is made AND when its turn comes.
    /// Faults: sync asked after the wait only, which sends a block made while it
    /// was off; asked before it only, which sends one after it was turned off.
    #[tokio::test]
    async fn a_block_waits_only_with_sync_on_and_is_sent_only_with_sync_on() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let key = Uuid::new_v4().to_string();
        let coord = sniff_register(&registrar, &key);
        for on_when_made in [false, true] {
            let sync = Arc::new(AtomicBool::new(on_when_made));
            let asked = Arc::new(tokio::sync::Notify::new());
            let held = t.hold_writers();
            let block = {
                let (t, key) = (t.clone(), key.clone());
                let (sync, asked) = (sync.clone(), asked.clone());
                tokio::spawn(async move {
                    let open = move |_| {
                        asked.notify_one();
                        sync.load(Ordering::SeqCst)
                    };
                    t.write_block(&key, "private".to_string(), open).await
                })
            };
            let asked_at_once = tokio::time::timeout(Duration::from_secs(30), asked.notified())
                .await
                .is_ok();
            sync.store(!on_when_made, Ordering::SeqCst);
            drop(held);
            block.await.unwrap();
            assert_eq!(delivered(&outbox, coord), "", "{on_when_made}");
            assert!(asked_at_once, "asked before the wait");
            // The permit goes back a moment after the write.
            assert!(eventually(|| t.writers.available_permits() == TRANSCRIPT_WRITERS).await);
        }
    }

    /// Both binds (the watcher's own and `POST /sessions/transcript-bind`) go
    /// through the limited writers.
    #[test]
    fn no_bind_goes_to_the_pool_around_the_writers() {
        for (file, src, call) in [
            (
                "transcript_autobind.rs",
                include_str!("transcript_autobind.rs").to_string(),
                "apply_decision(t, &identity",
            ),
            (
                "mcp/sessions.rs",
                crate::window_thread::faulted(
                    "mcp/sessions.rs",
                    include_str!("../mcp/sessions.rs"),
                ),
                "t.bind_and_replay(",
            ),
        ] {
            let src: String = src.split_whitespace().collect::<Vec<_>>().join(" ");
            let before = src.split_once(call).unwrap_or_else(|| panic!("{file}")).0;
            assert!(
                before
                    .trim_end_matches([' ', '{'])
                    .ends_with(".on_writer(move |t|"),
                "{file}"
            );
        }
    }

    /// Ownership: the session's own `cwd` decides; a workspace ROOT does not
    /// own the sessions in the worktrees under it.
    #[test]
    fn ownership_is_the_sessions_own_cwd() {
        let dir = tempdir().unwrap();
        let csid = Uuid::new_v4().to_string();
        let path = jsonl(
            dir.path(),
            &csid,
            "{\"type\":\"summary\"}\n{\"type\":\"user\",\"cwd\":\"/work/a\"}\n",
        );
        assert_eq!(jsonl_ownership(&path, "/work/a"), Ownership::Owned);
        assert_eq!(jsonl_ownership(&path, "/work/a/"), Ownership::Owned);
        assert_eq!(jsonl_ownership(&path, "/work/b"), Ownership::CwdDiffers);
        assert_eq!(jsonl_ownership(&path, "/work"), Ownership::CwdDiffers);
        assert_eq!(jsonl_ownership(&path, ""), Ownership::CwdDiffers);

        // No cwd record: FAIL CLOSED, even when the project directory's
        // encoded name would match the workdir.
        let other = Uuid::new_v4().to_string();
        let p = dir.path().join("cfg").join("projects").join("-work-a");
        std::fs::create_dir_all(&p).unwrap();
        let f = p.join(format!("{other}.jsonl"));
        std::fs::write(&f, "{\"type\":\"summary\"}\n").unwrap();
        assert_eq!(jsonl_ownership(&f, "/work/a"), Ownership::NoCwdRecord);
    }

    /// One file reached by two spellings shares one mark: binding through one
    /// and appending through the other re-sends nothing.
    #[test]
    fn a_second_path_spelling_does_not_resend_history() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (l1, l2) = ("{\"n\":1}\n", "{\"n\":2}\n");
        let path = jsonl(dir.path(), &csid, l1);
        let coord = bind(&t, &csid, &path).coord_session_id;

        let alias = dir
            .path()
            .join("cfg")
            .join("projects")
            .join("proj")
            .join("..")
            .join("proj")
            .join(format!("{csid}.jsonl"));
        assert_ne!(alias, path);
        append(&path, l2);
        t.on_appended_gated(&csid, &alias, l1.len() as u64, l2, false, true);
        // And a startup-style re-read from 0 through the alias is inert.
        t.on_appended_gated(&csid, &alias, 0, &format!("{l1}{l2}"), false, true);

        assert_eq!(delivered(&outbox, coord), format!("{l1}{l2}"));
    }

    /// Re-binding an already-bound session: naming its own row reports
    /// `adopted`; naming a DIFFERENT row is refused and writes nothing.
    #[test]
    fn rebind_naming_a_row_matches_or_is_refused() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let path = jsonl(dir.path(), &csid, "{\"n\":1}\n");
        let bound = bind(&t, &csid, &path).coord_session_id;
        let rows = outbox.pending().unwrap().len();

        let same = t
            .bind_and_replay(
                &csid,
                &path,
                BindRequest {
                    adopt: Some(bound),
                    tenant: None,
                    ..BindRequest::default()
                },
                &|| true,
            )
            .unwrap();
        assert!(same.already_bound && same.adopted);
        assert_eq!(same.coord_session_id, bound);

        let other = Uuid::new_v4();
        assert_eq!(
            t.bind_and_replay(
                &csid,
                &path,
                BindRequest {
                    adopt: Some(other),
                    tenant: None,
                    ..BindRequest::default()
                },
                &|| true,
            ),
            Err(BindRefusal::BoundToOtherRow {
                bound,
                requested: other
            })
        );
        assert_eq!(registrar.session_id_for(&csid), Some(bound));
        assert_eq!(outbox.pending().unwrap().len(), rows, "nothing written");
    }

    /// A reservation whose emit never queued (the runner died between the mark
    /// and the outbox) is reported as a hole on the next emit — visibility
    /// only; delivery is unchanged (the range is not re-sent).
    #[test]
    fn a_reserved_range_that_never_queued_is_reported_as_a_hole() {
        let dir = tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let (l1, l2, l3) = ("{\"n\":1}\n", "{\"n\":2}\n", "{\"n\":3}\n");
        let path = jsonl(dir.path(), &csid, l1);
        let coord = bind(&t, &csid, &path).coord_session_id;
        assert_eq!(t.coverage().transcript_holes, 0);

        // Simulate the crash: l2 is appended and its range reserved exactly as
        // `emit_range` does, but the emitter never runs.
        append(&path, l2);
        let mk = t.mark_key(&csid, &path);
        let lane = t.emitter.offsets().next_offset(&csid);
        let end = (l1.len() + l2.len()) as i64;
        t.marks.set_many(&[
            (&hole_lane_key(&mk), lane),
            (&hole_from_key(&mk), l1.len() as i64),
            (&hole_end_key(&mk), end),
            (&mk, end),
        ]);

        append(&path, l3);
        t.on_appended_gated(&csid, &path, end as u64, l3, false, true);
        assert_eq!(t.coverage().transcript_holes, 1);
        assert_eq!(delivered(&outbox, coord), format!("{l1}{l3}"), "no re-send");

        // The next emit after a clean one reports nothing further.
        let l4 = "{\"n\":4}\n";
        append(&path, l4);
        let at = std::fs::metadata(&path).unwrap().len() - l4.len() as u64;
        t.on_appended_gated(&csid, &path, at, l4, false, true);
        assert_eq!(t.coverage().transcript_holes, 1);
    }

    /// The locator's three refusals, and its one success.
    #[test]
    fn locate_refuses_what_the_watcher_does_not_tail() {
        let dir = tempdir().unwrap();
        let csid = Uuid::new_v4().to_string();
        assert_eq!(
            locate_session_jsonl(&[], &csid),
            Err(LocateRefusal::NoConfigDirs)
        );
        let cfg = dir.path().join("cfg");
        assert!(matches!(
            locate_session_jsonl(std::slice::from_ref(&cfg), &csid),
            Err(LocateRefusal::NotFound { .. })
        ));
        let path = jsonl(dir.path(), &csid, "{\"n\":1}\n");
        assert_eq!(
            locate_session_jsonl(std::slice::from_ref(&cfg), &csid),
            Ok(path)
        );

        let wf = Uuid::new_v4().to_string();
        jsonl(
            dir.path(),
            &wf,
            "{\"type\":\"queue-operation\",\"operation\":\"enqueue\"}\n",
        );
        assert!(matches!(
            locate_session_jsonl(std::slice::from_ref(&cfg), &wf),
            Err(LocateRefusal::WorkflowSession { .. })
        ));
    }

    /// `report_coverage_once` must not panic and must be callable with an
    /// empty ledger (the idle-fleet path).
    #[test]
    fn coverage_report_on_idle_ledger_is_quiet_and_safe() {
        let dir = tempdir().unwrap();
        let (t, _registrar, _outbox) = tailer(dir.path());
        assert!(!t.report_coverage_once(), "an idle ledger logs nothing");
        let r = t.coverage();
        assert_eq!(r.sessions_tailed, 0);
        assert_eq!(r.sessions_unbound, 0);
        assert_eq!(r.appends_emitted, 0);
    }

    /// A sample whose ONLY change is a new `transcript_hole` (or a held
    /// batch) is still reported: a hole is the loss this module exists to
    /// make visible, and an appends-only change detector would sit silent
    /// on it.
    #[test]
    fn coverage_report_logs_a_hole_only_change_once() {
        let dir = tempdir().unwrap();
        let (t, _registrar, _outbox) = tailer(dir.path());
        assert!(!t.report_coverage_once());

        t.lock_coverage().transcript_holes += 1;
        assert!(t.report_coverage_once(), "a new hole must be reported");
        assert!(
            !t.report_coverage_once(),
            "an unchanged hole count is quiet"
        );

        t.lock_coverage().held_batches += 1;
        assert!(
            t.report_coverage_once(),
            "a new held batch must be reported"
        );
        assert!(!t.report_coverage_once());
    }

    // ── Plan 2026-10-09-kpi-telemetry-and-dashboards Phase 1: usage_totals ──

    fn usage_line(id: &str, model: &str, out: i64) -> String {
        serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-10-09T10:00:00Z",
            "message": {"id": id, "model": model, "usage": {
                "input_tokens": 1, "output_tokens": out,
                "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}
        })
        .to_string()
            + "\n"
    }

    fn usage_rows(outbox: &OutboxWriter) -> Vec<crate::session::local_store::OutboxRecord> {
        outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::UsageTotals.as_str())
            .collect()
    }

    /// A bound session's totals become ONE `usage_totals` row on its coord
    /// lane, keyed on the Claude Code session id; an unbound session produces
    /// no row (uncovered, not $0) until it binds; an unchanged session is not
    /// re-sent; Gate 1 off queues nothing.
    #[test]
    fn usage_flush_ships_bound_sessions_only_and_only_on_change() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let path = jsonl(dir.path(), &csid, "");
        let batch =
            usage_line("m1", "claude-opus-5-5", 10) + &usage_line("m1", "claude-opus-5-5", 30);
        append(&path, &batch);
        t.on_appended_gated(&csid, &path, 0, &batch, false, false);

        let f = t.flush_usage_once(true);
        assert_eq!(
            (f.queued, f.uncovered),
            (0, 1),
            "unbound = uncovered, no row"
        );
        assert!(usage_rows(&outbox).is_empty());

        let coord_id = sniff_register(&registrar, &csid);
        assert_eq!(
            t.flush_usage_once(false).queued,
            0,
            "Gate 1 off queues nothing"
        );
        assert_eq!(t.flush_usage_once(true).queued, 1);
        let rows = usage_rows(&outbox);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].session_id, coord_id,
            "the lane is the coord session"
        );
        assert_eq!(
            rows[0].payload["claude_code_session_id"],
            serde_json::json!(csid)
        );
        let m = &rows[0].payload["models"][0];
        assert_eq!(
            m["output_tokens"],
            serde_json::json!(30),
            "deduped at the max"
        );
        assert_eq!(m["turn_count"], serde_json::json!(1));
        assert!(
            m["cost_usd"].is_null(),
            "an unpriced model's cost is null, never 0"
        );

        assert_eq!(t.flush_usage_once(true).queued, 0, "unchanged: not re-sent");
        let more = usage_line("m2", "claude-opus-5-5", 5);
        append(&path, &more);
        t.on_appended_gated(&csid, &path, batch.len() as u64, &more, false, true);
        assert_eq!(t.flush_usage_once(true).queued, 1);
        assert_eq!(usage_rows(&outbox).len(), 2);
    }

    /// Closing the session queues its final totals AHEAD of the `Closed` row,
    /// through the binding the close then evicts.
    #[test]
    fn usage_close_hook_queues_final_totals_before_the_closed_row() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        t.attach_usage_close_hook_gated(|| true);
        let csid = Uuid::new_v4().to_string();
        let coord_id = sniff_register(&registrar, &csid);
        let path = jsonl(dir.path(), &csid, "");
        let batch = usage_line("m1", "claude-opus-5-5", 3);
        append(&path, &batch);
        t.on_appended_gated(&csid, &path, 0, &batch, false, false);
        assert_eq!(t.flush_usage_once(true).queued, 1);

        // The totals are clean (already shipped); the close re-sends them
        // anyway, through the observer the registrar runs before evicting.
        registrar.close_session(&csid);

        let kinds: Vec<String> = outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.session_id == coord_id)
            .map(|r| r.event_kind)
            .collect();
        assert_eq!(
            kinds.iter().filter(|k| *k == "usage_totals").count(),
            2,
            "the flush row plus the close row: {kinds:?}"
        );
        let last_usage = kinds.iter().rposition(|k| k == "usage_totals").unwrap();
        let closed = kinds.iter().position(|k| k == "closed").unwrap();
        assert!(
            last_usage < closed,
            "usage rows precede the Closed row: {kinds:?}"
        );
        assert_eq!(t.usage.session_count(), 0, "a closed session is forgotten");
    }

    /// M3: periodic flushes racing appends and the close never put an older
    /// snapshot after a newer one — the rows' totals never decrease with seq,
    /// so the row the drain keeps (the newest) is always the largest.
    #[test]
    fn concurrent_flushes_and_close_queue_rows_in_snapshot_order() {
        let dir = tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        t.attach_usage_close_hook_gated(|| true);
        let csid = Uuid::new_v4().to_string();
        let coord_id = sniff_register(&registrar, &csid);
        let path = jsonl(dir.path(), &csid, "");

        let writer = {
            let t = t.clone();
            let path = path.clone();
            let csid = csid.clone();
            std::thread::spawn(move || {
                let mut at = 0u64;
                for i in 0..200 {
                    let l = usage_line(&format!("m{i}"), "claude-opus-5-5", 1);
                    append(&path, &l);
                    t.observe_usage(&csid, &path, at, &l);
                    at += l.len() as u64;
                }
            })
        };
        let flushers: Vec<_> = (0..3)
            .map(|_| {
                let t = t.clone();
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        t.flush_usage_once(true);
                    }
                })
            })
            .collect();
        writer.join().unwrap();
        for f in flushers {
            f.join().unwrap();
        }
        registrar.close_session(&csid);

        let rows: Vec<i64> = outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.session_id == coord_id && r.event_kind == "usage_totals")
            .map(|r| r.payload["models"][0]["turn_count"].as_i64().unwrap())
            .collect();
        assert!(!rows.is_empty());
        assert!(
            rows.windows(2).all(|w| w[0] <= w[1]),
            "totals must never decrease with seq: {rows:?}"
        );
        assert_eq!(
            *rows.last().unwrap(),
            200,
            "the close row carries the final totals"
        );
    }
}
