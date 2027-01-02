//! TerminalSession — lifecycle management for a single terminal instance.
//!
//! Spawns a shell behind the [`PaneIo`] byte-source seam (`portable-pty` via
//! [`LocalPty`] today), manages reader/writer threads, and emits Tauri events
//! for output and exit.

use std::collections::{BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

use super::transport_stats::{self, Leg};
use portable_pty::CommandBuilder;
use tauri::{AppHandle, Emitter};

use crate::terminal::agent_status_sideband::ObservedAgentState;
use tracing::{debug, info, warn};

use super::child_path::{child_base_path, compose_child_path};
use super::exit_notice::{ExitNoticeSink, TauriExitSink};
use super::grid::{Grid, PaneSnapshot, SizeChange};
use super::interceptor::OutputInterceptor;
use super::pane_io::{LocalPty, PaneIo, ScrubbedCommand};
use super::spawn_refusal::SpawnFailure;
use super::typed_input::{TypedInput, TERMINAL_INPUT_FULL};
use super::types::{TerminalId, TerminalInfo};
use super::visibility::{
    ActivityDigestState, BackgroundHold, TerminalActivityWire, VisibilityState, VisibilityTier,
    ACTIVITY_DIGEST_LINES, ACTIVITY_EVENT,
};
use super::PYTHONUTF8_ENV;

/// Shell integration scripts embedded at compile time.
#[cfg(target_os = "windows")]
const PS1_INTEGRATION: &str = include_str!("../../resources/shell-integration.ps1");
#[cfg(not(target_os = "windows"))]
const BASH_INTEGRATION: &str = include_str!("../../resources/shell-integration.bash");
const ZSH_INTEGRATION: &str = include_str!("../../resources/shell-integration.zsh");

/// Write a shell integration script to a temp file, returning the path on success.
fn write_integration_script(content: &str, name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, content).ok()?;
    Some(path)
}

/// Write the zsh integration as `<dir>/.zshrc` and return `<dir>` for use as
/// `ZDOTDIR`. zsh has no `--rcfile`; pointing `ZDOTDIR` at a dir makes zsh
/// source `$ZDOTDIR/.zshrc` instead of `~/.zshrc` (our script re-sources the
/// user's real `~/.z*` files). Returns `None` so the caller can fall back to a
/// plain shell if the temp dir can't be created.
fn write_zsh_zdotdir(content: &str) -> Option<std::path::PathBuf> {
    let dir = std::env::temp_dir().join("qontinui-zsh-integration");
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::write(dir.join(".zshrc"), content).ok()?;
    Some(dir)
}

/// Default maximum scrollback buffer capacity (1 MB).
///
/// Since Phase 8 of `plans/2026-07-28-runner-many-sessions-performance.md`
/// this is the *default* of `settings.performance.scrollback_capacity_bytes`
/// rather than a hard constant — [`resolved_scrollback_capacity`] reads the
/// setting (floored at [`crate::settings::MIN_SCROLLBACK_CAPACITY`]) once per
/// spawn and the reader thread carries the resolved value.
///
/// It stays here, and `settings::default_scrollback_capacity_bytes` returns
/// **this** constant, so the ring's historical size has exactly one
/// definition: a settings.json with no `performance` key resolves back to the
/// same 1 MiB the reader always used.
pub(crate) const SCROLLBACK_CAPACITY: usize = 1_048_576;

/// The scrollback ring capacity this process should give a session spawned
/// now: the operator's setting with the floor applied.
///
/// Read once per spawn from the process-cached performance snapshot (no
/// settings-file I/O on the spawn path — that is root cause B5 of the same
/// plan), so a saved change applies to the next terminal and existing rings
/// keep the size they were allocated with. That is deliberate: resizing a
/// live ring would either drop replayable history or silently reallocate a
/// megabyte per open session.
fn resolved_scrollback_capacity() -> usize {
    crate::settings::get_performance_settings().effective_scrollback_capacity()
}

/// The visibility-tier flush cadences this process should give a session
/// spawned now: `(background, unwatched)`, where the second is `None` when the
/// `unwatched` tier is to emit nothing at all (the stock default).
///
/// Resolved once per spawn from the same process-cached snapshot
/// [`resolved_scrollback_capacity`] reads, and for the same reason: no
/// settings-file I/O on the spawn path, and a saved change applies to the next
/// terminal rather than mutating the cadence a live reader thread and the
/// sweeper have already agreed on. Both halves of a session's emission — the
/// reader thread's on-chunk flush and the sweeper's quiet-tail flush — read the
/// session's own copy, so they can never disagree mid-life.
fn resolved_flush_intervals() -> (Duration, Option<Duration>) {
    let perf = crate::settings::get_performance_settings();
    (
        perf.background_flush_interval(),
        perf.unwatched_flush_interval(),
    )
}

/// Append a chunk of processed PTY output to a session's scrollback ring
/// buffer and bump its monotonic byte counter — the exact teeing step the
/// reader thread performs per read (see [`TerminalSession::spawn`]).
///
/// Extracted as a free function so it can be exercised in tests against a
/// real PTY without constructing a Tauri `AppHandle` (which the reader
/// thread otherwise needs only for event emission, orthogonal to buffer
/// state). `scrollback` and `total_produced` are this session's OWN Arcs —
/// the per-session isolation that [`TerminalSession::get_scrollback_buffer`]
/// reads back depends on each session holding distinct instances, which is
/// what the distinct-buffers regression test locks in.
///
/// Returns the chunk's absolute START offset in the session's output stream
/// (the counter value before this chunk) — the reader thread stamps it onto
/// the `terminal-output` event so the frontend can dedup a scrollback-ring
/// replay against concurrently-delivered live chunks by byte offset.
///
/// The counter bump happens INSIDE the ring lock so that a reader of
/// `(ring contents, total)` under the same lock sees a mutually consistent
/// pair — [`TerminalSession::get_scrollback_buffer`] relies on this to
/// compute an exact `end_offset` (off-by-one-chunk here would make the
/// frontend double-write or drop a chunk at the replay boundary).
///
/// `capacity` is the session's ring size, resolved once at spawn from
/// [`resolved_scrollback_capacity`] and carried by the reader thread — passed
/// in rather than re-read here so the per-chunk hot path never touches
/// settings state.
fn tee_into_scrollback(
    scrollback: &Arc<Mutex<VecDeque<u8>>>,
    total_produced: &Arc<AtomicU64>,
    data: &[u8],
    capacity: usize,
) -> u64 {
    if let Ok(mut sb) = scrollback.lock() {
        // Slice append, not byte-by-byte: `extend` copies the run in one go and
        // a single up-front `drain` makes room, instead of a bounds check +
        // `pop_front` per byte on every chunk of every session.
        if data.len() >= capacity {
            // The chunk alone overflows the ring — keep only its tail.
            sb.clear();
            sb.extend(&data[data.len() - capacity..]);
        } else {
            let overflow = (sb.len() + data.len()).saturating_sub(capacity);
            if overflow > 0 {
                sb.drain(..overflow);
            }
            sb.extend(data);
        }
        total_produced.fetch_add(data.len() as u64, Ordering::Relaxed)
    } else {
        // Poisoned ring lock: the chunk was still produced — keep the
        // monotonic counter truthful even though buffering failed.
        total_produced.fetch_add(data.len() as u64, Ordering::Relaxed)
    }
}

/// Feed `data` through the VT parser into the session's cell grid, then bump
/// the session's grid-generation counter.
///
/// THE ORDER IS LOAD-BEARING. The counter moves only AFTER the grid lock has
/// been released, so any observer that reads generation `g` and *then* takes
/// the grid lock is guaranteed to render a screen that has already absorbed
/// every byte counted up to `g`. Bumping before (or inside) the advance — which
/// is what gating on `total_bytes_produced` effectively did, since that counter
/// moves in `tee_into_scrollback` well before this call — lets a scanner record
/// a watermark for bytes the grid has not yet drawn, and then skip forever once
/// the terminal goes idle and the counter stops moving. See the `terminal::scan_gate` module docs.
///
/// The counter is bumped even when the grid lock is poisoned: an extra scan is
/// always safe, a missed one is not.
///
/// `stream_start` is the absolute stream offset of `data`'s first byte. The
/// grid records how far it has absorbed the stream under the same lock as the
/// parse, at the last point no escape sequence or UTF-8 character was open
/// ([`Grid::absorb_stream`]), so a snapshot's `stream_offset` names bytes its
/// cells fully reflect and a clean place for a fresh parser to resume.
///
/// Shared with the scan-gate regression test so both drive the identical path.
fn advance_grid(
    grid: &Arc<Mutex<Grid>>,
    grid_generation: &Arc<AtomicU64>,
    parser: &mut vte::Parser,
    data: &[u8],
    stream_start: u64,
) {
    if let Ok(mut g) = grid.lock() {
        g.feed(parser, data);
        g.absorb_stream(stream_start, data);
    }
    // Release: pairs with the Acquire load in `TerminalSession::grid_generation`
    // so observing this value implies the grid mutation above is visible.
    grid_generation.fetch_add(1, Ordering::Release);
}

/// Flow-control watermarks (bytes), mirroring VS Code's `FlowControlConstants`
/// (High=100000, Low=5000 chars). EMISSION to the webview pauses once the
/// unacked gap (`bytes_sent − bytes_acked`) exceeds [`FLOW_HIGH_WATERMARK`]
/// and resumes only once it drops back below [`FLOW_LOW_WATERMARK`] —
/// hysteresis so we don't thrash pause/resume one byte at a time. The
/// frontend acks render-completed bytes in ~5000-byte units (see
/// `flowControl.ts`), so the Low watermark matches one ack quantum.
///
/// CRITICAL INVARIANT: backpressure gates the `terminal-output` webview
/// emission ONLY — it must NEVER pause the PTY read itself. The original
/// implementation paused the reader loop, which stopped feeding the VT grid
/// and, once the kernel PTY buffer filled, hard-blocked the child process on
/// stdout. Any session without a mounted `TerminalInstance` (every terminal
/// on a non-selected terminal page — nothing acks for those) froze ~100KB
/// into its next output burst, and the frozen grid also blinded the
/// `auto_response` grid-scan rules that would have advanced it. The reader
/// now always reads and always feeds interceptor + scrollback + grid; when
/// the webview falls behind (or is absent) only the event stream is dropped,
/// and the frontend recovers via the offset-gap resync in
/// `TerminalInstance.tsx` (scrollback-ring replay, which also resets the
/// counters via [`TerminalSession::reset_flow_control`]).
const FLOW_HIGH_WATERMARK: u64 = 100_000;
const FLOW_LOW_WATERMARK: u64 = 5_000;

/// Hysteresis state machine deciding whether a chunk is emitted to the
/// webview given the current unacked gap. Pure and single-threaded (lives on
/// the reader thread) so the policy is unit-testable in isolation.
///
/// - Not paused: emits until `gap > FLOW_HIGH_WATERMARK`, then pauses.
/// - Paused: stays paused until `gap <= FLOW_LOW_WATERMARK` (acks caught up
///   or [`TerminalSession::reset_flow_control`] zeroed the gap), then emits
///   again.
struct EmissionGate {
    paused: bool,
}

impl EmissionGate {
    fn new() -> Self {
        Self { paused: false }
    }

    /// Returns true when the chunk should be emitted to the webview. Skipped
    /// chunks are NOT counted into `bytes_sent`, so the gap freezes at its
    /// pause-time value until acks (or a flow-control reset) shrink it.
    fn should_emit(&mut self, gap: u64) -> bool {
        if self.paused {
            if gap <= FLOW_LOW_WATERMARK {
                self.paused = false;
            }
        } else if gap > FLOW_HIGH_WATERMARK {
            self.paused = true;
        }
        !self.paused
    }

    /// The gate's current state, as decided by the last `should_emit`.
    fn is_paused(&self) -> bool {
        self.paused
    }
}

/// Flow control extended over the remote hop (plan
/// `2026-08-31-remote-session-tabs-in-runner-terminal`, Phase 5) — the FIRST
/// caller of [`PaneIo::set_paused`].
///
/// One regime, one invariant, one more hop: the [`EmissionGate`] above stays
/// the sole hysteresis machine, and this type only PROJECTS its decision (plus
/// the visibility tier's) onto the pane's source. For a local PTY the call is a
/// documented no-op; for a `RemotePaneIo` it becomes `remote_terminal_flow
/// {paused}`, which the TARGET mirrors onto a per-subscriber gate
/// (`mcp::remote_terminal::RemoteFlowGates`) that withholds that subscriber's
/// wire frames. The PTY read is paused on NEITHER machine: the target keeps
/// reading into its ring, and the resume-time resync (`remote_terminal_buffer`)
/// replays what the wire skipped, from this pane's last offset.
///
/// Two inputs, one wire state, transitions only:
/// - `gate_paused` — the local `EmissionGate` tripped its high watermark on a
///   `focused` pane (set from the reader thread) and cleared on the ack that
///   brings the gap under the low watermark, on `reset_flow_control`, and on
///   leaving the `focused` tier (the gate is not the arbiter elsewhere and no
///   ack would ever clear it there).
/// - `hidden` — the merged tier is `Unwatched`: no pane anywhere renders this
///   terminal, so nothing needs the bytes now. `Background` deliberately keeps
///   the wire open: a mounted-but-hidden pane still feeds needs-input / state
///   tracking from its coalesced output, which a paused wire would starve.
///
/// - `held` — a DEBUG-only operator hold (`POST
///   /__debug/terminals/{id}/wire-hold`, [`TerminalSession::set_wire_held`]),
///   so an acceptance harness can grow a remote pane's drift behind a paused
///   wire (plan
///   `2026-09-26-a5-reattach-acceptance-has-no-drivable-trigger-so-have-offset-ships-unexercised`,
///   Phase 2). An input rather than a direct `set_paused` call, because only
///   `sync` may put a flow frame on the wire — see the `sent` field's note.
///   Nothing in a release build sets it.
///
/// `set_paused` is issued only when the OR of the inputs changes, so a chatty
/// gate costs one frame per edge, never one per chunk.
pub(crate) struct WireFlow {
    io: Arc<dyn PaneIo>,
    gate_paused: AtomicBool,
    hidden: AtomicBool,
    held: AtomicBool,
    /// The wire state last SUCCESSFULLY sent, under the lock that also
    /// serialises the send itself. `Some(false)` at construction because both
    /// ends agree the wire starts open without a frame being sent.
    ///
    /// This is a `Mutex` rather than an atomic on purpose. `sync` is called
    /// from at least two threads — the reader thread per chunk
    /// (`set_gate_paused`), and the command/sweeper thread via
    /// `on_tier_changed` and `ack` — and computing the desired state, deciding
    /// it is an edge, and putting the frame on the wire must happen as one
    /// step. With the decision and the send separated, two threads could win
    /// their respective edges in one order and reach `set_paused` in the
    /// other, leaving the target holding `paused = true` while this side
    /// believes the wire is open. Every later `sync` then sees no edge and
    /// returns, so the resume is NEVER sent and the tab is silent until a
    /// relay reconnect re-presents the grant.
    sent: Mutex<bool>,
    wire_paused: AtomicBool,
    /// `io.unwatched_pauses_source()`, read once: when false, `hidden` never
    /// contributes to the wire state (a PTY-holder pane's grid and state
    /// tracking live HERE, so an unwatched tier must keep its bytes flowing).
    hidden_pauses: bool,
}

impl WireFlow {
    pub(crate) fn new(io: Arc<dyn PaneIo>) -> Self {
        let hidden_pauses = io.unwatched_pauses_source();
        Self {
            hidden_pauses,
            io,
            gate_paused: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
            held: AtomicBool::new(false),
            sent: Mutex::new(false),
            wire_paused: AtomicBool::new(false),
        }
    }

    pub(crate) fn set_gate_paused(&self, paused: bool) {
        if self.gate_paused.swap(paused, Ordering::AcqRel) != paused {
            self.sync();
        }
    }

    pub(crate) fn set_hidden(&self, hidden: bool) {
        if self.hidden.swap(hidden, Ordering::AcqRel) != hidden {
            self.sync();
        }
    }

    /// The debug wire hold — see the `held` input on [`WireFlow`].
    pub(crate) fn set_held(&self, held: bool) {
        if self.held.swap(held, Ordering::AcqRel) != held {
            self.sync();
        }
    }

    /// The wire state last sent to the source.
    pub(crate) fn wire_paused(&self) -> bool {
        self.wire_paused.load(Ordering::Acquire)
    }

    fn sync(&self) {
        // Held across the decision AND the send — see the `sent` field's note.
        let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        let desired = self.gate_paused.load(Ordering::Acquire)
            || (self.hidden_pauses && self.hidden.load(Ordering::Acquire))
            || self.held.load(Ordering::Acquire);
        if *sent == desired {
            return;
        }
        match self.io.set_paused(desired) {
            Ok(()) => {
                *sent = desired;
                self.wire_paused.store(desired, Ordering::Release);
            }
            Err(e) => {
                // NOT recorded as sent. `set_paused` rides a bounded queue and
                // fails when it is full or closed — a condition that
                // correlates with exactly the load that triggers backpressure.
                // Committing here would leave a dropped RESUME looking
                // delivered: the target keeps withholding, this side sees no
                // further edge, and the tab is silent for good. Leaving the
                // recorded state alone means the next edge re-sends it.
                debug!(paused = desired, error = %e, "wire flow: set_paused not delivered");
            }
        }
    }
}

/// What the webview leg does with one chunk, given the session's visibility
/// tier (Phase 5 / A4). Pure so the tiering policy is unit-testable without a
/// PTY, a Tauri app or a webview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WebviewAdmission {
    /// Emit this payload as its own `terminal-output` event now.
    Now,
    /// Accumulate it into the session's hold window; it leaves with the next
    /// flush (the tier's configured interval, or the byte cap).
    Hold,
    /// Do not deliver it to the webview at all. The chunk still reached the
    /// scrollback ring, SSE, WS and coord upstream of this decision.
    Skip,
}

/// Decide the webview leg for one chunk.
///
/// **This function governs the webview and nothing else.** Its callers have
/// already served the SSE broadcast, the WS relay and the scrollback ring, so
/// no tier can cost an external consumer a byte.
///
/// - `Focused` — today's behavior exactly: the flow-control [`EmissionGate`]
///   decides, because a mounted visible pane is the one consumer that actually
///   render-acks.
/// - `Background` — a pane is mounted but hidden, so nothing renders and
///   nothing render-acks; the gate has no ack source and would wedge at the
///   high watermark (which is precisely why the frontend used to synthesize
///   proxy-acks for it). The tier itself is the flow control instead: at most
///   one event per configured flush interval (default
///   [`BACKGROUND_FLUSH_INTERVAL`]), bounded by [`BACKGROUND_HOLD_BYTE_CAP`].
///   Deterministic, and one fewer IPC round trip per frame than the acks it
///   replaces.
/// - `Unwatched` — no pane anywhere. By default nothing is emitted; `Skip`
///   reports back whether the caller should raise `emission_skipped`, which is
///   what makes a later upgrade emit a resume marker and pull a ring resync.
///   When the operator has set a positive
///   `PerformanceSettings::unwatched_flush_interval_ms` (`unwatched_holds`),
///   the tier coalesces at that cadence instead of going dark — so nothing is
///   ever missed, and no resume marker is owed.
///
/// `gated` is false only for the reader's exit flush: a dying terminal's final
/// frame has no successor chunk to reveal a gap, so it ships regardless of tier
/// (bounded by `SYNC_FLUSH_BYTE_CAP`).
fn admit_to_webview(
    tier: VisibilityTier,
    gated: bool,
    gate: &mut EmissionGate,
    gap: u64,
    unwatched_holds: bool,
) -> WebviewAdmission {
    if !gated {
        return WebviewAdmission::Now;
    }
    match tier {
        VisibilityTier::Unwatched if unwatched_holds => WebviewAdmission::Hold,
        VisibilityTier::Unwatched => WebviewAdmission::Skip,
        VisibilityTier::Background => WebviewAdmission::Hold,
        VisibilityTier::Focused => {
            if gate.should_emit(gap) {
                WebviewAdmission::Now
            } else {
                WebviewAdmission::Skip
            }
        }
    }
}

/// The flush spacing that governs a held window for `tier`.
///
/// A session's hold is one buffer shared by both tiers that can fill it, and
/// the tier can change while bytes sit in it — so the interval is resolved per
/// call from the CURRENT tier rather than fixed on the hold. `Focused` cannot
/// hold (its bytes go out under the gate, draining the hold first), so the
/// background cadence is the harmless fallback rather than a claim about it.
fn hold_interval(
    tier: VisibilityTier,
    background: Duration,
    unwatched: Option<Duration>,
) -> Duration {
    match tier {
        VisibilityTier::Unwatched => unwatched.unwrap_or(background),
        VisibilityTier::Background | VisibilityTier::Focused => background,
    }
}

/// Whether the `terminal-activity` digest is this session's job right now.
///
/// Two conditions that look similar and are not: `unwatched_interval` is the
/// session's CONFIG, frozen at spawn, while `tier` is its LIVE service level.
/// A session can be `unwatched` and still owe no digest (the operator gave the
/// tier a cadence, so the page tap is fed by real `terminal-output` and a
/// digest would double-count the sparkline), and a session configured for a
/// dark `unwatched` tier owes one only while it is actually in that tier.
///
/// Extracted rather than left as two early returns in
/// [`TerminalSession::emit_activity_digest_if_due`] so the decision is
/// unit-testable: the emitter itself needs a Tauri handle and bails before
/// either condition is observable, which is exactly how the D3 defect
/// ("the field exists, nothing reads it") stayed invisible.
fn digest_is_owed(tier: VisibilityTier, unwatched_interval: Option<Duration>) -> bool {
    unwatched_interval.is_none() && tier == VisibilityTier::Unwatched
}

/// Byte cap for a held DEC-2026 (synchronized-output) frame: flush the
/// accumulated frame once it reaches this size even if `?2026l` hasn't
/// arrived, so a runaway/never-closed `?2026h` block can't buffer unbounded.
const SYNC_FLUSH_BYTE_CAP: usize = 256 * 1024;
/// Size of one PTY read on the reader thread. A coalesced frame can overshoot
/// [`SYNC_FLUSH_BYTE_CAP`] by up to one read, so this sets the largest chunk the
/// emission gate admits, and with it how far past [`FLOW_HIGH_WATERMARK`] the
/// gap can be when the gate pauses.
const PTY_READ_BYTES: usize = 8192;
/// Time cap for a held sync frame: flush once the block has been open this
/// long, so a slow producer mid-frame can't stall output past ~one frame.
pub(super) const SYNC_FLUSH_TIME_CAP: std::time::Duration = std::time::Duration::from_millis(50);

/// Synchronized-output (DEC 2026) frame coalescer for the reader thread.
///
/// `pub(super)` (with [`SYNC_FLUSH_TIME_CAP`]) so `daemon_pane_io`'s Phase 2b
/// test can drive a restored holder stream through this exact pipeline.
///
/// Full-screen TUIs (Claude Code) bracket each whole-frame redraw in
/// `?2026h … ?2026l`. Emitting per-PTY-read would split a frame across
/// several `terminal-output` events, so xterm paints partial frames —
/// mid-frame overdraw (symptom a). This accumulates the processed bytes of a
/// frame that spans multiple reads and emits the whole frame as ONE event so
/// xterm receives it in a single write (its RenderDebouncer then paints one
/// reflow). The common case — a whole frame in one read — never holds: the
/// parser's `sync_output` is already false post-advance, so [`Self::feed`]
/// emits immediately.
///
/// `feed` is called once per read with the post-interceptor `data`, that
/// data's stamped stream offset, and the live `sync_output` parser state
/// observed AFTER the data was advanced into the grid. The `emit` callback
/// receives `(payload, offset)` to broadcast as one event; `offset` is the
/// absolute stream offset of the payload's first byte (a correct replay
/// boundary — the first held byte's offset for a coalesced frame).
pub(super) struct SyncFrameCoalescer {
    pending: Vec<u8>,
    pending_offset: u64,
    started_at: Option<std::time::Instant>,
}

impl SyncFrameCoalescer {
    pub(super) fn new() -> Self {
        Self {
            pending: Vec::new(),
            pending_offset: 0,
            started_at: None,
        }
    }

    /// Feed one read's processed `data` (stamped at `offset`) plus the live
    /// `in_sync` parser state observed right after advancing it into the grid.
    /// Emits zero or one coalesced event via `emit`.
    pub(super) fn feed<F: FnMut(&[u8], u64)>(
        &mut self,
        data: &[u8],
        offset: u64,
        in_sync: bool,
        mut emit: F,
    ) {
        if in_sync {
            // Mid-frame: hold this chunk. Stamp the held frame's offset on the
            // FIRST held byte (a correct replay boundary).
            if self.pending.is_empty() {
                self.pending_offset = offset;
                self.started_at = Some(std::time::Instant::now());
            }
            self.pending.extend_from_slice(data);
            // Byte-cap a runaway/never-closed block.
            if self.pending.len() >= SYNC_FLUSH_BYTE_CAP {
                emit(&self.pending, self.pending_offset);
                self.pending.clear();
                self.started_at = None;
            }
        } else if self.pending.is_empty() {
            // Common case: no open frame, nothing held — emit immediately.
            emit(data, offset);
        } else {
            // The block just closed in this read (it carried `?2026l`): emit
            // the held prefix + this chunk as the single frame, stamped at the
            // held frame's start offset.
            self.pending.extend_from_slice(data);
            emit(&self.pending, self.pending_offset);
            self.pending.clear();
            self.started_at = None;
        }
    }

    /// Flush a held frame if it has been open at least [`SYNC_FLUSH_TIME_CAP`].
    /// Called before each (blocking) read so a slow producer mid-frame still
    /// flushes within ~one frame rather than waiting for the next byte.
    pub(super) fn flush_if_timed_out<F: FnMut(&[u8], u64)>(&mut self, mut emit: F) {
        if let Some(started) = self.started_at {
            if started.elapsed() >= SYNC_FLUSH_TIME_CAP && !self.pending.is_empty() {
                emit(&self.pending, self.pending_offset);
                self.pending.clear();
                self.started_at = None;
            }
        }
    }

    /// Flush any remaining held frame (reader exit on EOF / read error) so the
    /// last frame of a never-closed block isn't lost.
    fn flush_remaining<F: FnMut(&[u8], u64)>(&mut self, mut emit: F) {
        if !self.pending.is_empty() {
            emit(&self.pending, self.pending_offset);
            self.pending.clear();
            self.started_at = None;
        }
    }
}

/// Tauri `terminal-output` wire shape: the shared `TerminalOutputEvent`
/// (qontinui-types) is `deny_unknown_fields`, so the extra `offset` rides on
/// this runner-local struct instead of forcing a schemas version bump. Only
/// the runner frontend consumes the Tauri event; the backend-relay broadcast
/// keeps its own offset-free payload.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TerminalOutputWire<'a> {
    pub(super) terminal_id: &'a str,
    pub(super) data: &'a str,
    /// Absolute byte offset of this chunk's first byte in the session's
    /// output stream (the value of `total_bytes_produced` before this chunk
    /// was teed). Lets the frontend dedup a scrollback-ring replay against
    /// live chunks — see `terminal_get_scrollback` and the frontend's
    /// `scrollbackReplay.ts`.
    pub(super) offset: u64,
}

/// Emit one `terminal-output` event to the webview.
///
/// Shared by the reader thread, the background-window flush (which the
/// visibility sweeper can also drive) and the flow-control resume marker, so
/// every webview emission for a session goes through one place with one wire
/// shape. `encoded` is already base64; `offset` is the absolute stream offset
/// of its first byte.
fn emit_terminal_output(app: &AppHandle, terminal_id: &str, encoded: &str, offset: u64) -> bool {
    let event = TerminalOutputWire {
        terminal_id,
        data: encoded,
        offset,
    };
    let started = Instant::now();
    let emitted = app.emit("terminal-output", &event);
    transport_stats::record_webview_emit(encoded, started.elapsed());
    match emitted {
        Ok(()) => true,
        Err(e) => {
            warn!(
                terminal_id = %terminal_id,
                error = %e,
                "Failed to emit terminal output event"
            );
            false
        }
    }
}

/// Count `len` bytes into `bytes_sent`, THEN emit them.
///
/// The order is load-bearing. [`TerminalSession::ack`] clamps acked at sent,
/// so an ack for these bytes that landed before the count would be discarded:
/// an under-ack, which can keep a paused gate shut. Counting first means every
/// byte a frontend can ack is counted by the time its ack lands. (Release
/// pairs with the Acquire loads in `ack`.)
///
/// An emit that fails delivered nothing, so nothing will ever ack it: the
/// bytes are un-counted ([`uncount`]).
fn count_then_emit(
    bytes_sent: &AtomicU64,
    bytes_acked: &AtomicU64,
    len: u64,
    emit: impl FnOnce() -> bool,
) {
    bytes_sent.fetch_add(len, Ordering::Release);
    if !emit() {
        uncount(bytes_sent, bytes_acked, len);
    }
}

/// Take back `len` bytes counted for an emit that failed. acked is pulled down
/// to the new sent in case a reset already covered them, so no surplus is
/// left. The reader thread is the only writer of `bytes_sent`, so the value it
/// reads back is current. A reset or an ack that straddles this (it read
/// `sent` before the subtraction, and raises acked after) re-clamps on its own
/// side: [`TerminalSession::reset_flow_control`], [`TerminalSession::ack`].
fn uncount(bytes_sent: &AtomicU64, bytes_acked: &AtomicU64, len: u64) {
    let sent = bytes_sent.fetch_sub(len, Ordering::AcqRel) - len;
    bytes_acked.fetch_min(sent, Ordering::AcqRel);
}

/// ANSI bracketed-paste begin marker.
const BRACKETED_PASTE_BEGIN: &[u8] = b"\x1b[200~";
/// ANSI bracketed-paste end marker.
const BRACKETED_PASTE_END: &[u8] = b"\x1b[201~";
/// Bare CR — the submit keystroke after the paste window closes.
/// Intentionally NOT `\r\n` (see [`TerminalSession::submit_prompt`]).
const SUBMIT_ENTER: &[u8] = b"\r";

/// Machine-readable code prefixing the refusal [`TerminalSession::write`]
/// returns for a PTY whose process has exited.
///
/// It is deliberately the SAME token the frontend uses
/// (`src/components/terminal/terminalWriteResult.ts`), so a refusal that
/// originates in Rust is classified by `buildWriteFailure` exactly as one the
/// frontend built for itself. The write surfaces BELOW the frontend -- HTTP
/// `POST /terminals/{id}/write`, the Tauri `terminal_write` command, the WS
/// input loop, the transports, the backend relay -- previously had no liveness
/// gate at all, which left the entire `TERMINAL_EXITED` chain unreachable
/// through every one of them.
pub const TERMINAL_EXITED: &str = "TERMINAL_EXITED";

/// How long a prompt waits for the text that was typed before it.
const TYPED_BEFORE_PROMPT: Duration = Duration::from_secs(10);

/// Machine-readable code prefixing an error [`TerminalSession::submit_prompt`]
/// or [`TerminalSession::insert_prompt`] returns once some of the prompt had
/// already reached the PTY: the paste block broke part-way, or it was written
/// whole and the submitting CR then failed. Either way text may be sitting in
/// the TUI's input box, unsent — which a caller must tell its operator rather
/// than report "nothing was written". An error WITHOUT this prefix wrote no
/// byte.
pub const PROMPT_PARTIALLY_WRITTEN: &str = "PROMPT_PARTIALLY_WRITTEN";

/// `write_all`, counting: on failure, how many bytes reached `writer` first.
fn write_all_counting(
    writer: &mut dyn Write,
    mut buf: &[u8],
) -> Result<(), (usize, std::io::Error)> {
    let mut written = 0usize;
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => {
                return Err((
                    written,
                    std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "failed to write whole buffer",
                    ),
                ))
            }
            Ok(n) => {
                written += n;
                buf = &buf[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err((written, e)),
        }
    }
    Ok(())
}

/// Delay between the bracketed-paste block and the trailing submit keystroke.
///
/// **Why this exists:** the original `submit_prompt` wrote
/// `\x1b[200~<msg>\x1b[201~\r` as four `write_all`s under a single locked
/// writer with one final `flush`. From Claude Code's readline perspective
/// these landed in one read cycle — its bracketed-paste handler consumed
/// the begin/body/end and then ate the trailing `\r` as paste-tail bleed,
/// never submitting. Empirically reproduced on §6 E2E 2026-05-10
/// (`bracketed-paste-submit-doesnt-fully-submit.md`): brief visible in
/// the input area, no `❯` cursor at the end, no working indicators, task
/// stuck at `assigned`. A SEPARATE write of `\r` via `/terminals/{id}/write`
/// did submit, confirming the issue is timing / single-read-cycle
/// consumption, not the byte itself.
///
/// 150ms is enough for one Claude readline cycle on typical hardware.
/// Tunable: bump if E2E shows submits still racing.
const POST_PASTE_DELAY: std::time::Duration = std::time::Duration::from_millis(150);

/// Does `next` legitimately introduce an ANSI escape sequence?
///
/// Used by [`sanitize_submit_body`] to tell a real escape sequence (which
/// must survive — agents paste coloured build logs and diffs) from a bare
/// `ESC` control byte (which must not reach the PTY). Deliberately a
/// whitelist of the standard introducers rather than "any printable", so
/// `ESC b` is treated as a stray control byte and dropped.
///
/// `\` — **ST**, the string terminator — is on the list because the
/// string-introducing sequences below are only well formed once terminated.
/// Dropping ST's `ESC` turns a complete `OSC … ST` into an unterminated one,
/// which corrupts exactly the content the negative control promises to
/// preserve *and* leaves a sequence that consumes whatever follows it.
fn is_escape_introducer(next: char) -> bool {
    matches!(
        next,
        // CSI, OSC, DCS, SOS, PM, APC
        '[' | ']' | 'P' | 'X' | '^' | '_'
        // ST — terminates the string sequences above
        | '\\'
        // charset designators
        | '(' | ')' | '*' | '+'
        // line-size / charset selection
        | '#' | '%'
        // save/restore cursor, keypad mode
        | '7' | '8' | '=' | '>'
        // IND, NEL, HTS, RI, SS2, SS3, DECID, RIS
        | 'D' | 'E' | 'H' | 'M' | 'N' | 'O' | 'Z' | 'c'
    )
}

/// Does `ESC <intro>` open a *string* sequence — one that runs until an
/// explicit terminator (`ST`, or `BEL` for `OSC`) rather than ending at a
/// bounded final byte the way `CSI` and the two-character escapes do?
///
/// [`sanitize_submit_body`] needs the distinction twice over: the terminator
/// is otherwise a control byte it would strip, and an unterminated string
/// sequence consumes every byte after it — including the paste END marker
/// [`paste_block`] appends.
fn opens_string_sequence(intro: char) -> bool {
    matches!(intro, ']' | 'P' | 'X' | '^' | '_')
}

/// Enforce the no-embedded-paste-marker invariant on the tail of `out`.
///
/// **Both** markers are neutralized, not only the END one: an END marker
/// closes the block early and the remainder is read as terminal INPUT, while
/// a BEGIN marker re-opens it, so [`paste_block`]'s real END closes the
/// *inner* block and the terminal is still in paste mode for whatever the
/// operator types next. Dropping the `ESC` leaves the text readable as a
/// literal `[201~` / `[200~`.
///
/// This is an invariant on the OUTPUT, re-checked after every push, rather
/// than a search over the input: stripping a control byte can otherwise
/// reconstitute a marker (`ESC [ 2 NUL 0 1 ~`). Only the characters just
/// pushed can have completed one, so checking the tail here is exhaustive;
/// the loop repeats because removing an `ESC` can expose another marker.
///
/// Returns how many `ESC`s it removed. The caller needs that: the `ESC` it
/// drops is a `CSI` introducer, and a `CSI` arriving mid-string is what
/// [`sanitize_submit_body`] took as *ending* an open string sequence. Once
/// the `ESC` is gone that sequence is open again.
fn neutralize_trailing_paste_marker(out: &mut String) -> usize {
    let mut removed = 0;
    loop {
        let marker_len = if out.as_bytes().ends_with(BRACKETED_PASTE_END) {
            BRACKETED_PASTE_END.len()
        } else if out.as_bytes().ends_with(BRACKETED_PASTE_BEGIN) {
            BRACKETED_PASTE_BEGIN.len()
        } else {
            return removed;
        };
        // Both markers are pure ASCII, so this is a char boundary.
        let esc_at = out.len() - marker_len;
        out.remove(esc_at);
        removed += 1;
    }
}

/// Neutralize a message body before it is framed into a bracketed-paste
/// block by [`paste_block`].
///
/// This is a **narrow** neutralizer, deliberately NOT
/// [`crate::terminal::strip_ansi`]: that one drops every CSI/OSC/two-char
/// escape and is correct for the OUTBOUND reader, but applied inbound it
/// would silently corrupt exactly the content agents legitimately send
/// (coloured build logs, diffs). Two things are removed and nothing else:
///
/// 1. **Either bracketed-paste marker (`\x1b[201~`, `\x1b[200~`)** — see
///    [`neutralize_trailing_paste_marker`] for what each one buys a caller
///    and why the rule is an invariant on the output.
/// 2. **C0/C1 control characters other than `\n`, `\r`, `\t`** — plus
///    `DEL`, and any `ESC` not introducing a real escape sequence.
///
/// The one exception to rule 2 is a **string sequence's own terminator**.
/// `OSC` / `DCS` / `SOS` / `PM` / `APC` run until an explicit `ST`
/// (`\x1b\\`) — and `OSC` alone also accepts a `BEL`, which is otherwise a
/// C0 control this function strips. Dropping a terminator would leave an
/// unterminated sequence that consumes everything after it, the paste END
/// marker included, so a `BEL` is preserved while any string sequence is
/// open, it *closes* only an `OSC`, and a sequence still open at the end
/// gets an `ST` appended.
fn sanitize_submit_body(message: &str) -> String {
    sanitize_submit_body_reporting(message).body
}

/// What [`sanitize_submit_body_reporting`] did to a body, and why.
///
/// The neutralizer rewrites untrusted input at the PTY choke point for
/// *every* inbound producer, but until this struct existed only one of them
/// — the `POST /terminals/{id}/submit-prompt` route — could tell that it had
/// happened, and only through a JSON field no client reads. The plan behind
/// the sanitizer records "could mangle legitimate content" as a live risk,
/// so a rewrite that fires needs to leave evidence: these counters are what
/// [`TerminalSession::submit_prompt`] logs, which covers all five producers
/// at once. They classify the change rather than quoting the body, so an
/// attacker-supplied string never lands in the log.
struct SanitizeReport {
    /// The neutralized body, ready for [`paste_block_from_body`].
    body: String,
    /// Did the body change at all? Defined by comparison against the input
    /// rather than derived from the counters below, so the flag the route
    /// reports cannot drift from the truth if a future rule forgets to
    /// count itself. `report_counters_agree_with_the_changed_flag` pins the
    /// two together.
    changed: bool,
    /// Bracketed-paste markers (`BEGIN` or `END`) whose `ESC` was removed.
    paste_markers_neutralized: usize,
    /// C0/C1 controls, `DEL`, and bare `ESC`s dropped.
    control_bytes_removed: usize,
    /// Did a string sequence the caller never terminated get an `ST`?
    dangling_sequence_closed: bool,
}

/// [`sanitize_submit_body`]'s core, reporting what it changed.
fn sanitize_submit_body_reporting(message: &str) -> SanitizeReport {
    let mut out = String::with_capacity(message.len());
    let mut chars = message.chars().peekable();
    let mut paste_markers_neutralized = 0usize;
    let mut control_bytes_removed = 0usize;
    // Which `OSC` / `DCS` / `SOS` / `PM` / `APC` is open and not terminated
    // yet, by its introducer char — `None` when none is. The introducer, not
    // a bool, because only `OSC` accepts `BEL` as a terminator.
    let mut open_string_sequence: Option<char> = None;
    // What that was immediately before the most recent kept `ESC`, so the
    // transition can be undone if the neutralizer removes that `ESC`.
    let mut string_state_before_escape: Option<char> = None;
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\r' | '\t' => out.push(c),
            // BEL is a C0 control everywhere except here, where it is a
            // terminator — for `OSC` and *only* `OSC`. `DCS` / `SOS` / `PM`
            // / `APC` end at `ST`, so a `BEL` inside one of those is
            // payload, not a terminator: treating it as one would skip the
            // `ST` appended below and hand the terminal an unterminated
            // sequence that swallows the paste END marker — the very
            // failure the terminator rule exists to prevent. Keeping the
            // byte is safe under either reading of `BEL`, because a
            // terminal that *does* end a `DCS` on `BEL` then sees a
            // redundant `ST`, which is ignored outside a string sequence.
            //
            // The price, stated plainly: a *second* `BEL` inside a non-OSC
            // sequence now reaches the wire where the old rule stripped it,
            // and a terminal on that same reading sees it in ground state —
            // an audible bell, and a C0 byte rule 2 otherwise removes. That
            // is accepted rather than fixed, because suppressing it means
            // tracking whether a string has already "used" its `BEL`, which
            // is precisely the reading-dependent guess this arm exists to
            // stop making. `BEL` cannot help form `\x1b[20x~`, so neither
            // invariant is weakened.
            '\u{7}' if open_string_sequence.is_some() => {
                out.push(c);
                if open_string_sequence == Some(']') {
                    open_string_sequence = None;
                }
            }
            '\u{1b}' => match chars.peek().copied() {
                Some(next) if is_escape_introducer(next) => {
                    // Consume the introducer alongside the ESC so the
                    // sequence is classified once, here, rather than
                    // re-derived from the output later.
                    chars.next();
                    out.push(c);
                    out.push(next);
                    // An ESC inside a string sequence ends it — whether it
                    // is the ST that closes it properly or another sequence
                    // aborting it, which is what a real parser does.
                    string_state_before_escape = open_string_sequence;
                    open_string_sequence = opens_string_sequence(next).then_some(next);
                }
                // Bare or dangling ESC: a control byte, not a sequence.
                _ => control_bytes_removed += 1,
            },
            // C0 controls, DEL, and C1 controls.
            c if (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)) => {
                control_bytes_removed += 1;
            }
            c => out.push(c),
        }
        let neutralized = neutralize_trailing_paste_marker(&mut out);
        if neutralized > 0 {
            paste_markers_neutralized += neutralized;
            // That `ESC` is gone, so the `CSI` it introduced no longer ends
            // an open string sequence: `ESC ] 0 ; ESC [ 2 0 1 ~` must not
            // leave the OSC open to swallow the paste END marker.
            open_string_sequence = string_state_before_escape;
        }
    }
    // A string sequence left open would swallow the paste END marker and
    // whatever the terminal prints after it. Close it.
    let dangling_sequence_closed = open_string_sequence.is_some();
    if dangling_sequence_closed {
        out.push_str("\u{1b}\\");
    }
    SanitizeReport {
        changed: out != message,
        body: out,
        paste_markers_neutralized,
        control_bytes_removed,
        dangling_sequence_closed,
    }
}

/// Frame a message as a bracketed-paste block: begin marker, the
/// [`sanitize_submit_body`]-neutralized body, end marker.
///
/// **The neutralize-then-frame composition, named.** Production no longer
/// calls it — [`TerminalSession::submit_prompt`] performs the two halves
/// itself so it can keep the report in between — so what is load-bearing is
/// that the composition here is the SAME one, spelled with the same two
/// functions. That is what lets [`build_submit_payload`] stand in for a real
/// PTY write in tests; `submit_prompt_write_still_matches_build_submit_payload`
/// is the assertion that they have not drifted.
///
/// Neither spelling can be bypassed by an inbound producer: every one of
/// them (coord session-bus injection, the caller-supplied
/// `POST /terminals/{id}/submit-prompt` route, the regex auto-responder,
/// the worker-session sender, the account-migration nudge and the
/// looping-agent nudge) reaches the PTY through `submit_prompt`.
fn paste_block(message: &str) -> Vec<u8> {
    paste_block_from_body(&sanitize_submit_body(message))
}

/// [`paste_block`]'s framing half, for a body that has *already* been through
/// [`sanitize_submit_body_reporting`].
///
/// Exists so [`TerminalSession::submit_prompt`] sanitizes once. It needs the
/// report (to log a rewrite, and to return it) *and* the frame (to write
/// it); keeping its old `paste_block(message)` call would have run the
/// neutralizer a second time over the same untrusted body.
///
/// **Only ever call this with a sanitized body** — it does no neutralizing
/// of its own. `paste_block_from_body_frames_a_body_verbatim` asserts the
/// literal bytes it wraps a body in; asserting it against [`paste_block`]
/// would only restate that function's definition.
fn paste_block_from_body(body: &str) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(BRACKETED_PASTE_BEGIN.len() + body.len() + BRACKETED_PASTE_END.len());
    out.extend_from_slice(BRACKETED_PASTE_BEGIN);
    out.extend_from_slice(body.as_bytes());
    out.extend_from_slice(BRACKETED_PASTE_END);
    out
}

/// Build the exact byte sequence [`TerminalSession::submit_prompt`] writes.
/// Exposed so tests can assert the submit framing without spinning up a real
/// PTY. (The `worker_session` unit test was its other consumer until Phase 4
/// of `2026-09-12-consolidate-local-orchestration-onto-conductor` deleted the
/// worker plane.)
///
/// Shares [`paste_block`]'s neutralize-then-frame composition with the
/// production path — see that function on why the composition, rather than
/// the call, is what cannot drift. The trailing CR is appended here because
/// production writes it in a separate lock acquisition after
/// [`POST_PASTE_DELAY`].
pub(crate) fn build_submit_payload(message: &str) -> Vec<u8> {
    let mut out = paste_block(message);
    out.extend_from_slice(SUBMIT_ENTER);
    out
}

/// What [`TerminalSession::submit_prompt`] put on the wire — its return
/// value.
///
/// Exists because the body is neutralized at the PTY choke point, so
/// `message.len() + framing` — what the `POST /terminals/{id}/submit-prompt`
/// route reported before the sanitizer landed — is no longer the number of
/// bytes that reach the terminal. Both fields come from
/// [`sanitize_submit_body_reporting`] and the framing constants, so the
/// reported count cannot drift from what [`paste_block`] emits.
/// `Debug` because `submit_prompt` returns it inside a `Result`, and the
/// refusal tests reach for `expect_err`, which needs to render the `Ok` side.
#[derive(Debug)]
pub struct SubmitPayload {
    /// Total bytes written to the PTY: the bracketed-paste block plus the
    /// trailing CR.
    pub bytes: usize,
    /// Did [`sanitize_submit_body`] change the body? A caller whose message
    /// carried a paste marker or a control byte is told so, rather than
    /// having it altered silently.
    pub sanitized: bool,
}

/// Describe a submit from the report of the body it framed.
fn submit_payload_of(report: &SanitizeReport) -> SubmitPayload {
    SubmitPayload {
        bytes: BRACKETED_PASTE_BEGIN.len()
            + report.body.len()
            + BRACKETED_PASTE_END.len()
            + SUBMIT_ENTER.len(),
        sanitized: report.changed,
    }
}

/// Describe an insert — the paste block alone, with no submitting CR.
fn insert_payload_of(report: &SanitizeReport) -> SubmitPayload {
    SubmitPayload {
        bytes: BRACKETED_PASTE_BEGIN.len() + report.body.len() + BRACKETED_PASTE_END.len(),
        sanitized: report.changed,
    }
}

/// Which of the two prompt writes [`TerminalSession::paste_prompt`] serves —
/// only the attribution log line differs between them.
#[derive(Clone, Copy)]
enum PromptOp {
    /// [`TerminalSession::submit_prompt`]: paste, then a CR.
    Submit,
    /// [`TerminalSession::insert_prompt`]: paste only.
    Insert,
}

/// WHO put bytes on a PTY — the caller tag every producer of
/// [`TerminalSession::write`] and [`TerminalSession::submit_prompt`] passes.
///
/// Exists because of the 2026-09-15 phantom-turn incident (plan
/// `2026-09-15-runner-policy-injection-off-sessionstart-hook-channel`, Phase
/// 2): a two-character `is` turn appeared in restored sessions, and ruling
/// out every runner write path took hours of log/transcript correlation,
/// because neither choke point recorded which producer had written. The tag
/// makes that question a grep.
///
/// An enum rather than a free `&'static str` so the producer roster is
/// enumerable and a typo cannot mint a new, silently distinct tag. The one
/// dynamic part — the auto-response rule id — rides a variant field, which is
/// why this is not `Copy`: the rule id is operator/fleet configuration, not a
/// compile-time constant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PtyWriteCaller {
    // ---- `submit_prompt` producers --------------------------------------
    /// `POST /terminals/{id}/submit-prompt` (`mcp/terminals.rs`) — the
    /// caller-supplied route coord session-bus injection also uses.
    HttpSubmitPrompt,
    /// The looping-agent supervisor's journal nudge.
    LoopingAgentNudge,
    /// The account-migration resume nudge.
    AccountMigration,
    /// `mcp::session_message_poller`'s typed-terminal arm — a coord directed
    /// message injected into a lifecycle-recorded terminal that has no
    /// `WorkerSession` (plan `2026-09-07-session-message-delivery-is-blind-…`,
    /// Phase 1). Distinct from [`Self::WorkerSession`] so a turn that appeared
    /// in an operator's own terminal can be told from one in a `Worker N` PTY.
    SessionMessagePoller,
    /// A regex/fleet auto-response rule firing, by rule id.
    AutoResponse { rule_id: String },
    /// `claude_session::worker_session`'s sender.
    WorkerSession,
    /// `POST /sessions/{id}/review/send` and `…/review/insert`
    /// (`mcp/session_review.rs`) — the operator's composed review notes,
    /// submitted as a turn or inserted as an unsent draft.
    ReviewNotes,
    // ---- `write` producers ----------------------------------------------
    // The Tauri `terminal_write` command is many doors: its caller declares
    // one (`source`), which `super::write_source` maps onto these six.
    /// `keyboard`: the pane's own keystrokes and clipboard pastes.
    TauriTerminalWrite,
    /// `operator_action`: a runner UI control the operator used.
    TauriOperatorAction,
    /// `auto_approve`: the frontend's auto-approve rule.
    TauriAutoApprove,
    /// `launch`: a line typed into a pane the frontend created or restored.
    TauriLaunch,
    /// `ui_bridge_action`: a UI Bridge action, or input a script made.
    TauriUiBridgeAction,
    /// No source declared, or a word this build does not know.
    TauriTerminalWriteUnspecified,
    /// The same command reached through the HTTP Tauri-invoke proxy.
    TauriInvokeProxy,
    /// A remote (coord-relayed) terminal's `terminal_input` frame, with the
    /// relay's stamps from that frame kept beside it (plan
    /// `2026-10-28-one-session-lifecycle-authority` Phase 80). Recorded, never
    /// authority — see [`super::input_funnel::RelayInputProvenance`].
    RemoteTerminalInput(super::input_funnel::RelayInputProvenance),
    /// `POST /terminals/{id}/write`.
    HttpWrite,
    /// The `/terminals/{id}/ws` socket's `input` frame.
    WebSocketInput,
    /// `session::transport::PtyTransport::write_input`.
    PtyTransport,
    /// `session::transport::ClaudeCliTransport::write_input` (PTY handle).
    ClaudeCliTransport,
    /// The dashboard launch buttons' deferred initial command line.
    LaunchInitialCommand,
    /// The HTTP terminal-create route's deferred initial command line.
    HttpCreateInitialCommand,
    /// The steward-launch route's deferred launch command line
    /// (`mcp/steward.rs`).
    StewardLaunchCommand,
    /// The wind-down `graceful_exit` driver
    /// (`terminal/graceful_exit.rs`) — the `/exit` it types at an empty
    /// prompt, the `\r` that submits it, and the Ctrl-U that clears the line
    /// when the echo never arrives. The only producer that writes to a pane
    /// in order to END it, so it gets its own tag rather than riding one of
    /// the keystroke variants above.
    GracefulExit,
    /// The closer of finished sessions telling a session that its finish was
    /// taken back (`session/closing/remind.rs`). A `submit_prompt` producer.
    FinishTakenBack,
    /// Unit-test fixtures only.
    #[cfg(test)]
    Test,
}

impl PtyWriteCaller {
    /// The stable, greppable tag string for this producer.
    pub fn tag(&self) -> std::borrow::Cow<'static, str> {
        use std::borrow::Cow;
        Cow::Borrowed(match self {
            Self::HttpSubmitPrompt => "http_submit_prompt",
            Self::LoopingAgentNudge => "looping_agent_nudge",
            Self::AccountMigration => "account_migration",
            Self::SessionMessagePoller => "session_message_poller",
            Self::AutoResponse { rule_id } => {
                return Cow::Owned(format!("auto_response:{rule_id}"))
            }
            Self::WorkerSession => "worker_session",
            Self::ReviewNotes => "review_notes",
            Self::TauriTerminalWrite => "tauri_terminal_write",
            Self::TauriOperatorAction => "tauri_operator_action",
            Self::TauriAutoApprove => "tauri_auto_approve",
            Self::TauriLaunch => "tauri_launch",
            Self::TauriUiBridgeAction => "tauri_ui_bridge_action",
            Self::TauriTerminalWriteUnspecified => "tauri_terminal_write_unspecified",
            Self::TauriInvokeProxy => "tauri_invoke_proxy",
            Self::RemoteTerminalInput(_) => "remote_terminal_input",
            Self::HttpWrite => "http_write",
            Self::WebSocketInput => "websocket_input",
            Self::PtyTransport => "pty_transport",
            Self::ClaudeCliTransport => "claude_cli_transport",
            Self::LaunchInitialCommand => "launch_initial_command",
            Self::HttpCreateInitialCommand => "http_create_initial_command",
            Self::StewardLaunchCommand => "steward_launch_command",
            Self::GracefulExit => "graceful_exit",
            Self::FinishTakenBack => "finish_taken_back",
            #[cfg(test)]
            Self::Test => "test",
        })
    }
}

impl std::fmt::Display for PtyWriteCaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.tag())
    }
}

/// One observed PTY input event: which producer, when, and how many bytes.
/// Never the bytes themselves — keystrokes are exactly what must not be kept.
#[derive(Clone, Debug)]
pub struct PtyInputObservation {
    pub caller: PtyWriteCaller,
    pub at: Instant,
    pub bytes: usize,
}

/// The per-session "last input" slots, read by the phantom-turn detector
/// (`terminal::phantom_turn`) to decide whether a real input event preceded a
/// suspicious transcript turn.
///
/// Two input slots rather than one because the two choke points answer
/// different questions: `last_submit` is a whole prompt some runner producer
/// injected, `last_write` is raw bytes (usually keystrokes). A detector wants
/// either; an investigator reading them wants to know which.
///
/// A third, `last_control_response`, holds writes that were NOT input: a chunk
/// made up solely of the terminal emulator's own replies
/// ([`is_terminal_control_response`] — focus reports, device-attribute / status
/// / mode reports, cursor-position reports, OSC and DCS replies). Claude Code's
/// TUI queries the terminal at startup and the frontend's emulator answers
/// through the same `write` path as keystrokes; counting those answers as input
/// would mask nearly every phantom turn. They are kept, not dropped, so an
/// investigator can still see the emulator was talking.
///
/// A fourth, `last_insert`, holds a prompt pasted WITHOUT its submitting CR
/// (`insert_prompt`) — a runner-inserted draft. It used to land in
/// `last_submit`, which made the draft indistinguishable from a submitted turn
/// (plan `2026-10-28-one-session-lifecycle-authority` Phase 80). It is input,
/// so [`Self::latest`] considers it.
///
/// `funnel` is the pane's input funnel proper — the draft state and the
/// writer-tagged history the lifecycle kernel reads
/// ([`super::input_funnel::InputFunnel`]), folded under the same lock.
#[derive(Clone, Debug, Default)]
pub struct PtyInputSlots {
    pub last_write: Option<PtyInputObservation>,
    pub last_submit: Option<PtyInputObservation>,
    pub last_insert: Option<PtyInputObservation>,
    pub last_control_response: Option<PtyInputObservation>,
    pub funnel: super::input_funnel::InputFunnel,
}

/// Which [`PtyInputSlots`] field one observation lands in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputSlot {
    Write,
    Submit,
    Insert,
    ControlResponse,
}

impl InputSlot {
    fn funnel_kind(self) -> super::input_funnel::InputKind {
        use super::input_funnel::InputKind;
        match self {
            Self::Write => InputKind::Write,
            Self::Submit => InputKind::Submit,
            Self::Insert => InputKind::Insert,
            Self::ControlResponse => InputKind::ControlResponse,
        }
    }
}

impl PtyInputSlots {
    /// The most recent of the INPUT slots (write, submit, insert), whichever
    /// choke point it came from. `last_control_response` is never input and
    /// never considered. On a tie the later-listed slot wins (insert over
    /// submit over write), as submit over write always did.
    pub fn latest(&self) -> Option<&PtyInputObservation> {
        [&self.last_write, &self.last_submit, &self.last_insert]
            .into_iter()
            .flatten()
            .fold(None, |best: Option<&PtyInputObservation>, o| match best {
                Some(b) if b.at > o.at => Some(b),
                _ => Some(o),
            })
    }
}

/// Does `data` consist SOLELY of terminal control-response sequences — bytes a
/// terminal emulator writes by itself, in answer to a query or because it was
/// asked to report something, never what a person typed or clicked?
///
/// Recognized, each as a complete sequence, in any concatenation:
///
/// - focus reports `ESC [ I` / `ESC [ O`;
/// - reports that the mouse moved while no button was held
///   ([`is_hover_report`]). Claude Code asks for them, so a pointer on its way
///   to somewhere else sends dozens to every pane it crosses;
/// - CSI reports by final byte: `c` (primary/secondary/tertiary device
///   attributes, e.g. `ESC [ ? 1 ; 2 c`, `ESC [ > 0 ; 276 ; 0 c`), `n` (device
///   status), `R` with two parameters (cursor position, including the `?` DEC
///   form), `y` behind a `$` intermediate (DECRQM mode report), `t` (window
///   reports), and `u` behind a `?` (keyboard-protocol flags report);
/// - OSC replies `ESC ] … BEL` or `ESC ] … ESC \` (colour and clipboard
///   queries);
/// - DCS replies `ESC P … ESC \` (DECRQSS, XTGETTCAP).
///
/// Everything else is input: arrows, function and editing keys (`A`–`D`, `H`,
/// `F`, `Z`, `~` finals), bracketed-paste markers, mouse buttons, the wheel and
/// dragging, and any printable or control byte. A chunk mixing a reply with anything else is
/// input. One known ambiguity is accepted: some terminals encode a MODIFIED F3
/// as `ESC [ 1 ; <mod> R`, the shape of a cursor-position report; misreading
/// that one key as a reply costs at worst a phantom-turn warn line, while
/// counting every real report as input would silence the detector.
pub fn is_terminal_control_response(data: &[u8]) -> bool {
    const ESC: u8 = 0x1b;
    const BEL: u8 = 0x07;
    if data.is_empty() {
        return false;
    }
    let mut i = 0;
    while i < data.len() {
        if data[i] != ESC || i + 1 >= data.len() {
            return false;
        }
        match data[i + 1] {
            b'[' => {
                // CSI: parameter bytes 0x30–0x3F, intermediates 0x20–0x2F,
                // one final 0x40–0x7E.
                let start = i + 2;
                let mut j = start;
                while j < data.len() && (0x30..=0x3f).contains(&data[j]) {
                    j += 1;
                }
                let params = &data[start..j];
                let inter_start = j;
                while j < data.len() && (0x20..=0x2f).contains(&data[j]) {
                    j += 1;
                }
                let intermediates = &data[inter_start..j];
                let Some(&fin) = data.get(j) else {
                    return false;
                };
                if !(0x40..=0x7e).contains(&fin) {
                    return false;
                }
                let is_reply = match fin {
                    b'I' | b'O' => params.is_empty() && intermediates.is_empty(),
                    b'c' | b'n' | b't' => intermediates.is_empty(),
                    b'R' => {
                        intermediates.is_empty()
                            && params
                                .strip_prefix(b"?")
                                .unwrap_or(params)
                                .split(|b| *b == b';')
                                .filter(|p| !p.is_empty())
                                .count()
                                >= 2
                    }
                    b'y' => intermediates == b"$",
                    b'u' => intermediates.is_empty() && params.first() == Some(&b'?'),
                    b'M' => intermediates.is_empty() && is_hover_report(params),
                    _ => false,
                };
                if !is_reply {
                    return false;
                }
                i = j + 1;
            }
            b']' | b'P' => {
                // OSC (BEL or ST terminated) / DCS (ST terminated).
                let osc = data[i + 1] == b']';
                let mut j = i + 2;
                loop {
                    match data.get(j) {
                        None => return false,
                        Some(&BEL) if osc => {
                            j += 1;
                            break;
                        }
                        Some(&ESC) if data.get(j + 1) == Some(&b'\\') => {
                            j += 2;
                            break;
                        }
                        Some(_) => j += 1,
                    }
                }
                i = j;
            }
            _ => return false,
        }
    }
    true
}

/// Are these the parameters of a mouse report (`< button ; column ; row`) that
/// says that the pointer moved with no button held? In the button number 32 stands
/// for a movement, 3 in the lowest two bits for no button, and 4, 8 and 16 for the
/// keys Shift, Alt and Ctrl.
fn is_hover_report(params: &[u8]) -> bool {
    let Some(report) = params.strip_prefix(b"<") else {
        return false;
    };
    let button = report.split(|b| *b == b';').next();
    let button = button.and_then(|digits| std::str::from_utf8(digits).ok()?.parse::<u32>().ok());
    button.is_some_and(|button| button & !(4 | 8 | 16) == 32 | 3)
}

/// The first 8 hex chars of `HMAC-SHA256(key, body)` under a per-process random
/// key ([`submit_log_hash_key`]) — enough to tell two submits of the same body
/// apart from two different ones within one runner's log, without the body
/// entering the log.
///
/// Keyed, not a plain `sha256` prefix: submit bodies are often SHORT (`yes`,
/// `continue`, a slash command), and an unkeyed 32-bit prefix of a short body is
/// recoverable from the log by hashing a dictionary of candidates. A key that
/// never leaves the process makes that search impossible; the cost is that the
/// value is comparable only within one runner process, never across restarts or
/// against a hash computed elsewhere — match a transcript turn by its
/// `body_bytes` and time instead.
fn short_body_hash(body: &str) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<sha2::Sha256> as Mac>::new_from_slice(submit_log_hash_key())
        .expect("HMAC accepts a key of any length");
    mac.update(body.as_bytes());
    let digest = mac.finalize().into_bytes();
    hex::encode(&digest[..4])
}

/// The per-process random HMAC key behind [`short_body_hash`], drawn once.
fn submit_log_hash_key() -> &'static [u8; 32] {
    static KEY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    KEY.get_or_init(rand::random)
}

/// Pure line-assembly core of the typed-input observer
/// ([`TerminalSession::observe_input`]): walk one chunk of raw keystroke
/// bytes, mutating the per-terminal line buffer, and return any lines this
/// chunk completed (CR/LF-submitted, non-blank). Heuristic by design:
/// backspace/DEL pop one char, printable ASCII accumulates, control bytes
/// and non-ASCII are dropped. Capped at 4 KiB so a pathological no-newline
/// stream (e.g. a huge paste) can't grow unbounded.
fn consume_input_bytes(buf: &mut String, data: &[u8]) -> Vec<String> {
    let mut completed: Vec<String> = Vec::new();
    for &b in data {
        match b {
            // CR or LF — submit the line.
            0x0D | 0x0A => {
                if !buf.trim().is_empty() {
                    completed.push(std::mem::take(buf));
                } else {
                    buf.clear();
                }
            }
            // Backspace / DEL — approximate edit handling.
            0x08 | 0x7F => {
                buf.pop();
            }
            // Printable ASCII (incl. space).
            0x20..=0x7E => buf.push(b as char),
            _ => {}
        }
    }
    if buf.len() > 4096 {
        buf.clear();
    }
    completed
}

/// What [`TerminalSession::apply_identity_seam`] settled for one PTY child.
///
/// A named struct rather than a bare tuple: the second field is a THREE-state
/// verdict whose arms are easy to swap at a call site, and `(String, _)` gives a
/// reader nothing to check that against.
///
/// Plan: `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`.
struct IdentitySeamOutcome {
    /// The session id this PTY child runs under — pinned at spawn, never
    /// fail-open, and the key the coord registration that follows uses.
    pinned_session_id: String,
    /// What this session's coord-mcp provisioning actually did. The seam is the
    /// only place that knows, and the briefing rendered right after it gates the
    /// memory clause on exactly this value.
    coord_mcp: crate::coord_mcp::CoordMcpDelivery,
    /// What `<cwd>/.claude/` served this session, measured once here by the
    /// bounded [`crate::served_corpus::probe`] so the zero-I/O briefing render
    /// right after the seam can carry its `[served-corpus: …]` header line.
    served: crate::served_corpus::ServedCorpus,
    /// The `--settings` carrier the seam materialized and exported as
    /// `QONTINUI_CLAUDE_HOOK_SETTINGS`, or `None` when materialization failed.
    /// Feeds [`TerminalSession::permission_request_hook`] for the shim path.
    hook_carrier: Option<std::path::PathBuf>,
    /// The identity shim dir the seam put at the head of the child PATH, when
    /// it materialized one. The install-intercept seam that runs after it
    /// rebuilds the child PATH and must keep this dir ([`compose_child_path`]).
    identity_dir: Option<std::path::PathBuf>,
}

/// What the waiter thread knows when a pane's process exits, handed to the
/// on-exit hook ([`TerminalSession::set_on_exit`]) and frozen on the session
/// ([`TerminalSession::exit_snapshot`]).
///
/// `close_requested` is the close intent's verdict ([`CloseIntent`]): a
/// runner-initiated close (tab close, remote close, `close_all`) recorded
/// [`CloseIntent::RunnerKill`] before its kill, so the exit is the kill's,
/// not the agent's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PaneExitFacts {
    /// The pane's real exit code; `None` when the wait failed.
    pub code: Option<i32>,
    /// A runner-initiated close caused this exit.
    pub close_requested: bool,
}

impl PaneExitFacts {
    /// The AGENT's exit code — `None` when the runner's own kill ended the
    /// process (see [`on_exit_hook_code`]) or no status was observed.
    pub fn agent_exit_code(self) -> Option<i32> {
        on_exit_hook_code(self.code, self.close_requested)
    }
}

/// Process-wide bind order for [`TerminalSession::coord_binding`]: every
/// coord bind takes the next value, so "bound later" is a total order even
/// between binds in the same clock tick.
static COORD_BIND_SEQ: AtomicU64 = AtomicU64::new(0);

/// Why the runner is closing a pane, recorded on the session BEFORE the close
/// acts on the pane's process — the ONE classifier the waiter reads when its
/// `wait` settles (plan
/// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
/// D3). It replaced an `is_alive` swap, which could only say "the runner got
/// there first" and so had no way to say "the runner DETACHED".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CloseIntent {
    /// No close was started: a settled `wait` is the process's own exit.
    None = 0,
    /// The runner killed (or is closing after the exit of) the pane: the exit
    /// code is the kill's, not the agent's.
    RunnerKill = 1,
    /// The runner DETACHED the pane from its PTY holder: the settled `wait` is
    /// the detach, the process is still running, and NOTHING exit-shaped may
    /// follow from it.
    Handoff = 2,
}

impl CloseIntent {
    fn load(slot: &AtomicU8) -> Self {
        match slot.load(Ordering::SeqCst) {
            1 => CloseIntent::RunnerKill,
            2 => CloseIntent::Handoff,
            _ => CloseIntent::None,
        }
    }

    /// SeqCst, and always BEFORE the act it announces (the kill, the
    /// release): the waiter that wakes on that act must see it.
    fn store(self, slot: &AtomicU8) {
        slot.store(self as u8, Ordering::SeqCst);
    }
}

/// How [`TerminalSession::close_inner`] treats the pane's process — one close
/// body for every kind, so the kill, post-exit and handoff paths cannot drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseKind {
    /// End the process tree.
    Kill,
    /// The process already exited on its own (`close_after_graceful_exit`):
    /// no kill, every other teardown step.
    AlreadyExited,
    /// Detach a holder-backed pane and leave its process running for the next
    /// runner to adopt. A pane with no live holder (a `LocalPty`) is closed as
    /// [`CloseKind::Kill`].
    Handoff,
}

/// What a handoff close did to one pane — what
/// `TerminalManager::close_all(_, CloseMode::Handoff)` counts in its summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffOutcome {
    /// Detached, the holder took the detach: the process survives.
    Detached { holder_pid: u32 },
    /// Detached, but the holder shares the runner's unit cgroup and dies with
    /// it (D4): reported KILLED, never survivable.
    KilledUnprotected { holder_pid: u32, reason: String },
    /// Released, but the holder did not take the detach within its budget —
    /// it may survive; the next boot sweep decides (D4).
    Unconfirmed { holder_pid: u32, reason: String },
    /// No holder: an in-process pane, killed exactly as by a normal close.
    KilledInProcess,
}

impl HandoffOutcome {
    /// The reason a [`Self::KilledUnprotected`] pane carries.
    pub const UNPROTECTED_CGROUP: &'static str = "unprotected_cgroup";
}

/// The side effects the waiter thread runs when a pane's process EXITS —
/// everything except the coord-close hook, which lives on the session
/// ([`TerminalSession::set_on_exit`]). Behind a trait so the handoff guard
/// (D3) is tested without a Tauri `AppHandle`.
pub(crate) trait WaiterEffects: Send {
    /// The exit as a failure SIGNAL for the AI session the pane hosted,
    /// classified and acted on by the one recovery table
    /// ([`crate::session::failure_recovery::report_pty_exit`]).
    fn report_failure(
        &self,
        terminal_id: &str,
        runner_initiated: bool,
        exit: &crate::session::failure_recovery::PtyExit<'_>,
    );
    /// The Tauri `terminal-exit` event plus its WS re-broadcast.
    fn emit_exit(&self, terminal_id: &str, code: Option<i32>, end_offset: u64);
    /// Settle unseen review notes `unknown`.
    fn settle_review_notes(&self, terminal_id: &str);
    /// The mobile "exited" push.
    fn push_mobile_exited(&self, terminal_id: &str, title: &str, code: Option<i32>);
    /// The clean-exit pop-out window close.
    fn close_pop_out_if_empty(&self, terminal_id: &str, code: Option<i32>);
    /// Tier 2 (plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// Phase 6, D11): the pane ended because its PTY HOLDER was lost. Hand
    /// the session it hosted back for a `--resume` relaunch
    /// ([`crate::terminal::holder_relaunch::on_holder_lost`]). Called while the
    /// pane still reads alive; the returned decision starts once it does not.
    fn relaunch_after_holder_loss(
        &self,
        terminal_id: &str,
        reported: Option<crate::terminal::session_start_sideband::SessionStartReport>,
        loss: crate::terminal::pane_io::HolderLoss,
    ) -> Option<crate::terminal::holder_relaunch::StartDecision>;
}

/// Production [`WaiterEffects`].
struct TauriWaiterEffects {
    app: AppHandle,
}

impl WaiterEffects for TauriWaiterEffects {
    fn report_failure(
        &self,
        terminal_id: &str,
        runner_initiated: bool,
        exit: &crate::session::failure_recovery::PtyExit<'_>,
    ) {
        crate::session::failure_recovery::report_pty_exit(terminal_id, runner_initiated, exit);
    }
    fn emit_exit(&self, terminal_id: &str, code: Option<i32>, end_offset: u64) {
        TauriExitSink { app: &self.app }.emit_exit(terminal_id, code, end_offset);
    }
    fn settle_review_notes(&self, terminal_id: &str) {
        // Fire-and-forget; never `confirmed` on a guess.
        crate::mcp::session_review::settle_on_terminal_exit(
            self.app.clone(),
            terminal_id.to_string(),
        );
    }
    fn push_mobile_exited(&self, terminal_id: &str, title: &str, code: Option<i32>) {
        crate::commands::workflow_events::emit_terminal_exited(terminal_id, title, code);
    }
    fn close_pop_out_if_empty(&self, terminal_id: &str, code: Option<i32>) {
        if let Some(assignments) = tauri::Manager::try_state::<
            std::sync::Arc<crate::window_assignments::WindowAssignments>,
        >(&self.app)
        {
            crate::commands::terminal_windows::auto_close_owner_window_if_empty(
                &self.app,
                assignments.inner(),
                terminal_id,
                code,
            );
        }
    }
    fn relaunch_after_holder_loss(
        &self,
        terminal_id: &str,
        reported: Option<crate::terminal::session_start_sideband::SessionStartReport>,
        loss: crate::terminal::pane_io::HolderLoss,
    ) -> Option<crate::terminal::holder_relaunch::StartDecision> {
        // Gated inside on no live process still hosting it.
        crate::terminal::holder_relaunch::on_holder_lost(&self.app, terminal_id, reported, loss)
    }
}

/// Everything the waiter thread reads and writes once `wait` settles — the
/// same `Arc`s the session holds. Built in `spawn_with_io` before the session
/// exists, and (in tests) from a built session ([`TerminalSession::waiter`]).
struct Waiter {
    id: TerminalId,
    title: String,
    alive: Arc<AtomicBool>,
    exit_code: Arc<Mutex<Option<i32>>>,
    exit_snapshot: Arc<Mutex<Option<(PaneExitFacts, std::time::Instant)>>>,
    coord_session_id: Arc<Mutex<Option<uuid::Uuid>>>,
    on_exit: Arc<Mutex<Option<Box<dyn Fn(uuid::Uuid, PaneExitFacts) + Send + Sync>>>>,
    close_intent: Arc<AtomicU8>,
    io: Arc<dyn PaneIo>,
    /// The PTY-reported SessionStart id + argv ([`TerminalSession::session_start_report`]),
    /// read when the pane's holder is lost to pick the session to relaunch.
    session_start_report:
        Arc<Mutex<Option<crate::terminal::session_start_sideband::SessionStartReport>>>,
    /// The AI CLI the pane's own child IS; empty for a shell or remote pane.
    pane_cli: crate::session::failure_recovery::PaneCliCell,
    /// The rendered screen, read at exit for an AI-CLI child's failure text.
    grid: Arc<Mutex<Grid>>,
    /// When the pane's child started (its lifetime is the exit's evidence).
    started: Instant,
    /// Ends when the page has heard of the terminal ([`TerminalSession::take_unannounced`]).
    announced: std::sync::mpsc::Receiver<()>,
    /// Ends when the reader thread has read and sent the last of the output.
    all_read: std::sync::mpsc::Receiver<()>,
    /// How much output there was.
    produced: Arc<AtomicU64>,
}

/// How long an exit waits for the end of the output. A program in the background
/// can keep the terminal open.
const LAST_OUTPUT_WAIT: Duration = Duration::from_millis(200);

/// What [`Waiter::settled`] concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaiterVerdict {
    /// The process exited; every exit-time side effect ran.
    Exited,
    /// The pane was handed off: the process is still running in its holder,
    /// and nothing exit-shaped ran.
    HandedOff,
}

impl Waiter {
    /// Block for the pane's whole life on `wait`, then settle it.
    fn run(self, effects: &dyn WaiterEffects) -> WaiterVerdict {
        let waited = self.io.wait();
        self.settled(waited, effects)
    }

    /// The waiter's body once `wait` returned `waited`.
    ///
    /// The close intent is read FIRST (D3). A `Handoff` settle is the detach,
    /// whatever value `wait` carries: the coord session mirror must stay
    /// active, review notes unsettled, no mobile push, no pop-out close, no
    /// exit event — the process is alive in its holder and the next runner
    /// adopts it. The exit code and snapshot are left unset too: there was
    /// no exit to record.
    fn settled(&self, waited: Result<i32, String>, effects: &dyn WaiterEffects) -> WaiterVerdict {
        let intent = CloseIntent::load(&self.close_intent);
        // Only while the pane still reports a holder that took the handoff:
        // a holder that died (or a child that exited) under the handoff is a
        // REAL exit, and falls through to the exit path — as a runner-initiated
        // one, since the runner's close is what this settle answers.
        if intent == CloseIntent::Handoff {
            if let Some(h) = self.io.holder_handoff() {
                self.alive.store(false, Ordering::SeqCst);
                info!(
                    terminal_id = %self.id,
                    holder_pid = h.holder_pid,
                    child_pid = h.child_pid,
                    "terminal handed off — process left running in holder {}",
                    h.holder_pid
                );
                return WaiterVerdict::HandedOff;
            }
            warn!(
                terminal_id = %self.id,
                settled = ?waited,
                "a handoff close's pane no longer reports a live holder — treating the settle \
                 as the process's exit"
            );
        }

        // The reader stops at its next look once `is_alive` is cleared below.
        let _ = self.all_read.recv_timeout(LAST_OUTPUT_WAIT);

        let code = match waited {
            Ok(code) => Some(code),
            Err(e) => {
                warn!(terminal_id = %self.id, error = %e, "Failed to wait on child process");
                None
            }
        };
        // Record the exit code BEFORE clearing `is_alive`. The other order
        // left a window in which a refused write reported "exited with code
        // unknown" for a code that was already known.
        if let Ok(mut ec) = self.exit_code.lock() {
            *ec = code;
        }
        // A lost holder's pane is held BEFORE `is_alive` clears, and its
        // decision starts after: see `holder_relaunch::on_holder_lost`. A pane
        // the runner itself closed has nothing to relaunch.
        let start_relaunch = if intent == CloseIntent::RunnerKill {
            None
        } else {
            crate::terminal::holder_relaunch::after_pane_exit(
                self.io.as_ref(),
                &self.session_start_report,
                |loss, reported| effects.relaunch_after_holder_loss(&self.id, reported, loss),
            )
        };
        self.alive.store(false, Ordering::SeqCst);
        // A runner-initiated close recorded its intent before its kill — in
        // which case the exit code is the KILL's, not the agent's (see
        // `on_exit_hook_code`).
        let exit_facts = PaneExitFacts {
            code,
            close_requested: intent != CloseIntent::None,
        };
        if let Ok(mut snap) = self.exit_snapshot.lock() {
            *snap = Some((exit_facts, std::time::Instant::now()));
        }

        info!(terminal_id = %self.id, exit_code = ?code, "Terminal process exited");

        // A program can end while its terminal is still being opened. Nobody
        // hears of the end before the page has heard of the terminal: it would
        // not know the id, and then show a running terminal for good.
        let _ = self.announced.recv();

        // Tier 2 (plan Phase 6, D11): the pane ended because its PTY HOLDER
        // was lost — not because its child exited, a close killed it, or the
        // runner detached. Hand the session it hosted back for a `--resume`
        // relaunch, gated on no live process still hosting it (or tell the
        // operator why not).
        if let Some(start) = start_relaunch {
            start();
        }

        // The exit is a failure SIGNAL for the AI session this pane hosted
        // (plan 2026-09-20-ai-session-handling-is-claude-shaped, Phase 7).
        // Reported BEFORE the exit notice below, because the frontend closes
        // the session's lifecycle row on that notice and the recovery needs
        // the row. Not for a lost holder: `relaunch_after_holder_loss` above
        // owns that session, and a second `--resume` would fork it.
        if self.io.holder_loss().is_none() {
            // The screen is read only for an AI-CLI child: a resumed CLI that
            // failed says so there (its resume-failure marker).
            let pane_cli = self.pane_cli.get();
            let screen = pane_cli
                .and_then(|_| self.grid.lock().ok().map(|g| g.text_snapshot().text))
                .unwrap_or_default();
            effects.report_failure(
                &self.id,
                exit_facts.close_requested,
                &crate::session::failure_recovery::PtyExit {
                    code,
                    provider: pane_cli.map(|c| c.provider.as_str()),
                    resumed: pane_cli.is_some_and(|c| c.resumed),
                    lifetime: self.started.elapsed()
                        + pane_cli.map(|c| c.ran_before).unwrap_or_default(),
                    screen: &screen,
                },
            );
        }

        // "The child process ended" — the Tauri event plus its WS
        // re-broadcast. NOT the only notice a pane sends: the tear-down path
        // sends a second one when the SESSION goes away, which is a different
        // fact and the one that makes the webview drop the tab. See
        // `terminal::exit_notice`.
        effects.emit_exit(&self.id, code, self.produced.load(Ordering::Relaxed));

        // Review notes sent into this pane and not yet seen arriving in its
        // transcript can no longer arrive: settle them `unknown`.
        effects.settle_review_notes(&self.id);

        // Push notification for mobile (fire-and-forget)
        effects.push_mobile_exited(&self.id, &self.title, code);

        // R1 — close the coord session mirror the instant the PTY process
        // exits, instead of letting it linger `active` until coord's own
        // stale→closed watcher reaps it (the runner no longer self-closes
        // abandoned sessions; see coord_sync plan A3). Read the coord id +
        // hook populated after registration; if the terminal was never wired
        // into coord there's simply nothing to do. The hook calls
        // `SessionRegistry::close_by_id`, which is idempotent.
        let coord_id = self.coord_session_id.lock().ok().and_then(|slot| *slot);
        if let Some(coord_id) = coord_id {
            if let Ok(slot) = self.on_exit.lock() {
                if let Some(cb) = slot.as_ref() {
                    debug!(
                        terminal_id = %self.id,
                        coord_session = %coord_id,
                        "terminal exit — closing coord session mirror"
                    );
                    cb(coord_id, exit_facts);
                }
            }
        }

        // P1 (close-on-clean-exit): on a CLEAN exit only, close the owning
        // `term-N` pop-out window iff this was its last live session. A
        // non-zero / unknown exit stays visible (honesty). Guarded inside the
        // helper.
        effects.close_pop_out_if_empty(&self.id, code);
        WaiterVerdict::Exited
    }
}

/// A single PTY-backed terminal session.
pub struct TerminalSession {
    /// Unique identifier for this terminal.
    id: TerminalId,
    /// Display title: the spawn-time name, immutable after spawn. The OSC-0/2
    /// title the child emits does NOT land here — it is
    /// [`Self::activity_title`] (plan
    /// `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`, D3).
    title: String,
    /// The child's current-activity title: the latest OSC-0/2 string the
    /// frontend's xterm.js `onTitleChange` relayed through
    /// `terminal_set_title` (e.g. Claude Code's "Fix Phase 5b round 11").
    /// `None` until the child emits one. Runtime-only: never persisted into
    /// the lifecycle record, whose `title` names the conversation (D3).
    activity_title: Arc<Mutex<Option<String>>>,
    /// Working directory the shell was started in.
    working_dir: String,
    /// Which terminal page this session belongs to. Mutated post-spawn by
    /// [`Self::set_page`] (the `POST /terminals/{id}/move` surface routes
    /// through `TerminalManager::set_page` to here), so it mirrors `title`'s
    /// `Arc<Mutex<String>>` shape rather than a frozen spawn-time `String`.
    page_id: Arc<Mutex<String>>,
    /// Thread-safe writer into the pane (PTY stdin today).
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    /// What people typed that is not written yet ([`Self::type_input`]).
    typed: TypedInput<PtyWriteCaller>,
    /// The byte source behind this pane — resize, kill, release. Shared with
    /// the waiter thread, which blocks on [`PaneIo::wait`].
    io: Arc<dyn PaneIo>,
    /// Flow control over the pane's source (Phase 5) — see [`WireFlow`].
    wire_flow: Arc<WireFlow>,
    /// Child process PID.
    child_pid: Option<u32>,
    /// Current terminal dimensions (atomic for lock-free resize from &self).
    cols: AtomicU16,
    rows: AtomicU16,
    /// Whether the shell process is still alive.
    is_alive: Arc<AtomicBool>,
    /// Why the runner is closing this pane — [`CloseIntent`] as a `u8`, shared
    /// with the waiter, which reads it to classify a settled `wait`.
    close_intent: Arc<AtomicU8>,
    /// How a handoff close observes whether this pane's holder survives the
    /// runner's stop — `holder_census::holder_protection` (the live holder's
    /// cgroup, the same reading `/restart-readiness` makes, so an ADOPTED pane
    /// is classified as truly as a freshly spawned one). A test substitutes it.
    protection_probe: fn(u32) -> crate::session::tracking_health::HolderProtection,
    /// Exit code (set when process exits).
    exit_code: Arc<Mutex<Option<i32>>>,
    /// The exit facts FROZEN by the waiter as the process ended, with that
    /// instant: the code and whether a runner-initiated close caused the exit
    /// ([`CloseIntent`]). Readers that come AFTER the
    /// exit — the continuation reaper above all — read this snapshot, so a dead
    /// tab the operator closes later still reads as the crash it was (plan
    /// `2026-10-01-a-lost-gate-continuation-is-never-re-delivered`).
    exit_snapshot: Arc<Mutex<Option<(PaneExitFacts, std::time::Instant)>>>,
    /// Handle to the reader thread (for join on cleanup).
    reader_join: Mutex<Option<thread::JoinHandle<()>>>,
    /// Handle to the waiter thread (for join on cleanup).
    waiter_join: Mutex<Option<thread::JoinHandle<()>>>,
    /// Held until the page has heard of this terminal; the waiter tells nobody
    /// of the exit before. See [`Self::take_unannounced`].
    unannounced: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    /// Bytes received by the frontend (for flow control).
    bytes_sent: Arc<AtomicU64>,
    bytes_acked: Arc<AtomicU64>,
    /// The place in the output up to which a pane has parsed it, and so has
    /// answered what the program asked the terminal. See [`Self::note_parsed`].
    parsed_through: AtomicU64,
    /// True when the reader skipped at least one webview emission while the
    /// [`EmissionGate`] was paused and no resume-marker has been sent yet.
    /// Read + cleared by [`Self::ack`]: once acks bring the gap back under
    /// the LOW watermark, a zero-length marker event stamped at the current
    /// produced offset is emitted so the frontend's offset-gap detection
    /// triggers a scrollback-ring resync — without it, a burst that ENDS
    /// while emission is paused would leave the pane stale forever (no
    /// further chunk arrives to reveal the gap).
    emission_skipped: Arc<AtomicBool>,
    /// Phase 5 (A4 backend half) — how much webview service this session is
    /// entitled to, merged across every window that reports on it. Read by the
    /// reader thread on every chunk (one relaxed atomic load); written by
    /// `terminal_set_visibility` on layout changes only.
    visibility: Arc<VisibilityState>,
    /// The open webview window of whichever tier is holding: `background`
    /// always, and `unwatched` too once the operator configures a cadence for
    /// it. One buffer, not one per tier — the tier can change with bytes still
    /// in it, which is why the spacing is resolved per flush from the CURRENT
    /// tier ([`hold_interval`]) rather than fixed when the window opened.
    ///
    /// Chunks accumulate here since the last flush, and are drained by the
    /// reader thread on the next chunk, by the visibility sweeper when the
    /// session went quiet mid-window, or by the reader's exit flush. The mutex
    /// is also the serialization point for this session's webview emission,
    /// which is what keeps held bytes ahead of anything emitted after a tier
    /// change.
    background_hold: Arc<Mutex<BackgroundHold>>,
    /// Flush spacing for the `background` tier, resolved once at spawn from
    /// `settings.performance` (many-sessions plan Phase 8). Read by the
    /// sweeper's quiet-tail flush; the reader thread carries its own copy.
    background_flush_interval: Duration,
    /// Flush spacing for the `unwatched` tier, or `None` (the stock default)
    /// when that tier emits nothing to the webview at all. `Some` turns
    /// [`Self::emit_activity_digest_if_due`] off for this session — the page
    /// tap is then feeding tracking from real output and a digest would
    /// double-count the activity sparkline.
    unwatched_flush_interval: Option<Duration>,
    /// Cadence gate for the `terminal-activity` digest that feeds state
    /// tracking while this session is `unwatched`.
    activity_digest: Arc<Mutex<ActivityDigestState>>,
    /// Ring buffer of recent raw PTY output for reconnection.
    scrollback_buffer: Arc<Mutex<VecDeque<u8>>>,
    /// Monotonic counter of all bytes ever produced by the PTY.
    total_bytes_produced: Arc<AtomicU64>,
    /// Monotonic counter of grid mutations, bumped AFTER the mutation is
    /// visible (see [`advance_grid`] and [`Self::resize`]). This — not
    /// `total_bytes_produced` — is what the periodic grid scanners gate on;
    /// see the `terminal::scan_gate` module docs for why the ordering is
    /// load-bearing.
    grid_generation: Arc<AtomicU64>,
    /// The last state-bearing OSC 9999 agent-status payload this pane reported
    /// and when it arrived. Written by the reader thread
    /// ([`crate::terminal::agent_status_sideband::dispatch`]); read by wind-down
    /// eligibility through [`Self::last_agent_status`].
    agent_status_last: Arc<Mutex<Option<ObservedAgentState>>>,
    /// The latest OSC 9999 `session_start` report this pane's PTY carried —
    /// the provider session id (and launch argv) its `SessionStart` hook
    /// wrote (plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// Phase 6 / D11). Written by the reader thread
    /// ([`crate::terminal::session_start_sideband::dispatch`]); read by the
    /// waiter when the pane's PTY holder is lost, to pick the session to
    /// relaunch ([`crate::terminal::holder_relaunch`]).
    session_start_report:
        Arc<Mutex<Option<crate::terminal::session_start_sideband::SessionStartReport>>>,
    /// Grid-idle continuity for wind-down: extends an idle window only while the
    /// grid generation has not moved between observations
    /// ([`qontinui_runner_lib::wind_down::GridIdleTracker`]).
    grid_idle_tracker: Mutex<qontinui_runner_lib::wind_down::GridIdleTracker>,
    /// Since when THIS process has seen the screen unchanged — the per-process
    /// floor of the wind-down grace clock
    /// ([`qontinui_runner_lib::wind_down::ScreenQuietTracker`]). A pane adopted
    /// after a runner start gets a fresh one, so its window starts here.
    screen_quiet_tracker: Mutex<qontinui_runner_lib::wind_down::ScreenQuietTracker>,
    /// Unix timestamp in milliseconds when the session was created.
    created_at: u64,
    /// Broadcast channel for HTTP/SSE subscribers to receive base64-encoded output chunks.
    output_tx: broadcast::Sender<String>,
    /// Server-side cell grid produced by the VT parser tee in the reader thread.
    grid: Arc<Mutex<Grid>>,
    /// Coord-native session id, set after `register_external_with_lineage()` wires this
    /// terminal into the coordinator's session plane. `None` until wired;
    /// read by `terminal_close` so it can close the coord mirror.
    coord_session_id: Arc<Mutex<Option<uuid::Uuid>>>,
    /// When `coord_session_id` was last bound, as a process-wide monotonic
    /// sequence ([`COORD_BIND_SEQ`]); `0` until bound. Lets
    /// `TerminalManager::coord_session_id_for_pinned` pick the most recently
    /// bound of several live panes pinned to one harness id (a respawn or
    /// account migration whose old pane has not closed yet).
    coord_bound_seq: AtomicU64,
    /// The wall-clock instant `coord_session_id` was last bound, in unix
    /// MILLISECONDS (the unit of a lifecycle record's `finished_at`); `0`
    /// until bound. Stamped beside [`Self::coord_bound_seq`] — the sequence
    /// orders binds, this dates them — so the registrar's pane-row owner can
    /// say when a pin's ownership of the row began (plan
    /// `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-a-live-pane-has-replaced`).
    coord_bound_at_ms: std::sync::atomic::AtomicI64,
    /// The `claude --name` this session was spawned with (runner-spawned
    /// continuations only). Immutable once set; surfaced to the webview as the
    /// tab's `spawnName` (shared `TerminalInfo` is schema-owned and carries no
    /// such field, so it travels beside it like `sessionIdsByTerminal`).
    spawn_name: std::sync::OnceLock<String>,
    /// Whether this terminal was handed a carrier that registers the
    /// `PermissionRequest` hook (plan
    /// `2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch`
    /// D7), served beside `TerminalInfo` on `GET /terminals` as
    /// `permissionRequestHook`. Set once, by [`Self::spawn`]; unset (an adopted
    /// holder pane, a remote mirror, a test fixture) reads `absent`.
    permission_request_hook:
        std::sync::OnceLock<crate::session::claude_hook::PermissionRequestHook>,
    /// What backs this pane's PTY (plan
    /// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`
    /// D7): a holder, or an in-process PTY and WHY. Set once, by [`Self::spawn`]
    /// and by the manager's holder adoption; unset for a remote mirror (the
    /// holder question is about the session's own device) and a test fixture.
    holder_state: std::sync::OnceLock<crate::terminal::daemon_pane_io::HolderState>,
    /// The per-spawn nonce this terminal's child carries as
    /// `QONTINUI_PERMREQ_NONCE`, once [`Self::spawn`] registered it as the
    /// terminal's grant (`session::permission_accept`). `Drop` forgets the
    /// grant only while it is still this nonce's.
    permission_request_nonce: std::sync::OnceLock<String>,
    /// R1 (session-lifecycle-cleanup) — best-effort hook invoked by the
    /// waiter thread the instant the backing PTY process exits. Wired by
    /// `terminal_create` alongside [`Self::set_coord_session_id`]: it
    /// closes the coord session mirror for `coord_session_id` so a process
    /// that dies (operator types `exit`, shell crashes, etc.) doesn't leave
    /// a ghost `active` row on the dashboard until coord's own stale→closed
    /// watcher reaps it (the runner no longer self-closes abandoned
    /// sessions; see coord_sync plan A3). Held in a shared
    /// slot so the already-spawned waiter thread can read it once the
    /// registration completes; cloned into the waiter at spawn time.
    /// Idempotent against the frontend `terminal_close` path because
    /// `SessionRegistry::close_by_id` is itself idempotent.
    /// Widened from `Fn(uuid::Uuid)` to also carry the exit code (plan
    /// `2026-08-27-operator-touch-observation-runner-emitter` §2b/§2c,
    /// Phase B2): the coord-close callback still receives the coord session
    /// id, and now also the PTY's real exit code (recovered by the §2b
    /// `pane_io` fix), which the `session_exit` operator-touch trigger needs
    /// and which the low-level waiter thread has no other route to hand to
    /// its callers.
    on_exit: Arc<Mutex<Option<Box<dyn Fn(uuid::Uuid, PaneExitFacts) + Send + Sync>>>>,
    /// Phase 2 of `plans/2026-05-28-isolate-session-edit-work-in-worktrees.md`.
    /// When the session declared edit intent on a registered repo and
    /// `worktree_mode_enabled()` was true at spawn time, this carries
    /// the allocated `IsolatedEditContext`. The context's `Drop` impl
    /// stops the heartbeat task and fires a best-effort claim release;
    /// `close()` clears the slot first so release fires before PTY
    /// teardown.
    isolated_edit_ctx:
        Arc<Mutex<Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>>>,
    /// App handle, retained so the typed-input observer
    /// ([`Self::observe_input`]) can dispatch its effects (coord warning
    /// event; lifecycle-store registration + bypass event of the typed
    /// claude resume sniff) off the PTY write path.
    /// `None` only in unit-test fixtures that don't drive a real app.
    app_handle: Option<AppHandle>,
    /// The harness session id the identity seam pinned this PTY child to
    /// (`QONTINUI_PINNED_SESSION_ID`) — adopted from an explicit `--session-id`
    /// / `--resume` in the spawn argv, else minted at spawn. Frozen: it is the
    /// id a `claude` started in this terminal runs under, and what the coord
    /// session row is registered under (`commands::terminal`), so coord's
    /// scoped `coord_report_status(claude_code_session_id=<own id>)` resolves
    /// this session instead of `session_not_owned_by_caller`.
    ///
    /// Deliberately NOT a `TerminalInfo` field: that is the cross-repo wire
    /// schema (`qontinui-schemas`, `deny_unknown_fields`), and this value is
    /// consumed inside the runner by the spawn path that already holds the
    /// session.
    pinned_session_id: String,
    /// Accumulates printable keystroke bytes between line submits so
    /// completed lines can be matched by the typed-input consumers (L3
    /// branch-mutating-git warn; typed claude resume sniff). Drained on
    /// CR/LF; see [`consume_input_bytes`]. Cheap on the hot path.
    input_line_buf: Arc<Mutex<String>>,
    /// Who last wrote to this PTY, and when — through either choke point.
    /// Written after bytes reach the wire; read by the phantom-turn detector
    /// via [`Self::last_input`]. See [`PtyInputSlots`].
    last_input: Mutex<PtyInputSlots>,
    /// The operator-input episode latch: per channel, the 60s bucket this
    /// terminal last emitted an operator-input event for. Lives and dies
    /// with the terminal. See [`super::operator_input`].
    operator_input: super::operator_input::InputEpisodes,
    /// See [`super::operator_input::PersonsUse`].
    persons_use: super::operator_input::PersonsUse,
    /// WALL-CLOCK time (unix millis) of the last INPUT written to this PTY —
    /// a write or a submit from any producer, operator or runner; never a
    /// terminal control response. `0` means none since this process created
    /// the session. The wind-down grace clock's input floor
    /// ([`Self::last_input_at_ms`]): it catches operator activity that leaves
    /// the screen as it was between two observations.
    last_input_wall_ms: std::sync::atomic::AtomicI64,
}

/// The settled screen behind a [`TerminalSession::idle_quiescence_probe`].
///
/// `lines`/`cursor_row` are the SECOND read — the screen as it stood after the
/// debounce — which is the one a caller should judge, since the first read is
/// by construction the one that might still have been streaming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleQuiescence {
    /// The screen still looked idle after the debounce AND rendered
    /// identically to the first read.
    pub idle: bool,
    /// The settled screen's rendered lines. Deliberately the only screen field
    /// here: the cursor row is carried by nothing that reads this, and an
    /// unread field is the defect class this change exists to remove.
    pub lines: Vec<String>,
}

impl TerminalSession {
    /// Spawn a new terminal session with a shell process.
    ///
    /// `command` is an optional program-and-args override (Decision 3 of
    /// `plans/2026-06-05-visible-gate-continuations-and-plan-ready-predicate.md`):
    /// when `Some([program, args…])` the session runs that program as its PTY
    /// child instead of the interactive shell — this is how the gate-continuation
    /// terminal branch launches the `claude` CLI directly with the prompt as
    /// argv. When `None` (every operator-opened / frontend terminal), the session
    /// falls back to [`Self::build_shell_command`] byte-for-byte, so the
    /// interactive-terminal path is untouched.
    ///
    /// `resource_override` carries the operator's explicit "start it anyway"
    /// past the spawn-time resource gate (plan
    /// `2026-08-07-runner-resource-guard-and-session-protection` §Part D). The
    /// gate lives HERE, in the PTY seam, and not in the React handler, because
    /// this function is reachable from the gate-continuation branch (via its
    /// `command` override) and from every backend/HTTP spawn surface — a guard
    /// that only runs in the frontend is not a guard for the paths that spawn
    /// unattended. See [`crate::resource_guard`] for the verdict ladder and for
    /// why it fails open.
    ///
    /// `spawn_tenant` is the tenant the caller chose for this session (the spawn
    /// picker, `--tenant`), or `None`. It is carried into the session's coord-mcp
    /// credential by the identity seam, which REFUSES the spawn — before the
    /// child process is spawned; the PTY pair already opened is dropped with the
    /// error — when that tenant cannot be presented (plan
    /// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential` P1).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        id: TerminalId,
        title: String,
        working_dir: String,
        page_id: String,
        cols: u16,
        rows: u16,
        app_handle: AppHandle,
        interceptor: Arc<OutputInterceptor>,
        command: Option<Vec<String>>,
        extra_env: Option<Vec<(String, String)>>,
        resource_override: bool,
        spawn_tenant: Option<uuid::Uuid>,
    ) -> Result<Self, SpawnFailure> {
        // Every failure is typed by whether the child process may already have
        // started (`SpawnFailure::child_started`): a door may remove the
        // worktree it allocated for this spawn only when none did. Everything
        // up to and including the child spawn below is `before_child`; from
        // `spawn_with_io` on it is `after_child`.
        //
        // Spawn-time resource gate — BEFORE the PTY is opened, so a refusal
        // leaves no half-built session behind and nothing already running is
        // touched. Below the warn floor this emits a notice and returns
        // `Ok(())`; below the critical floor it returns the typed refusal that
        // `src/lib/resourceGuard.ts` turns into the "Start anyway" dialog. Any
        // unreadable sensor proceeds silently.
        // `admit_spawn_observed` keeps the refusal's observation, so an
        // unattended caller (the gate continuation) can stamp the lane's real
        // numbers; the text is `admit_spawn`'s, byte for byte.
        crate::resource_guard::admit_spawn_observed(
            "terminal session",
            resource_override,
            Some(&app_handle),
        )
        .map_err(|refusal| {
            SpawnFailure::before_child(refusal.message).with_cause(Some(
                super::spawn_refusal::SpawnSeamCause::ResourceGuard {
                    severity: "critical",
                    observation: refusal.observation,
                },
            ))
        })?;

        // The pane's backend: in-process `LocalPty`, or — behind
        // `terminal.pty_holder`, default ON on Linux since Phase 5 — an out-of-process PTY holder
        // (plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`
        // Phase 2). Read once per spawn. A local PTY is opened HERE, before the
        // environment is assembled, so an `openpty` failure leaves none of
        // that side-effecting work behind; a holder pane has no PTY in this
        // process to open.
        //
        // Cost of the read (review round 2, N10): `get_terminal_settings`
        // is `read_settings_from_disk`, the mtime-keyed in-process settings
        // cache — one `stat` and a clone on a hit, no file read or parse. That
        // is the same per-spawn price this function already pays for
        // `get_performance_settings` (the scrollback capacity, `spawn_with_io`), not a
        // new kind of read.
        let backend = crate::terminal::daemon_pane_io::pane_backend_for(
            &crate::settings::get_terminal_settings(),
        );
        let opened = match backend {
            crate::terminal::daemon_pane_io::PaneBackend::LocalPty => {
                Some(LocalPty::open(&id, cols, rows).map_err(SpawnFailure::before_child)?)
            }
            crate::terminal::daemon_pane_io::PaneBackend::Holder => None,
        };

        // Build the PTY child command: an explicit program+args override
        // (Decision 3) when supplied, else the interactive shell. Whether it
        // IS the shell is kept: only a shell pane gets a composed spawn-prompt
        // file below — a direct exec's argv already settled its own carrier.
        let is_shell_pane = command.as_ref().is_none_or(|parts| parts.is_empty());
        // The argv's own `--settings`, if any, is half of what this terminal
        // reports as `permissionRequestHook` (plan 2026-10-23 D7); the seam's
        // carrier below is the other half. Kept before `command` is consumed.
        let spawn_argv: Vec<String> = command.clone().unwrap_or_default();
        let mut cmd = Self::build_command_from(command);

        // Set working directory
        let cwd = if working_dir.is_empty() {
            dirs::home_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| ".".to_string())
        } else {
            working_dir.clone()
        };
        cmd.cwd(&cwd);
        // Start the served-corpus measurement NOW and join it inside the
        // identity seam, so it overlaps the seam's other work (plan
        // `2026-10-19-served-corpus-probe-budget-excludes-process-creation`,
        // Phase 5). Nothing between here and the join writes `<cwd>/.claude/`
        // or the provision ledger the probe reads.
        let served_probe = crate::served_corpus::probe_start(std::path::Path::new(&cwd), Some(&id));

        // The terminal-invariant half of the child env: markers, TERM, the
        // runner port + briefing, and the non-interactive git posture. Extracted
        // so `config_report`'s G3 generation can CALL it instead of restating
        // what it does — the same reason `finalize_child_env` below is extracted.
        Self::apply_base_child_env(&mut cmd);

        // Phase 2c — caller-supplied launch env (e.g.
        // `QONTINUI_SESSION_WORKTREES`, the agent-agnostic pointer to every
        // materialized sibling worktree of this session). Set after the
        // built-in runner vars so a caller can intentionally override them.
        // Capture any caller-pinned CLAUDE_CONFIG_DIR BEFORE `extra_env` is
        // consumed by the loop below — a caller pin (backend continuation /
        // account-migration respawn) is the authoritative account for this
        // session and is what the spawn-time record must bind.
        let caller_config_dir_value: Option<String> =
            Self::caller_pinned_config_dir(extra_env.as_deref()).map(str::to_string);
        let caller_pinned_config_dir = caller_config_dir_value.is_some();
        // A direct exec's delivered-policy marker is the caller's to set (via
        // `extra_env`, from the carrier its argv used). Clear any copy inherited
        // from the RUNNER's own environment first — a runner started inside a
        // runner session holds its parent's marker — so a caller that sets none
        // leaves none, rather than leaking a vouch for a body this child never
        // got. A shell pane's marker is settled below from its composed file.
        Self::scrub_inherited_policy_marker(&mut cmd, is_shell_pane);
        if let Some(env) = extra_env {
            for (k, v) in env {
                cmd.env(k, v);
            }
        }
        // Permission auto-accept (plan
        // `2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch`):
        // two per-spawn secrets for the carrier's PermissionRequest hook: the
        // request key it SENDS to the runner's pad, and the nonce the pad must
        // ECHO before the hook answers a dialog (the key is derived one-way
        // from the nonce, so whoever receives a request cannot forge the echo).
        // Set AFTER the caller's env so neither a caller nor an inherited copy
        // (a runner started inside a runner session) can plant a known value.
        // Recorded as this terminal's grant once the child is up, below.
        let permreq_nonce = crate::session::permission_accept::new_nonce();
        cmd.env(crate::session::permission_accept::NONCE_ENV, &permreq_nonce);
        cmd.env(
            crate::session::permission_accept::REQUEST_KEY_ENV,
            crate::session::permission_accept::request_key_for(&permreq_nonce),
        );

        // Resolve the EFFECTIVE Claude config dir that is (or is about to be)
        // placed into the PTY env — the caller pin wins, else the credential-
        // aware resolved account dir. Computed ONCE here so the same value both
        // stamps the spawn-time authoritative record (so an autonomous boot-
        // resume runs under the CORRECT account instead of account-blind) AND is
        // set on the child env below. `get_effective_config_dir` runs only when
        // no caller pin — identical to the prior behavior.
        let effective_claude_config_dir: Option<String> = caller_config_dir_value.or_else(|| {
            // Phase 0 instrumentation: this is B3/B5 — an uncached
            // `settings.json` read + double parse, plus a possible INLINE
            // blocking OAuth refresh POST inside `get_effective_config_dir`.
            let _span =
                tracing::debug_span!("terminal_spawn.resolve_config_dir", terminal_id = %id)
                    .entered();
            let ai_settings = crate::settings::get_ai_settings();
            let (dir, _config_dir_source) =
                crate::ai_provider::get_effective_config_dir(&ai_settings.claude_cli);
            dir
        });

        // ---- ALWAYS-ON session-restore identity seam (plan §3b) -------------
        // NOT gated by any flag — the out-of-box session-restore guarantee
        // (Principle 2) must apply to every user with zero setup. Generates a
        // per-terminal session UUID, injects it + the terminal id as env,
        // materializes the always-on `claude`/`gemini` identity shims and
        // prepends their dir to PATH, and records the session AUTHORITATIVELY at
        // spawn (zero transcript race — the §3b determinism mechanism). Runs
        // AFTER caller `extra_env` so the identity dir wins on PATH. Fail-open:
        // any failure injects nothing and the terminal still spawns — with ONE
        // exception, the spawn tenant: a tenant its coord-mcp credential cannot
        // carry refuses the spawn here, before the child process, rather than
        // start a session labelled one tenant that writes to another. The pinned
        // id it hands back is kept on the session so the coord registration
        // that follows the spawn can key the row by it.
        let seam = {
            // Phase 0 instrumentation: the identity seam is the largest single
            // block of synchronous I/O on the spawn path (hook files, coord-mcp
            // provisioning, shim materialization, the lifecycle-store record).
            // The inner segments carry their own child spans.
            let _span =
                tracing::debug_span!("terminal_spawn.identity_seam", terminal_id = %id).entered();
            Self::apply_identity_seam(
                &mut cmd,
                &id,
                &app_handle,
                &cwd,
                &title,
                &page_id,
                effective_claude_config_dir.clone(),
                spawn_tenant,
                served_probe,
            )
        }
        .map_err(SpawnFailure::before_child)?;
        let pinned_session_id = seam.pinned_session_id;
        let permission_request_hook = crate::session::claude_hook::permission_request_hook_for(
            Some(&spawn_argv),
            seam.hook_carrier.as_deref(),
        );

        // ---- The canonical runner-context briefing --------------------------
        // Rendered HERE, immediately after the identity seam, and NOT in
        // `apply_base_child_env` where it lived until plan
        // `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`.
        // The briefing's memory clause is gated on what coord-mcp THIS session
        // was actually given, and the seam above is what decides that — sixty
        // lines after `apply_base_child_env` runs. Rendering it earlier could
        // only re-derive the gate from a runner-level property, which is the
        // measured defect: a session told "the tools are live" while its
        // `QONTINUI_MCP_CONFIG` was empty and its cwd's own `.mcp.json` 401'd.
        //
        // Everything else about the var is unchanged: the shell integration
        // wrapper reads it and passes it to `--append-system-prompt` for
        // interactive `claude` panes, autonomous direct-exec spawns inject the
        // same text into their argv instead (see
        // `agent_runtime::build_continuation_claude_command`), and it stays
        // purely additive + fail-open — an empty/unset value simply means no
        // briefing. It is still set BEFORE `finalize_child_env`, so the
        // credential scrub remains the last env mutation on this path.
        let runner_context = crate::terminal::runner_context(
            crate::terminal::spawn_seam_api_port(),
            seam.coord_mcp,
            &seam.served,
        );
        // The spawn-time policy carrier for a SHELL pane (plan
        // `2026-09-15-runner-policy-injection-off-sessionstart-hook-channel`):
        // compose the briefing + the tenant's cached policy body into ONE file
        // and export its path plus the body's SHA, which the shell wrapper turns
        // into `--append-system-prompt-file` (Claude Code refuses it beside the
        // inline flag). No cache or a failed write REMOVES both, so the wrapper
        // stays on the inline briefing and no inherited marker can vouch for a
        // body this pane never got. A direct exec is skipped: its argv carrier
        // and its marker were settled together by the caller (`extra_env`),
        // after the inherited pair was scrubbed above.
        //
        // WHOSE body: the tenant the coord-mcp proxy decides for the nonce the
        // seam above just provisioned for this terminal — the tenant every coord
        // call of this pane's session acts as (plan
        // `2026-11-13-runner-policy-injection-uses-the-device-default-tenant-not-the-sessions`
        // Design §6). Bounded wait; an unresolved tenant composes no body.
        if is_shell_pane {
            let policy_tenant =
                crate::mcp::policy_tenant::resolve_shell_pane_policy_tenant(&id, &cwd);
            for (name, value) in
                crate::session::spawn_prompt::shell_pane_prompt_env(&runner_context, policy_tenant)
            {
                match value {
                    Some(v) => cmd.env(name, v),
                    None => cmd.env_remove(name),
                }
            }
        }
        cmd.env("QONTINUI_RUNNER_CONTEXT", runner_context);

        // ---- Install-interception PATH-shim seam (plan §4 Phase 1) ----------
        // Behind the master flag `QONTINUI_INSTALL_INTERCEPT_ENABLED` (default
        // OFF — ships dark). SEPARATE from the always-on identity seam above:
        // they SHARE the materializer/seam/loopback plumbing but NOT the master
        // enable flag (robustness — the out-of-box guarantee cannot ride a
        // default-dark flag). When OFF this block is a no-op. When ON,
        // materialize the per-terminal install-shim bin dir and prepend it to
        // PATH + set the loopback port/mode so an agent that types `npm install …`
        // is transparently declared/observed. Fail-open: any materialize failure
        // injects nothing.
        Self::apply_install_intercept_env(
            &mut cmd,
            &id,
            seam.identity_dir.as_deref(),
            &std::env::temp_dir(),
        );

        // The LAST env mutations before the spawn — account pin, then the
        // credential scrub. Extracted so the ordering is unit-testable; see the
        // function's doc comment for why it must stay last.
        Self::finalize_child_env(
            &mut cmd,
            effective_claude_config_dir.as_deref(),
            caller_pinned_config_dir,
        );

        // Whether the PTY child IS an AI CLI (a direct exec of `claude` /
        // `codex`, by its argv head's profile), and whether it resumes an
        // existing session — captured before the command is sealed. Only then
        // is the child's exit an AI session's exit; a shell pane's exit is the
        // shell's, whatever ran inside it earlier.
        let argv: Vec<String> = cmd
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pane_cli = crate::session::failure_recovery::pane_cli_cell(
            crate::session::failure_recovery::PaneCli::from_argv(&argv),
        );
        // Spawn the child process. `seal` is the type-level half of the
        // credential-scrub obligation (see `pane_io`); `finalize_child_env`
        // above already ran the same scrub as the production env tail.
        //
        // A LOCAL exec failure keeps its text verbatim and gains a typed cause
        // only when the exec predicate names one for the argv's own program
        // (see `exec_failure_cause`). The holder arm gains none: its failures
        // include refusals that are not exec failures at all (a holder still
        // running its command), where re-probing a program an auto-update has
        // just renamed aside would misread a live child as an unlaunchable CLI.
        let program: Option<String> = spawn_argv.first().cloned();
        let exec_cause = || {
            super::spawn_refusal::exec_failure_cause(
                program.as_deref(),
                &super::pane_io::probe_launchable,
            )
        };
        let sealed = ScrubbedCommand::seal(cmd);
        let (io, holder_state): (Arc<dyn PaneIo>, _) = match opened {
            // A local spawn that fails started no child. In-process by
            // configuration (`terminal.pty_holder` off).
            Some(opened) => (
                Arc::new(
                    opened
                        .spawn(sealed)
                        .map_err(|m| SpawnFailure::before_child(m).with_cause(exec_cause()))?,
                ) as Arc<dyn PaneIo>,
                crate::terminal::daemon_pane_io::HolderState::in_process(
                    crate::terminal::daemon_pane_io::NotUpgradeSafe::HolderDisabled,
                ),
            ),
            // A holder failure has already been through the holder AND its
            // in-process fallback; a holder process may have started before
            // its attach was refused, so it is not proven child-free.
            None => {
                let spawned = crate::terminal::daemon_pane_io::spawn_holder_pane_or_fallback(
                    &id, sealed, cols, rows,
                )
                .map_err(SpawnFailure::after_child)?;
                (spawned.io, spawned.state)
            }
        };

        let session = Self::spawn_with_io(
            id,
            title,
            cwd,
            page_id,
            cols,
            rows,
            app_handle,
            interceptor,
            io,
            pinned_session_id,
            pane_cli,
        )
        // The child is running from here on: a failure to wire its reader or
        // writer leaves it to `abandon_pane`, which this caller cannot verify.
        .map_err(SpawnFailure::after_child)?;
        // Only THIS path records it: an adopted holder pane or a remote mirror
        // is built by `spawn_with_io` alone and reads `absent` — and holds no
        // grant, so the pad never answers its prompts.
        session.set_permission_request_hook(permission_request_hook);
        session.record_permission_request_grant(permreq_nonce, spawn_tenant);
        // This process spawned the child: its input funnel has seen every byte
        // written into the pane (an adopted holder pane or a remote mirror
        // skips this and reads UNKNOWN).
        session.mark_input_funnel_observed_from_spawn();
        session.set_holder_state(holder_state);
        Ok(session)
    }

    /// Build a live session around an already-constructed [`PaneIo`].
    ///
    /// This is the injection seam Phase 1 of plan
    /// `2026-08-31-remote-session-tabs-in-runner-terminal` deliberately left
    /// closed and Phase 3c opens: everything from the reader thread down —
    /// grid, scrollback ring, visibility tiering, the emission gate, the
    /// waiter thread, the coord-mirror hooks — consumes the trait alone, so a
    /// pane whose bytes come from another machine
    /// ([`super::remote_pane_io::RemotePaneIo`]) is an ordinary
    /// `TerminalSession` to every consumer above this line.
    ///
    /// [`Self::spawn`] is the local path: it opens the PTY, assembles and
    /// scrubs the child environment, spawns the child, and then calls this
    /// with the resulting [`LocalPty`]. The body here is the code that used to
    /// follow the spawn inline, moved without change — the existing suite is
    /// the regression gate for that claim.
    ///
    /// `cwd` is the directory the session reports as its working dir (already
    /// resolved — never empty — on the local path; the remote path passes the
    /// target's cwd or `""`). `pinned_session_id` is the harness session id
    /// the pane is registered under: the identity seam's freshly minted id on
    /// the local path, the TARGET's coord session id for a remote pane.
    ///
    /// `pane_cli` describes the pane's OWN child process when that child is
    /// an AI CLI (a direct exec), else empty (a shell pane, a remote pane).
    /// An adopted pane's is filled in once its child has been identified.
    /// It is the waiter's evidence that the process whose exit it observes was
    /// an AI session — see `session::failure_recovery::report_pty_exit`.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_io(
        id: TerminalId,
        title: String,
        cwd: String,
        page_id: String,
        cols: u16,
        rows: u16,
        app_handle: AppHandle,
        interceptor: Arc<OutputInterceptor>,
        io: Arc<dyn PaneIo>,
        pinned_session_id: String,
        pane_cli: crate::session::failure_recovery::PaneCliCell,
    ) -> Result<Self, String> {
        let child_pid = io.pid();
        info!(
            terminal_id = %id,
            pid = ?child_pid,
            cwd = %cwd,
            "Terminal session spawned"
        );

        // Assign to Windows Job Object for crash safety — the pid the pane
        // allows, which is `None` for a PTY-holder pane (its child must outlive
        // this runner; see `PaneIo::job_enroll_pid`).
        #[cfg(target_os = "windows")]
        if let Some(pid) = io.job_enroll_pid() {
            Self::assign_to_job_object(pid);
        }

        // Get the input writer from the pane
        // A failure from here on would leave the spawned child behind a pane
        // nothing owns, so every early return ends it (`abandon_pane`).
        let writer = Arc::new(Mutex::new(io.writer().map_err(|e| {
            abandon_pane(
                io.as_ref(),
                &id,
                format!("Failed to open the pane's writer: {e}"),
            )
        })?));

        let is_alive = Arc::new(AtomicBool::new(true));
        let exit_code: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
        let bytes_sent = Arc::new(AtomicU64::new(0));
        let bytes_acked = Arc::new(AtomicU64::new(0));
        let emission_skipped = Arc::new(AtomicBool::new(false));
        let visibility = Arc::new(VisibilityState::new());
        let background_hold = Arc::new(Mutex::new(BackgroundHold::new(Instant::now())));
        // Operator-tunable emission cadences (Phase 8), resolved ONCE here for
        // the same reason the ring size is: the reader thread and the sweeper
        // must agree for this session's whole life even if the setting changes
        // underneath them.
        let (background_flush_interval, unwatched_flush_interval) = resolved_flush_intervals();
        let activity_digest = Arc::new(Mutex::new(ActivityDigestState::new(Instant::now())));
        // Operator-tunable ring size (Phase 8). Resolved ONCE here, then
        // carried by the reader thread — the ring is allocated to it and the
        // per-chunk tee is bounded by it, so both halves agree for this
        // session's whole life even if the setting changes underneath.
        let scrollback_capacity = resolved_scrollback_capacity();
        let scrollback_buffer = Arc::new(Mutex::new(VecDeque::with_capacity(scrollback_capacity)));
        let total_bytes_produced = Arc::new(AtomicU64::new(0));
        let grid_generation = Arc::new(AtomicU64::new(0));
        let grid = Arc::new(Mutex::new(Grid::new(cols, rows)));
        let (output_tx, _) = broadcast::channel::<String>(256);
        let created_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        // Get an output reader from the pane
        let mut reader = io.reader().map_err(|e| {
            abandon_pane(
                io.as_ref(),
                &id,
                format!("Failed to open the pane's reader: {e}"),
            )
        })?;

        // Coord mirror identity, populated by `terminal_create` after
        // `register_external_with_lineage` returns. Declared HERE (ahead of the reader
        // thread) rather than beside the waiter below because the reader needs
        // a clone for the OSC 9999 agent-status sideband: a payload for a
        // terminal with no coord mirror has nowhere to go and is dropped.
        let coord_session_id: Arc<Mutex<Option<uuid::Uuid>>> = Arc::new(Mutex::new(None));
        // Runner-local last OSC 9999 state, written by the reader thread even
        // when there is no coord mirror (wind-down reads it, not coord).
        let agent_status_last: Arc<Mutex<Option<ObservedAgentState>>> = Arc::new(Mutex::new(None));
        let session_start_report: Arc<
            Mutex<Option<crate::terminal::session_start_sideband::SessionStartReport>>,
        > = Arc::new(Mutex::new(None));

        // Spawn reader thread: reads PTY output → interceptor → scrollback + Tauri event
        let reader_id = id.clone();
        let reader_app = app_handle.clone();
        let reader_alive = is_alive.clone();
        let reader_bytes_sent = bytes_sent.clone();
        let reader_bytes_acked = bytes_acked.clone();
        let reader_emission_skipped = emission_skipped.clone();
        let reader_visibility = visibility.clone();
        let wire_flow = Arc::new(WireFlow::new(io.clone()));
        let reader_wire_flow = wire_flow.clone();
        let reader_background_hold = background_hold.clone();
        let reader_background_flush_interval = background_flush_interval;
        let reader_unwatched_flush_interval = unwatched_flush_interval;
        let reader_scrollback = scrollback_buffer.clone();
        let reader_total_bytes = total_bytes_produced.clone();
        let reader_output_tx = output_tx.clone();
        let reader_grid = grid.clone();
        let reader_grid_generation = grid_generation.clone();
        let reader_coord_session_id = coord_session_id.clone();
        let reader_agent_status_last = agent_status_last.clone();
        let reader_session_start_report = session_start_report.clone();
        // Per-session OSC 9999 coalescer — see
        // `terminal::agent_status_sideband::SidebandRateLimiter`. Lives on the
        // reader thread (plus its deferred-flush tasks), NOT in a
        // process-global map, so it dies with the terminal and needs no reaping.
        let reader_agent_status_limiter = Arc::new(Mutex::new(
            crate::terminal::agent_status_sideband::SidebandRateLimiter::new(),
        ));
        let (unread, all_read) = std::sync::mpsc::channel::<()>();
        let reader_handle = thread::Builder::new()
            .name(format!("terminal-reader-{}", &id))
            .spawn(move || {
                // Dropped when this thread ends.
                let _unread = unread;
                let mut parser = vte::Parser::new();
                let mut buf = [0u8; PTY_READ_BYTES];
                // Phase 4 — sync-output (DEC 2026) frame coalescing. While the
                // VT parser is inside a `?2026h … ?2026l` block (Claude's TUI
                // brackets each full-frame redraw this way), accumulate the
                // processed bytes here instead of emitting per-read. Once the
                // block closes — or a safety cap trips so a never-closed block
                // can't stall output — emit the whole frame as ONE
                // `terminal-output` event so xterm receives the frame in a
                // single write and its RenderDebouncer paints one reflow.
                //
                // The common case (a whole frame in one read) is unaffected:
                // `sync_output` is already false post-advance, so we emit
                // immediately with no holding. Only frames that span multiple
                // reads are held.
                let mut coalescer = SyncFrameCoalescer::new();
                // Flow-control hysteresis state (see EmissionGate): once the
                // unacked gap crosses the High watermark, webview EMISSION
                // pauses until the gap falls back under Low. The PTY read
                // itself is NEVER paused — pausing reads hard-blocked child
                // processes on stdout for every terminal without a mounted
                // pane (deselected terminal pages) and froze the VT grid the
                // auto-response rules scan. RefCell because `emit_chunk` must
                // stay `Fn` (it is shared with the coalescer by `&`-borrow);
                // the reader thread is the sole accessor.
                let emission_gate = std::cell::RefCell::new(EmissionGate::new());

                // Emit one `terminal-output` chunk stamped at absolute
                // `offset`: mirror it to SSE + the backend relay
                // unconditionally, then — when `gated`, only while the
                // webview's unacked gap is under the flow-control watermarks
                // — deliver it to the webview and advance the "sent" counter
                // by the emitted length (so backpressure tracks bytes
                // actually delivered to the webview, not bytes still held in
                // the coalescer and not bytes dropped while emission is
                // paused). Skipped chunks set `emission_skipped` (drives the
                // resume-marker in [`TerminalSession::ack`]) and leave an
                // offset discontinuity in the event stream; the frontend
                // detects it and resyncs from the scrollback ring. The exit
                // flush passes `gated: false` — the dying terminal's final
                // frame is bounded (≤ SYNC_FLUSH_BYTE_CAP) and there may be
                // no future chunk to reveal a gap after it.
                //
                // Consumer gating (perf): each of the three legs is checked
                // BEFORE the shared base64 encode, so a chunk nobody can
                // receive — webview emission paused by flow control or turned
                // off by the visibility tier, no SSE subscriber, no WS relay
                // client — costs zero encoding and zero allocation. Previously
                // the encode AND a full `String` clone for the SSE send ran
                // unconditionally on every chunk of every session. The
                // flow-control decision itself is unchanged; it is only
                // evaluated earlier in the same call.
                //
                // Visibility tiering (Phase 5 / A4) applies to the webview leg
                // ONLY, and is evaluated in [`admit_to_webview`] AFTER the SSE
                // and WS legs have been served: the SSE broadcast, the WS relay
                // and (through them) the coord output pipe receive every chunk,
                // in order, byte-identical, in every tier.
                let emit_impl = |payload: &[u8], offset: u64, gated: bool| {
                    transport_stats::record_frame(payload.len());
                    let tier = reader_visibility.tier();
                    let sent = reader_bytes_sent.load(Ordering::Relaxed);
                    let acked = reader_bytes_acked.load(Ordering::Relaxed);
                    let gap = sent.saturating_sub(acked);
                    let admission = admit_to_webview(
                        tier,
                        gated,
                        &mut emission_gate.borrow_mut(),
                        gap,
                        reader_unwatched_flush_interval.is_some(),
                    );
                    if admission == WebviewAdmission::Skip {
                        // The webview is missing these bytes; raise the flag
                        // that makes `ack` (or a tier upgrade) emit a resume
                        // marker so the frontend resyncs from the ring.
                        reader_emission_skipped.store(true, Ordering::Relaxed);
                    }
                    // Project the gate's decision onto the pane's source
                    // (Phase 5). Only the `focused` tier consults the gate, so
                    // only there is its state current; the resume edge is
                    // driven from `ack` / `reset_flow_control`, because a
                    // paused wire delivers no chunk to re-run this closure.
                    if gated && tier == VisibilityTier::Focused {
                        reader_wire_flow.set_gate_paused(emission_gate.borrow().is_paused());
                    }

                    let to_sse = reader_output_tx.receiver_count() > 0;
                    let to_ws = crate::event_system::ws_notification_has_receivers(&reader_app);
                    if admission == WebviewAdmission::Skip && !to_sse && !to_ws {
                        return;
                    }

                    // A held chunk is not the payload the webview will receive
                    // (the flush ships the whole accumulated window), so it
                    // does not need encoding here — one encode per flush
                    // window instead of one per chunk.
                    let encoded = if to_sse || to_ws || admission == WebviewAdmission::Now {
                        Some(transport_stats::encode(payload))
                    } else {
                        None
                    };
                    transport_stats::classify_encode(
                        &reader_app,
                        &reader_id,
                        encoded.is_some(),
                        admission == WebviewAdmission::Now,
                        to_sse,
                        to_ws,
                    );

                    // Broadcast to HTTP/SSE subscribers (skipped when none —
                    // the `send` would drop the value anyway, and the clone is
                    // a full copy of the base64 payload).
                    if let (true, Some(encoded)) = (to_sse, encoded.as_ref()) {
                        transport_stats::record_leg(Leg::Sse, payload.len());
                        let _ = reader_output_tx.send(encoded.clone());
                    }
                    // Broadcast to backend relay for remote mobile access
                    if let (true, Some(encoded)) = (to_ws, encoded.as_ref()) {
                        transport_stats::record_leg(Leg::Ws, payload.len());
                        crate::event_system::broadcast_ws_notification(
                            &reader_app,
                            "terminal-output",
                            &serde_json::json!({
                                "terminal_id": &reader_id,
                                "data": encoded,
                            }),
                        );
                    }

                    if admission == WebviewAdmission::Skip {
                        return;
                    }

                    // Serialize the webview leg on the hold mutex so held
                    // background bytes can never be overtaken by a chunk the
                    // tier let through after them.
                    let mut hold = reader_background_hold
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let now = Instant::now();
                    match admission {
                        WebviewAdmission::Hold => {
                            hold.push(payload, offset);
                            let interval = hold_interval(
                                tier,
                                reader_background_flush_interval,
                                reader_unwatched_flush_interval,
                            );
                            if let Some((window, window_offset)) =
                                hold.take_if_due(now, interval)
                            {
                                emit_terminal_output(
                                    &reader_app,
                                    &reader_id,
                                    &transport_stats::encode(&window),
                                    window_offset,
                                );
                            }
                        }
                        WebviewAdmission::Now => {
                            // Drain anything the previous tier held first.
                            if let Some((window, window_offset)) = hold.take_now(now) {
                                emit_terminal_output(
                                    &reader_app,
                                    &reader_id,
                                    &transport_stats::encode(&window),
                                    window_offset,
                                );
                            }
                            let encoded = encoded.expect("Now always encodes");
                            // Flow control accounts only for bytes delivered
                            // under the gate — i.e. the `focused` tier and the
                            // exit flush. Counting held/hidden bytes would let
                            // the gap balloon while nobody can ack, so the pane
                            // would find the gate already paused on its way
                            // back to `focused`.
                            // Counted BEFORE the emit; see `count_then_emit`.
                            count_then_emit(
                                &reader_bytes_sent,
                                &reader_bytes_acked,
                                payload.len() as u64,
                                || emit_terminal_output(&reader_app, &reader_id, &encoded, offset),
                            );
                        }
                        WebviewAdmission::Skip => unreachable!("returned above"),
                    }
                };
                let emit_chunk = |payload: &[u8], offset: u64| emit_impl(payload, offset, true);

                loop {
                    if !reader_alive.load(Ordering::Relaxed) {
                        break;
                    }

                    // Time-cap a held sync block: if the block has been open ≥
                    // SYNC_FLUSH_TIME_CAP, flush it now rather than waiting for
                    // the next read to return. (The read below blocks, so a
                    // slow PTY mid-frame could otherwise hold a frame past one
                    // frame interval until the next byte arrives.)
                    coalescer.flush_if_timed_out(&emit_chunk);

                    match reader.read(&mut buf) {
                        Ok(0) => {
                            debug!(terminal_id = %reader_id, "PTY reader got EOF");
                            break;
                        }
                        Ok(n) => {
                            transport_stats::record_reader_chunk(n);
                            let data = interceptor.process(&reader_id, &buf[..n]);

                            // Tee processed output into the per-session
                            // scrollback ring buffer + byte counter. Shared
                            // with the distinct-buffers regression test so
                            // both drive the identical teeing path. The
                            // returned start offset is stamped onto the
                            // event below for replay dedup.
                            let chunk_offset =
                                tee_into_scrollback(
                                    &reader_scrollback,
                                    &reader_total_bytes,
                                    &data,
                                    scrollback_capacity,
                                );

                            // Tee through the VT parser into the per-session cell grid.
                            //
                            // The OSC 9999 agent-status sideband (plan
                            // `2026-08-11-coord-hook-sourced-agent-status`
                            // Channel 2) uses a before/after shape: read
                            // the monotonic sideband seq here, compare it after
                            // the advance, and only clone/drain the payload when
                            // it actually moved. The common case — no sideband in
                            // this chunk — costs one extra `u64` read inside a
                            // lock we were already taking, and no allocation.
                            let sideband_seq_before = reader_grid
                                .lock()
                                .ok()
                                .map(|g| g.agent_status_sideband_seq())
                                .unwrap_or(0);
                            advance_grid(
                                &reader_grid,
                                &reader_grid_generation,
                                &mut parser,
                                &data,
                                chunk_offset,
                            );

                            // Sync-output-aware emit (Phase 4). Read the live
                            // DEC-2026 state straight after the advance above:
                            // if a `?2026h` is still open we're mid-frame, so
                            // accumulate and defer the emit; otherwise flush
                            // (any held prefix + this chunk) as one event.
                            // The sideband's "after" read piggybacks on this
                            // same lock so the no-sideband path takes no extra
                            // one.
                            let (in_sync, sideband_seq_after) = reader_grid
                                .lock()
                                .ok()
                                .map(|g| (g.sync_output(), g.agent_status_sideband_seq()))
                                .unwrap_or((false, sideband_seq_before));

                            // OSC 9999 agent-status sideband — drain + forward.
                            // Only reached when a payload actually arrived in
                            // this chunk. `dispatch` parses in-thread (cheap,
                            // panic-free, never logs the raw payload) and hands
                            // everything past the rate limiter to the async
                            // runtime, so the PTY hot path is never stalled by a
                            // coord write.
                            if sideband_seq_after != sideband_seq_before {
                                let (payload, session_start) = reader_grid
                                    .lock()
                                    .ok()
                                    .map(|mut g| {
                                        (
                                            g.take_agent_status_sideband(),
                                            g.take_session_start_sideband(),
                                        )
                                    })
                                    .unwrap_or((None, None));
                                // A `SessionStart` hook's report (plan Phase 6,
                                // D11): the id a lost holder's session is
                                // relaunched under. Parsed in-thread; the argv
                                // write goes to the async runtime.
                                if let Some(raw) = session_start {
                                    crate::terminal::session_start_sideband::dispatch(
                                        &reader_id,
                                        &reader_session_start_report,
                                        raw,
                                    );
                                }
                                if let Some(payload) = payload {
                                    crate::terminal::agent_status_sideband::dispatch(
                                        &reader_id,
                                        &reader_coord_session_id,
                                        &reader_agent_status_last,
                                        &reader_agent_status_limiter,
                                        payload,
                                    );
                                }
                            }

                            // Coalesce sync-output frames (Phase 4). The
                            // scrollback ring + total counter were already fed
                            // per-read above, so total-byte accounting stays
                            // correct whether or not the coalescer holds.
                            coalescer.feed(&data, chunk_offset, in_sync, &emit_chunk);
                        }
                        Err(e) => {
                            // On Windows, the PTY reader returns an error when the child exits
                            debug!(terminal_id = %reader_id, error = %e, "PTY read error (likely process exit)");
                            break;
                        }
                    }
                }
                // Flush any frame still held in a never-closed sync block so
                // the last frame isn't lost when the reader exits (EOF / read
                // error on child exit). Ungated: after exit no further chunk
                // can reveal an emission gap, so the final frame must reach
                // the webview even when the gate is paused (bounded by
                // SYNC_FLUSH_BYTE_CAP).
                coalescer.flush_remaining(|payload: &[u8], offset: u64| {
                    emit_impl(payload, offset, false)
                });
                // Ship whatever the visibility tier was still HOLDING. That is
                // a different buffer from the coalescer's: `flush_remaining`
                // above fires only when a sync block was open, and the common
                // exit leaves it empty while the tier's window still holds the
                // tail of the last burst.
                //
                // Without this the tail depends on the sweeper still finding
                // the session — and `TerminalManager::close` REMOVES it from
                // the map before calling `close()`, so a terminal that exits
                // and is closed inside one flush interval loses those bytes
                // outright. Ungated for the same reason the coalescer flush is:
                // after exit no later chunk can reveal a gap, so the final
                // frame must land in every tier.
                //
                // A no-op when `flush_remaining` did fire: that goes through
                // `emit_impl(..., gated: false)` -> `Now`, which drains the hold
                // first (older bytes ship first, as everywhere else).
                {
                    let mut hold = reader_background_hold
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some((window, window_offset)) = hold.take_now(Instant::now()) {
                        emit_terminal_output(
                            &reader_app,
                            &reader_id,
                            &transport_stats::encode(&window),
                            window_offset,
                        );
                    }
                }
                debug!(terminal_id = %reader_id, "Reader thread exiting");
            })
            .map_err(|e| abandon_pane(io.as_ref(), &id, format!("Failed to spawn reader thread: {e}")))?;

        // R1 — shared slots the waiter thread reads on PTY exit so it can
        // close the coord session mirror immediately (vs. leaving it for
        // coord's stale→closed watcher; see coord_sync plan A3). Both are
        // populated AFTER spawn by
        // `terminal_create` once `register_external_with_lineage` returns the coord id,
        // so the waiter reads them at exit time rather than capturing a
        // value that isn't known yet at spawn. (`coord_session_id` itself is
        // declared above the reader thread, which also needs a clone of it.)
        let on_exit: Arc<Mutex<Option<Box<dyn Fn(uuid::Uuid, PaneExitFacts) + Send + Sync>>>> =
            Arc::new(Mutex::new(None));

        // Spawn waiter thread: detects process exit. Its whole body is
        // `Waiter::run` — see `Waiter::settled` for what an exit does, and
        // for the handoff guard (a detach is not an exit).
        let exit_snapshot: Arc<Mutex<Option<(PaneExitFacts, std::time::Instant)>>> =
            Arc::new(Mutex::new(None));
        let close_intent = Arc::new(AtomicU8::new(CloseIntent::None as u8));
        // Retain a clone for the session struct (input-line warn hook)
        // before the original handle is moved into the waiter thread.
        let session_app_handle = app_handle.clone();
        let (unannounced, announced) = std::sync::mpsc::channel();
        let waiter = Waiter {
            id: id.clone(),
            title: title.clone(),
            alive: is_alive.clone(),
            exit_code: exit_code.clone(),
            exit_snapshot: exit_snapshot.clone(),
            coord_session_id: coord_session_id.clone(),
            on_exit: on_exit.clone(),
            close_intent: close_intent.clone(),
            io: io.clone(),
            session_start_report: session_start_report.clone(),
            pane_cli,
            grid: grid.clone(),
            started: Instant::now(),
            announced,
            all_read,
            produced: total_bytes_produced.clone(),
        };
        let waiter_effects = TauriWaiterEffects { app: app_handle };
        let waiter_handle = thread::Builder::new()
            .name(format!("terminal-waiter-{}", &id))
            .spawn(move || {
                // Blocks for the pane's whole life; the seam owns the child.
                waiter.run(&waiter_effects);
            })
            .map_err(|e| {
                abandon_pane(
                    io.as_ref(),
                    &id,
                    format!("Failed to spawn waiter thread: {e}"),
                )
            })?;

        Ok(Self {
            typed: TypedInput::new(&id),
            id,
            title,
            activity_title: Arc::new(Mutex::new(None)),
            working_dir: cwd,
            page_id: Arc::new(Mutex::new(page_id)),
            writer,
            io,
            child_pid,
            cols: AtomicU16::new(cols),
            rows: AtomicU16::new(rows),
            is_alive,
            close_intent,
            protection_probe: crate::terminal::holder_census::holder_protection,
            exit_code,
            reader_join: Mutex::new(Some(reader_handle)),
            waiter_join: Mutex::new(Some(waiter_handle)),
            unannounced: Mutex::new(Some(unannounced)),
            bytes_sent,
            bytes_acked,
            parsed_through: AtomicU64::new(0),
            emission_skipped,
            visibility,
            background_hold,
            background_flush_interval,
            unwatched_flush_interval,
            activity_digest,
            scrollback_buffer,
            total_bytes_produced,
            grid_generation,
            created_at,
            output_tx,
            grid,
            coord_session_id,
            coord_bound_seq: AtomicU64::new(0),
            coord_bound_at_ms: std::sync::atomic::AtomicI64::new(0),
            spawn_name: std::sync::OnceLock::new(),
            permission_request_hook: std::sync::OnceLock::new(),
            holder_state: std::sync::OnceLock::new(),
            permission_request_nonce: std::sync::OnceLock::new(),
            agent_status_last,
            session_start_report,
            grid_idle_tracker: Mutex::new(qontinui_runner_lib::wind_down::GridIdleTracker::new()),
            screen_quiet_tracker: Mutex::new(
                qontinui_runner_lib::wind_down::ScreenQuietTracker::new(),
            ),
            on_exit,
            exit_snapshot,
            isolated_edit_ctx: Arc::new(Mutex::new(None)),
            app_handle: Some(session_app_handle),
            input_line_buf: Arc::new(Mutex::new(String::new())),
            last_input: Mutex::new(PtyInputSlots::default()),
            operator_input: Default::default(),
            persons_use: Default::default(),
            last_input_wall_ms: std::sync::atomic::AtomicI64::new(0),
            pinned_session_id,
            wire_flow,
        })
    }

    /// The terminal-INVARIANT half of the PTY child's environment: the nested-
    /// session markers this seam strips, `TERM`, the runner-context markers and
    /// port, the continuation-verdict forward, the runner briefing, the
    /// non-interactive git credential posture, and the Windows `PYTHONUTF8=1`
    /// default.
    ///
    /// Runs FIRST, before the caller-supplied `extra_env`, so a caller can
    /// intentionally override any of it; the credential scrub in
    /// [`Self::finalize_child_env`] runs LAST and cannot be overridden.
    ///
    /// # Why it is a function
    ///
    /// Exactly [`Self::finalize_child_env`]'s argument, plus one more.
    /// `spawn` opens a real PTY and cannot run in a unit test, so anything
    /// inlined there is untested by construction. And `config_report`'s G3
    /// generation ("what a PTY child spawned RIGHT NOW inherits") has to be able
    /// to CALL this seam rather than restate it: a G3 built from
    /// `new_default_prog()` + `finalize_child_env` alone omitted `TERM`,
    /// `QONTINUI_RUNNER_TERMINAL`, `QONTINUI_RUNNER_API_PORT`, the briefing, the
    /// git posture and both marker strips — so the G1→G3 divergence, whose
    /// heading reads *"anything listed above is a variable the runner process
    /// itself does NOT hold the current value of"*, silently under-reported.
    ///
    /// Every value here is a pure function of the runner's own process state
    /// (env reads), which is what makes it safe for a diagnostic to call. The
    /// parts of the spawn seam that are NOT — the identity-shim and
    /// install-interception materializers, the coord-mcp provisioning, the
    /// lifecycle record — stay in [`Self::apply_identity_seam`] /
    /// [`Self::apply_install_intercept_env`], and G3 names them as excluded
    /// rather than pretending they are not there.
    ///
    /// # `QONTINUI_RUNNER_CONTEXT` is NOT set here (and used to be)
    ///
    /// The briefing moved to [`Self::spawn`], to the statement immediately
    /// AFTER [`Self::apply_identity_seam`]. It has to be rendered downstream of
    /// that seam because the memory clause is gated on the PER-SESSION
    /// coord-mcp outcome ([`crate::coord_mcp::CoordMcpDelivery`]), and the seam
    /// is what decides it — this function runs ~60 lines earlier, before
    /// anything about this session's coord-mcp is known. Rendering here could
    /// only re-derive the outcome from a runner-level property, which is
    /// exactly the defect plan
    /// `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`
    /// measured: a session told "the tools are live" while holding none.
    /// `QONTINUI_RUNNER_API_PORT` stays here — it needs no session context.
    ///
    /// A caller that reproduces this seam for a diagnostic (`config_report_cmd`
    /// G3) must therefore render the briefing itself, and — having no session —
    /// must do so at [`crate::coord_mcp::CoordMcpDelivery::Unknown`].
    pub(crate) fn apply_base_child_env(cmd: &mut CommandBuilder) {
        // Remove CLAUDECODE env var so Claude CLI works inside the terminal
        cmd.env_remove("CLAUDECODE");
        // Same reason, same class of marker: CLAUDE_CODE_CHILD_SESSION says
        // "you are a nested session". A PTY tab is a TOP-LEVEL session, but the
        // runner inherits the marker from whatever launched it (typically the
        // supervisor, which inherits it from a Claude Code session) and would
        // otherwise pass it to every `claude` typed into a pane. Defense in
        // depth — the supervisor strips it at the runner spawn, this covers a
        // runner started by any other means.
        cmd.env_remove(qontinui_runner_lib::claude_env::CLAUDE_CHILD_SESSION_ENV);

        // Set TERM for proper color/capability support.
        // xterm.js is a full xterm-compatible terminal, so use xterm-256color on all
        // platforms. The previous "cygwin" setting on Windows caused issues with tools
        // like Claude Code that check TERM for capability detection.
        cmd.env("TERM", "xterm-256color");

        // Mark this terminal as running inside the Qontinui Runner so that tools
        // (e.g. Claude Code via the shell integration wrapper) can detect the context.
        cmd.env("QONTINUI_RUNNER_TERMINAL", "1");
        // The ACTUALLY-BOUND port, not the bootstrap default — see
        // `crate::terminal::spawn_seam_api_port`. `apply_identity_seam` and
        // `apply_install_intercept_env` in this same file already read the bound
        // port; this seam, which renders the number the session actually READS
        // (its `QONTINUI_RUNNER_API_PORT` and the briefing's endpoints), was the
        // one that did not.
        let runner_api_port = crate::terminal::spawn_seam_api_port();
        cmd.env("QONTINUI_RUNNER_API_PORT", runner_api_port.to_string());

        // Forward the continuation-verdict mode to the bundled `Stop` hook so it
        // can skip its `curl` + `python` round trip while the feature is dark.
        //
        // `claude_stop_hook.sh` USED to fire on every assistant turn of every
        // session in this terminal, and with the flag at its `off` default the
        // endpoint "answers `allow` with zero coord traffic" — so those spawns
        // bought nothing. Measured 1.0-3.4s per turn on this fleet
        // (Windows/MSYS process creation is 0.5-2.3s per spawn).
        //
        // The hook is now gated at REGISTRATION time (`session::claude_hook`):
        // in the default dark posture the delivered `--settings` file carries no
        // `hooks.Stop` key at all, so the per-turn `bash` spawn does not happen
        // in the first place. This forward is therefore belt-and-braces — it
        // still covers a HAND-STARTED `claude` that picks up a settings file
        // written by a previously-ARMED runner, where the script's own dark-mode
        // short-circuit is the only thing standing between the turn and a `curl`.
        //
        // Forward the PARSED mode, not the raw env string: `Mode::from_flag` maps
        // an unknown value to `Off`, so the hook receives the same fail-safe
        // value the runner itself resolved rather than re-parsing it in bash.
        //
        // Freshness, stated rather than hidden: a terminal started before the
        // operator flips the flag keeps the value it was spawned with. That is
        // NOT a regression — `Mode::from_env()` reads the RUNNER's own process
        // env, which itself only changes on a runner restart, so the PTY value is
        // exactly as fresh as the runner's has ever been.
        //
        // Plan: 2026-08-06-stop-hook-per-turn-latency (P3).
        cmd.env(
            crate::mcp::continuation_verdict::FLAG_ENV,
            crate::mcp::continuation_verdict::Mode::from_env().as_str(),
        );
        // Full non-interactive git credential posture — all three prompt
        // layers, every host. Supersedes P7's github.com-only scope: all nine
        // recorded silent push hangs happened in a terminal PTY, and the
        // measured population of these panes is autonomous Claude Code
        // sessions, not humans typing passwords. A git op run from here (ANY
        // cwd — the non-repo umbrella root, an unregistered repo) can no longer
        // reach GCM's GUI, an askpass program, or a terminal prompt; it FAILS
        // FAST with a readable auth error instead of hanging with no output.
        // Set BEFORE `extra_env` below so a caller may deliberately override,
        // and it does not reset the helper list, so the per-session `--local`
        // coord helper — read earlier in git's config precedence — still wins
        // for coord-registered repos. See
        // `credential_helper::non_interactive_git_env` for the three layers,
        // the precedence rationale, and the named trade-off.
        crate::credential_helper::apply_non_interactive_git_env_pty(cmd);
        Self::apply_python_utf8_default(cmd, cfg!(windows));
    }

    /// Python UTF-8 mode for the session's Python on Windows.
    ///
    /// Windows Python's text I/O defaults to the ANSI code page (e.g. cp1252),
    /// so a session helper that prints a character outside it to a pipe
    /// crashes. That has published corrupted input: an almost-empty PR body
    /// that wiped coord's trailers (plan
    /// `2026-11-08-plan-stamp-and-pr-body-publish-doors-trust-a-corrupted-input-file`,
    /// Phase 3). `PYTHONUTF8=1` makes stdio and `open()` default to UTF-8.
    /// It does NOT change newline translation: a text-mode write on Windows
    /// still turns LF into CRLF, which the plan-stamp door's shape gate
    /// (qontinui-claude-config `land-plan-stamp.sh`) refuses instead.
    ///
    /// Set only on Windows, and only when the variable is not already set
    /// (inherited from the runner's own environment): an operator override,
    /// including `PYTHONUTF8=0`, wins. It runs before the caller's
    /// `extra_env`, so a caller can override it as well. This is the PTY seam;
    /// the headless agent-session seams apply the same rule through
    /// [`crate::terminal::apply_python_utf8_default_std`] /
    /// [`crate::terminal::apply_python_utf8_default_tokio`]. The runner's own
    /// Python subprocess is untouched.
    /// `is_windows` is a parameter so the rule is testable on every host.
    pub(crate) fn apply_python_utf8_default(cmd: &mut CommandBuilder, is_windows: bool) {
        if is_windows && cmd.get_env(PYTHONUTF8_ENV).is_none() {
            cmd.env(PYTHONUTF8_ENV, "1");
        }
    }

    /// The `CLAUDE_CONFIG_DIR` a caller pinned onto this PTY through
    /// `extra_env`, if any. An empty value is no pin.
    ///
    /// ONE reader for the two consumers that key a decision on it —
    /// [`Self::spawn`], where the pin is the authoritative account the
    /// spawn-time record binds, and `TerminalManager::create`, where a pin
    /// means the account is RESOLVED and workspace trust for the directory is
    /// derived for that one account rather than minted for every account on the
    /// box. Two readers of the same `(key, value)` list would be the drift the
    /// trust gate's conjunct 3 exists to catch.
    /// Remove the inherited delivered-policy marker pair
    /// ([`crate::session::spawn_prompt::POLICY_DELIVERED_SHA_ENV`] and
    /// [`crate::session::spawn_prompt::POLICY_DELIVERED_FILE_ENV`]) and the
    /// shell wrapper's composed-file pointer
    /// ([`crate::session::spawn_prompt::RUNNER_CONTEXT_FILE_ENV`]) from a
    /// DIRECT-EXEC child — a `claude` run directly has no wrapper to read the
    /// pointer, and a shell it later opens must not pick up the PARENT pane's
    /// file. Runs BEFORE the caller's `extra_env`, so a caller that
    /// sets the pair still wins and one that sets neither leaves the child with
    /// none. A shell pane is left alone: its pair is set or removed afterwards
    /// from the pane's own composed file.
    fn scrub_inherited_policy_marker(cmd: &mut CommandBuilder, is_shell_pane: bool) {
        if is_shell_pane {
            return;
        }
        cmd.env_remove(crate::session::spawn_prompt::POLICY_DELIVERED_SHA_ENV);
        cmd.env_remove(crate::session::spawn_prompt::POLICY_DELIVERED_FILE_ENV);
        cmd.env_remove(crate::session::spawn_prompt::RUNNER_CONTEXT_FILE_ENV);
    }

    pub(crate) fn caller_pinned_config_dir(extra_env: Option<&[(String, String)]>) -> Option<&str> {
        let var = Self::account_env_var()?;
        extra_env?
            .iter()
            .find(|(k, _)| k == var)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.trim().is_empty())
    }

    /// The environment variable that selects a PTY child's account: the Claude
    /// Code profile's [`AccountIsolation::EnvVar`]
    /// (`qontinui_runner_lib::cli_profile::account_env_var`), because the
    /// runner's account roster is a roster of Claude config dirs. `None` only if
    /// that profile stopped declaring one, in which case no account is pinned.
    ///
    /// [`AccountIsolation::EnvVar`]: qontinui_types::cli_session::AccountIsolation::EnvVar
    fn account_env_var() -> Option<&'static str> {
        use qontinui_runner_lib::cli_profile;
        cli_profile::account_env_var(&cli_profile::claude::PROFILE)
    }

    /// Environment variables naming the RUNNER's own tmux pane. A PTY child is
    /// not in that pane, but a tmux-aware program that finds them acts on the
    /// operator's tmux window anyway — Claude Code's agent teams split it
    /// (plan
    /// `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
    /// Phase 2 probe Q4, 2.1.285 on Linux). Removed from every PTY child.
    const INHERITED_TMUX_ENV: &[&str] = &["TMUX", "TMUX_PANE"];

    /// The final env mutations applied to a PTY child before it is spawned:
    /// the resolved-account pin, the inherited-tmux strip, the temp root, then
    /// the credential-value scrub.
    ///
    /// **Why the scrub is last.** Same class as the `CLAUDECODE` /
    /// `CLAUDE_CHILD_SESSION_ENV` strips in [`Self::apply_base_child_env`], but for
    /// credential VALUES: the runner inherits plaintext passwords (Windows
    /// USER-scope vars; the supervisor's forwarded auto-login password) and
    /// would otherwise hand them to every `claude` typed into a pane, where an
    /// `env` dump prints them into the transcript — the habitual
    /// `JWT|KEY|TOKEN|SECRET` redaction filter does not match `PASSWORD`. Name
    /// list and rationale: `crate::terminal::CREDENTIAL_VALUE_ENV_VARS`.
    ///
    /// It runs AFTER the caller-supplied `extra_env` loop, which makes the
    /// strip last-write-wins by construction: no present or future caller can
    /// reintroduce one of these names through `extra_env`. Placing it beside the
    /// marker strips would have left exactly that hole (no caller exploits it
    /// today, but nothing enforced it either).
    ///
    /// **Why it is a function.** Extracting it is what makes the production
    /// call site testable at all — `spawn` opens a real PTY and cannot run in a
    /// unit test, so with the scrub inlined there, deleting it reddened nothing.
    ///
    /// `caller_pinned_config_dir` says the caller already set `CLAUDE_CONFIG_DIR`
    /// through `extra_env` (backend continuation spawns, account-migration
    /// respawns). That pin is a deliberate per-session account choice and must
    /// not be clobbered by the process-global resolved dir, which may point at a
    /// different (or freshly-exhausted) account.
    pub(crate) fn finalize_child_env(
        cmd: &mut CommandBuilder,
        effective_claude_config_dir: Option<&str>,
        caller_pinned_config_dir: bool,
    ) {
        if !caller_pinned_config_dir {
            if let (Some(config_dir), Some(var)) =
                (effective_claude_config_dir, Self::account_env_var())
            {
                cmd.env(var, config_dir);
            }
        }

        // The runner's own tmux pane is not the child's — see
        // `INHERITED_TMUX_ENV`. Every PTY child, not only a directly-spawned CLI:
        // a CLI typed into a shell pane inherits the shell's environment.
        for var in Self::INHERITED_TMUX_ENV {
            cmd.env_remove(var);
        }

        Self::apply_session_temp_root(cmd, effective_claude_config_dir);

        crate::terminal::scrub_credential_env_pty(cmd);
    }

    /// The scratch root for one account: `<home>/.qontinui/scratch/<account>`,
    /// with `qontinui_dir` the ambient `~/.qontinui` (`ambient::qontinui_dir`).
    ///
    /// Split out from [`Self::apply_session_temp_root`] on purpose: it is the
    /// half that carries the PATH CONTRACT — the shape that must stay
    /// byte-identical to `install-claude-accounts.sh`'s
    /// `TMP_ROOT="$GEN_DIR/scratch"` — and it is the half that can be tested
    /// without mutating `$HOME` (or any other ambient input), which is
    /// process-global and would make the assertions race under a parallel test
    /// runner.
    ///
    /// `None` when the config dir names no usable account, which the caller
    /// treats as "leave `TMPDIR` alone".
    #[cfg(unix)]
    fn session_temp_root_for(
        qontinui_dir: &std::path::Path,
        scratch_root: Option<&std::path::Path>,
        config_dir: &str,
    ) -> Option<std::path::PathBuf> {
        let account = std::path::Path::new(config_dir)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            // A config dir naming a traversal component would escape the
            // scratch root; refuse rather than normalise.
            .filter(|n| *n != "." && *n != "..")?;
        // `QONTINUI_SCRATCH_ROOT` (already validated absolute by
        // `scratch_root_from_env`) replaces `<~/.qontinui>/scratch` whole; the
        // `<root>/<account>` shape below it is unchanged, so a session lands
        // where the installer's launcher (same knob) would put it.
        let base = match scratch_root {
            Some(r) => r.to_path_buf(),
            None => qontinui_dir.join("scratch"),
        };
        Some(base.join(account))
    }

    /// The operator's `QONTINUI_SCRATCH_ROOT`, when it is a usable value: an
    /// ABSOLUTE path. A relative value would resolve against whatever cwd the
    /// runner was started in, so it is ignored (the default root applies)
    /// rather than normalised, as `agent_worktree_root_inner` does for its own
    /// override. Pure on its input so tests need no process-global env.
    #[cfg(unix)]
    fn scratch_root_from_env(value: Option<&str>) -> Option<std::path::PathBuf> {
        let p = std::path::Path::new(value?);
        // A `..` component would let the root wander out of the tree the
        // operator named; refuse it as the account name's traversal is refused.
        if p.is_absolute()
            && !p
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            Some(p.to_path_buf())
        } else {
            None
        }
    }

    /// Point the child's `TMPDIR` at a per-account, DISK-BACKED scratch root.
    ///
    /// ## Why this is here and not left to the shell
    ///
    /// Claude Code resolves its temp root as `TMPDIR || TMP || TEMP || /tmp` and
    /// then announces `<root>/claude-<uid>/<project>/<session>/scratchpad` to
    /// every session as the place to write temporary files. On a systemd box
    /// `/tmp` is a **tmpfs**, so that directive spends MEMORY, and the memory it
    /// spends is charged to SWAP rather than to any filesystem a disk census
    /// reads.
    ///
    /// Measured on `merytshost` 2026-09-09: `/tmp` was a 185 GB tmpfs holding
    /// **97 GB**, swap was **96 % full**, RAM and PSI both read healthy, and
    /// `/tmp/claude-<uid>` held 92 GB of it — overwhelmingly Rust build output
    /// written into session scratchpads. `df` on `/` reported `849G free, 53%
    /// used` throughout.
    ///
    /// `install-claude-accounts.sh` already fixes this for a session an operator
    /// launches from a shell: the generated `claude-launchers.sh` sets `TMPDIR`
    /// to `$HOME/.qontinui/scratch/<account-dir>` for every account. **It cannot
    /// reach a session the runner spawns**, because the runner spawns `claude`
    /// directly and the child inherits the runner's own environment, which has
    /// no `TMPDIR`.
    ///
    /// Census of all 123 live `claude` processes on that box, split on when
    /// `claude-launchers.sh` was written (19 h before the measurement) — the
    /// split is exact, with no member in any other cell:
    ///
    /// | TMPDIR | parent | vs launcher | n |
    /// |---|---|---|---|
    /// | unset -> `/tmp` | `bash` / `tmux` | **PRE** | 104 |
    /// | **disk-backed** | `bash` | POST | **6** |
    /// | **unset -> `/tmp`** | **`qontinui-runner`** | POST | **13** |
    ///
    /// Read the two POST rows: every shell-launched session started since the
    /// launcher landed is disk-backed, and every runner-spawned one is not. The
    /// 104 PRE sessions are legacy and drain on their own. So the runner is not
    /// merely *a* remaining producer of tmpfs scratchpads — since the launcher
    /// landed it is the **only** one. This closes it at the same site that
    /// already pins `CLAUDE_CONFIG_DIR` per account.
    ///
    /// ## What it deliberately does NOT do
    ///
    /// - **It never overrides a `TMPDIR` the caller already supplied** through
    ///   `extra_env`. A caller that pinned one made a deliberate per-session
    ///   choice, exactly as `caller_pinned_config_dir` protects the account pin.
    /// - **It fails OPEN.** If the account dir cannot be resolved, if `$HOME` is
    ///   unset, or if the directory cannot be created, the child is spawned with
    ///   `TMPDIR` untouched. A session that starts with a suboptimal temp root
    ///   is strictly better than one that does not start — this is a resource
    ///   optimisation, never a precondition.
    /// - **It is Unix-only.** The tmpfs `/tmp` this exists for is a Unix
    ///   arrangement; on Windows `std::env::temp_dir()` is already disk-backed
    ///   and there is nothing to redirect.
    ///
    /// `QONTINUI_SCRATCH_ROOT` (absolute, no `..`) replaces the
    /// `<~/.qontinui>/scratch` base; install-claude-accounts.sh honours the same
    /// knob (qontinui-claude-config#3289). The rest of this note describes the
    /// default arrangement.
    ///
    /// The root shape is kept byte-identical to the installer's
    /// (`$HOME/.qontinui/scratch/<basename of CLAUDE_CONFIG_DIR>`) so a session
    /// spawned by the runner and one launched from the shell land in the SAME
    /// tree for the same account. Two roots for one account would double the
    /// population every reaper and census has to reason about, for no gain.
    /// The `~/.qontinui` half comes from `ambient::qontinui_dir()`, which
    /// honours `QONTINUI_HOME`, while the installer's `TMP_ROOT` is spelled
    /// from `$HOME` — so the byte-identity holds when `QONTINUI_HOME` is
    /// unset, which is every real launch (only tests and an explicit
    /// operator override set it).
    #[cfg(unix)]
    fn apply_session_temp_root(
        cmd: &mut CommandBuilder,
        effective_claude_config_dir: Option<&str>,
    ) {
        // The ONLY thing this arm does is resolve the ambient `~/.qontinui`
        // through the one seam (`ambient::qontinui_dir`); every decision lives
        // in the injectable twin below, so the tests exercise the real logic
        // rather than a copy of it.
        let qontinui_dir = qontinui_runner_lib::ambient::qontinui_dir();
        let scratch_root =
            Self::scratch_root_from_env(std::env::var("QONTINUI_SCRATCH_ROOT").ok().as_deref());
        Self::apply_session_temp_root_in(
            cmd,
            qontinui_dir.as_deref(),
            scratch_root.as_deref(),
            effective_claude_config_dir,
        );
    }

    /// [`Self::apply_session_temp_root`] with the `~/.qontinui` dir injected,
    /// so the tests can drive every arm without mutating a process-global the
    /// whole test binary shares.
    #[cfg(unix)]
    fn apply_session_temp_root_in(
        cmd: &mut CommandBuilder,
        qontinui_dir: Option<&std::path::Path>,
        scratch_root: Option<&std::path::Path>,
        effective_claude_config_dir: Option<&str>,
    ) {
        // NOTE, and it is the whole reason this is an unconditional SET rather
        // than the `is_some()` guard it started as: `CommandBuilder` SNAPSHOTS
        // the parent environment, so `get_env("TMPDIR")` answers with the
        // RUNNER's own inherited value — which on this fleet is either absent
        // or, on a runner launched from an account shell, that shell's account
        // root. A guard reading it cannot tell an inherited value from a
        // deliberate caller pin, and the inherited value is precisely the wrong
        // one this function exists to replace. Guarding on it made the whole
        // change a no-op wherever the runner had a TMPDIR at all, which its own
        // unit test caught.
        //
        // No caller sets `TMPDIR` through `extra_env` today (verified across
        // `src-tauri/src/`). If one ever needs to, thread an explicit
        // `caller_pinned_tmpdir: bool` in the way `caller_pinned_config_dir` is
        // threaded for the account pin — an explicit flag from the caller is
        // the ONLY thing that can carry that intent, for exactly the reason
        // above.

        // The account in force is whatever the account env var ends up being
        // -- the caller's pin when there is one, the resolved dir otherwise.
        // Reading it back off `cmd` covers both without restating the
        // precedence rule its caller already applied.
        let config_dir: String = match Self::account_env_var()
            .and_then(|var| cmd.get_env(var))
            .and_then(|v| v.to_str())
            .map(|s| s.to_string())
            .or_else(|| effective_claude_config_dir.map(|s| s.to_string()))
        {
            Some(d) => d,
            // No account in force at all. Fail open.
            None => return,
        };
        let qontinui_dir = match (qontinui_dir, scratch_root) {
            (Some(d), _) => d,
            // An explicit scratch root needs no home: `session_temp_root_for`
            // never reads `qontinui_dir` when the override is present.
            (None, Some(_)) => std::path::Path::new(""),
            // No home and no override, so no scratch root. Fail open.
            (None, None) => return,
        };
        let root = match Self::session_temp_root_for(qontinui_dir, scratch_root, &config_dir) {
            Some(r) => r,
            _ => return,
        };
        if std::fs::create_dir_all(&root).is_err() {
            // Fail open: an unwritable root must not stop a session spawning.
            return;
        }
        // 0700 to match the installer's `chmod 700`. A failure here is not
        // fatal either -- the directory exists and is usable; only its mode is
        // less tight than intended, and refusing to spawn over that would trade
        // a real outage for a hygiene preference.
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        }

        if let Some(root) = root.to_str() {
            cmd.env("TMPDIR", root);
        }
    }

    /// Non-Unix: `std::env::temp_dir()` is already disk-backed, so there is
    /// nothing to redirect and this is a no-op by construction rather than by
    /// an untaken branch.
    #[cfg(not(unix))]
    fn apply_session_temp_root(
        _cmd: &mut CommandBuilder,
        _effective_claude_config_dir: Option<&str>,
    ) {
    }

    /// Build the PTY child [`CommandBuilder`] from an optional program+args
    /// override (Decision 3).
    ///
    /// - `Some([program, args…])` → run `program` directly with `args` as the
    ///   session's child. The gate-continuation terminal branch uses this to
    ///   launch `claude "<prompt>"` so the prompt is visible in scrollback and
    ///   the session behaves identically to the operator launching it (no
    ///   PTY-readiness race, no shell wrapping).
    /// - `Some([])` (empty) → no program to run; fall back to the shell so we
    ///   never spawn an empty command.
    /// - `None` → [`Self::build_shell_command`], the interactive-shell path
    ///   every operator-opened terminal takes. Back-compat by construction.
    fn build_command_from(command: Option<Vec<String>>) -> CommandBuilder {
        match command {
            Some(parts) if !parts.is_empty() => {
                let mut cmd = CommandBuilder::new(&parts[0]);
                for arg in &parts[1..] {
                    cmd.arg(arg);
                }
                cmd
            }
            _ => Self::build_shell_command(),
        }
    }

    /// Build the platform-appropriate shell command, injecting shell integration if possible.
    fn build_shell_command() -> CommandBuilder {
        #[cfg(target_os = "windows")]
        {
            let mut cmd = CommandBuilder::new("powershell.exe");
            // Try to write and source the integration script. Fall back to plain -NoExit on failure.
            if let Some(script_path) =
                write_integration_script(PS1_INTEGRATION, "qontinui-shell-integration.ps1")
            {
                // -Command mode: dot-source the script then keep shell alive.
                // The script itself sources $PROFILE and sets up OSC 633 hooks.
                let source_cmd = format!(". '{}'", script_path.display());
                cmd.args(["-NoLogo", "-NoExit", "-Command", source_cmd.as_str()]);
            } else {
                cmd.args(["-NoLogo", "-NoExit"]);
            }
            cmd
        }
        #[cfg(not(target_os = "windows"))]
        {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
            let shell_name = std::path::Path::new(&shell)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let mut cmd = CommandBuilder::new(&shell);
            // Shell integration is shell-specific. `--rcfile` is a BASH flag —
            // passing it to zsh (the macOS default) fails with
            // "no such option: rcfile", so each shell needs its own mechanism.
            match shell_name {
                "zsh" => {
                    // zsh: point ZDOTDIR at a dir whose `.zshrc` is our
                    // integration (it re-sources the user's ~/.z* files). If we
                    // can't write it, fall through to a plain zsh that sources
                    // ~/.zshrc normally (no OSC 633, but a working terminal).
                    if let Some(zdotdir) = write_zsh_zdotdir(ZSH_INTEGRATION) {
                        cmd.env("ZDOTDIR", zdotdir.to_string_lossy().as_ref());
                    }
                }
                // bash (and the empty/unknown-path default) keep the --rcfile
                // path, with --login as the no-script fallback.
                "bash" | "" => {
                    if let Some(script_path) = write_integration_script(
                        BASH_INTEGRATION,
                        "qontinui-shell-integration.bash",
                    ) {
                        cmd.arg("--rcfile");
                        cmd.arg(script_path.to_string_lossy().as_ref());
                    } else {
                        cmd.arg("--login");
                    }
                }
                // Any other shell (fish, etc.): launch it plainly — never pass
                // bash-only flags it would reject.
                _ => {}
            }
            cmd
        }
    }

    /// The canonical PATH env-var key for the PTY child process. Windows env is
    /// case-insensitive with undefined duplicate-key resolution, so a shim
    /// prepended under a different casing than the inherited key can be shadowed
    /// by the original. We therefore always set the SAME casing the OS itself
    /// uses (`Path` on Windows, `PATH` elsewhere) and remove every inherited
    /// case-variant first (see [`Self::set_child_path`]).
    const PATH_ENV_KEY: &'static str = if cfg!(windows) { "Path" } else { "PATH" };

    /// Set the child's path env var to `value` under the single canonical key,
    /// removing every case-variant first so the child has EXACTLY ONE path key.
    ///
    /// Why this matters on Windows: the runner's own env var is `Path`;
    /// `portable_pty`'s `CommandBuilder` seeds the child from the parent env and
    /// a naive `cmd.env("PATH", …)` used to be able to leave the child with both
    /// an inherited `Path` (no shim) and an added `PATH` (shimmed), letting the
    /// loader resolve tools via the original `Path` and bypass the identity
    /// shim. Removing all three variants then setting the OS-preferred casing
    /// guarantees the shim-prepended value is the one Windows actually reads.
    ///
    /// (portable_pty 0.8 folds env keys case-insensitively on Windows, so this
    /// is belt-and-suspenders there; the removal is a harmless no-op when no
    /// variant is present, and the fix is correct regardless of the library's
    /// internal folding.)
    fn set_child_path(cmd: &mut CommandBuilder, value: &str) {
        cmd.env_remove("PATH");
        cmd.env_remove("Path");
        cmd.env_remove("path");
        cmd.env(Self::PATH_ENV_KEY, value);
    }

    /// Install `identity_dir` at the head of the child's path and tell the shim
    /// its own dir, under the single canonical key (see [`Self::set_child_path`]).
    ///
    /// The `identity_dir` is supplied rather than resolved here because the two
    /// callers get it differently and only one of them may write:
    /// [`Self::apply_identity_seam`] passes the dir
    /// `shim_materializer::materialize_identity` just brought into existence,
    /// and `config_report`'s G3 passes
    /// `shim_materializer::identity_dir_if_materialized`'s pure `stat`. The
    /// env mutation is one definition either way, so the report cannot carry a
    /// drifting second copy of what the PATH seam does — which matters more
    /// here than anywhere else in the seam, since `PATH` is the variable that
    /// decides which binary a child resolves.
    pub(crate) fn apply_identity_path_shim(
        cmd: &mut CommandBuilder,
        identity_dir: &std::path::Path,
    ) {
        // The base carries the user's toolchain dirs after the runner's own
        // entries (plan 2026-11-12-runner-hosted-linux-session-has-no-cargo-on-path).
        let base = child_base_path();
        let new_path = compose_child_path(base.as_deref(), &[identity_dir]);
        Self::set_child_path(cmd, &new_path);
        // The identity shim reads this to skip its own dir in the
        // real-tool scan (reusing the install shim's env contract).
        cmd.env(
            "QONTINUI_INSTALL_INTERCEPT_SHIM_DIR",
            identity_dir.to_string_lossy().as_ref(),
        );
    }

    /// The identity seam's fail-open PATH: no own dir prepended, foreign shim
    /// dirs still stripped, and the toolchain dirs [`child_base_path`] appends
    /// still carried. A runner with no PATH at all leaves the child's untouched.
    fn apply_fail_open_child_path(cmd: &mut CommandBuilder) {
        if let Some(base) = child_base_path() {
            Self::set_child_path(cmd, &compose_child_path(Some(&base), &[]));
        }
    }

    /// Extract the explicit session id a built PTY child command's argv NAMES,
    /// if any. Recognizes every flag that carries a CONCRETE id:
    ///
    /// - `--session-id <id>` / `--session-id=<id>`
    /// - `--resume <id>`     / `--resume=<id>`
    /// - `-r <id>`           (claude's short `--resume`; head-gated, below)
    ///
    /// Used by the identity seam to adopt the id a runner-launched
    /// direct-command spawn actually carries as its authoritative pin — so the
    /// recorded id equals the id the session runs under (no phantom). Returns
    /// `None` for the interactive-shell path, whose argv is the shell program
    /// and names no id.
    ///
    /// The resume forms are NOT optional extras: the account-migration respawn
    /// ([`crate::terminal::account_migration`]) composes its argv through
    /// [`crate::session::launch_spec::render_argv`], which renders
    /// `--resume <id>` and DROPS `--session-id`. Without them this function
    /// returned `None` for that whole class and the seam minted a fresh uuid no
    /// process ever ran under — an authoritative row unconfirmable by
    /// construction.
    ///
    /// `--continue` / `-c` name NO id (the CLI picks the most recent session on
    /// its own), so they deliberately do not match: there is nothing to adopt,
    /// and inventing an id would recreate the very phantom this exists to
    /// prevent. Mint-a-fresh-uuid stays the correct fallback there.
    ///
    /// PRECEDENCE — when argv somehow carries BOTH a session-id and a resume
    /// flag, the RESUME id wins, because that is the id the launched process
    /// will actually run under. This mirrors `launch_spec::render_argv` step 3
    /// ("Session — … resume takes precedence over session-id",
    /// `session/launch_spec.rs` `compose_flags` step 3), which emits `--resume` and
    /// omits `--session-id` when both are specified. Getting this backwards
    /// would re-introduce the phantom for that argv shape.
    fn explicit_session_id_from(cmd: &CommandBuilder) -> Option<String> {
        use qontinui_runner_lib::cli_profile;
        let argv = cmd.get_argv();
        // The id flags come from the child's CLI profile — see `argv_profile`.
        // A head no profile claims still has every profile's LONG flags read
        // (they are unambiguous), but never a short alias: `-r` is an
        // extremely common unrelated short flag.
        let flags: Vec<(&str, bool)> = match Self::argv_profile(argv) {
            Some(profile) => cli_profile::id_flags(profile),
            None => cli_profile::all()
                .iter()
                .flat_map(cli_profile::id_flags)
                .filter(|(flag, _)| flag.starts_with("--"))
                .collect(),
        };

        let mut session_id: Option<String> = None;
        let mut resume_id: Option<String> = None;

        let mut it = argv.iter().peekable();
        while let Some(arg) = it.next() {
            let s = arg.to_string_lossy();
            // `(is_resume, id)` for the flags that NAME an id; everything else
            // (including `--continue` / `-c`) falls through unmatched. A long
            // flag also matches its attached `--flag=<id>` form; a short alias
            // only as a whole token.
            let matched = flags.iter().find_map(|&(flag, is_resume)| {
                let rest = if flag.starts_with("--") {
                    s.strip_prefix(flag)?
                } else if s.as_ref() == flag {
                    ""
                } else {
                    return None;
                };
                Some((is_resume, rest))
            });
            let matched = matched.and_then(|(is_resume, rest)| {
                Self::flag_id_value(rest, &mut it).map(|v| (is_resume, v))
            });
            if let Some((is_resume, id)) = matched {
                let slot = if is_resume {
                    &mut resume_id
                } else {
                    &mut session_id
                };
                if slot.is_none() {
                    *slot = Some(id); // first occurrence of each class wins
                }
            }
        }

        // resume beats session-id (`launch_spec::compose_flags` step 3).
        resume_id.or(session_id)
    }

    /// The id a `--flag`-prefixed argv token names: the attached `=<id>` form,
    /// else the NEXT argv token. `None` when the token was only a glued prefix
    /// match (`--session-idX`, `--resumeX`), when no value follows, or when the
    /// following token does not look like an id.
    ///
    /// The next token is PEEKED and consumed only on acceptance, so a rejected
    /// lookahead (`--resume --session-id <id>`) stays visible to the scan.
    fn flag_id_value<'a, I>(rest: &str, it: &mut std::iter::Peekable<I>) -> Option<String>
    where
        I: Iterator<Item = &'a std::ffi::OsString>,
    {
        if let Some(attached) = rest.strip_prefix('=') {
            return Self::accept_id_value(attached);
        }
        if rest.is_empty() {
            let id = Self::accept_id_value(it.peek()?.to_string_lossy().as_ref())?;
            it.next(); // consume only once accepted
            return Some(id);
        }
        None // glued prefix match — not this flag
    }

    /// Accept a captured token as an explicit session id: non-empty, and not
    /// itself a flag. The flag guard is what keeps `--resume --verbose` from
    /// capturing `--verbose`, and `--resume` as the final arg from capturing
    /// nothing.
    ///
    /// Deliberately NOT a strict UUID gate: this argv is BUILT BY the runner's
    /// own direct-command callers, whose ids are passed through verbatim, and
    /// the pin must equal whatever the child actually runs under — uuid-shaped
    /// or not. (The UUID gate belongs on the untrusted side, where
    /// `process_capture::process_tree::parse_session_id_from_cmdline` scrapes a
    /// foreign process's command line.)
    fn accept_id_value(raw: &str) -> Option<String> {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('-') {
            return None;
        }
        Some(t.to_string())
    }

    /// What the identity seam does for a pane it could not put the identity
    /// shim in front of: start it anyway (fail-open), and say so when that
    /// costs the pane its argv session id.
    ///
    /// Env vars are still set, so a directly-invoked provider could still be
    /// pinned by a future absolute-path wrapper, but this terminal gets no PATH
    /// shim. The child PATH is still composed, with no own dir: an inherited
    /// foreign shim dir must not reach this child either (plan
    /// 2026-11-04-identity-shim-foreign-shim-ping-pong-…, Phase 2). A runner
    /// with no PATH at all leaves the child's untouched.
    ///
    /// Not silent: a `claude` pane that would have taken its session id from
    /// the shim ([`Self::pane_loses_shim_pin`]) now runs with none in argv, so
    /// the session census can identify it only by Claude Code's own
    /// `sessions/<pid>.json` record (plan
    /// `2026-11-21-a-live-claude-session-loses-its-sessions-pid-json-record`,
    /// Phase 2, route (c)) — one `warn!` names the pane. It returns `()`: this
    /// path never refuses a terminal.
    fn start_without_identity_shim(
        cmd: &mut CommandBuilder,
        terminal_id: &str,
        title: &str,
        pinned: &str,
    ) {
        // No own dir; foreign shim dirs stripped; the toolchain dirs
        // `child_base_path` appends still carried. A runner with no PATH at
        // all leaves the child's untouched.
        Self::apply_fail_open_child_path(cmd);
        if Self::pane_loses_shim_pin(cmd) {
            warn!(
                terminal_id = %terminal_id,
                title = %title,
                pinned_session_id = %pinned,
                "identity shim could not be materialized: this claude pane starts with no \
                 --session-id in argv (the pinned id is in its env only)"
            );
        }
    }

    /// Would this PTY child have taken its session id from the identity shim?
    /// True when argv's head is the BARE `claude` program name (resolved
    /// through `PATH`, where the shim sits) and its arguments make no session
    /// choice of their own — the exact case in which the shim appends
    /// `--session-id $QONTINUI_PINNED_SESSION_ID`. The session-choice token set
    /// is the Rust spelling the native shim also reads,
    /// [`qontinui_runner_lib::claude_env::claude_argv_chooses_session`]; the
    /// `.bash` / `.cmd` script shims still carry copies of it (plan-library
    /// follow-up edge `2ce2a5a6-da43-4585-a372-d533fb50b7e7`).
    ///
    /// False for a `claude` named by a path: it never reaches the PATH shim, so
    /// a missing shim changes nothing for it (that is route (d) of plan
    /// `2026-11-21-a-live-claude-session-loses-its-sessions-pid-json-record`,
    /// not route (c)). False for a shell pane: a `claude` typed in it later is
    /// the shim's question, not this spawn's.
    fn pane_loses_shim_pin(cmd: &CommandBuilder) -> bool {
        let argv = cmd.get_argv();
        let Some(head) = argv.first() else {
            return false;
        };
        let head = head.to_string_lossy();
        if head.contains(['/', '\\']) || !Self::argv_is_claude(argv) {
            return false;
        }
        let args: Vec<String> = argv
            .iter()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        !qontinui_runner_lib::claude_env::claude_argv_chooses_session(&args)
    }

    /// The CLI profile argv's head names
    /// ([`qontinui_runner_lib::cli_profile::profile_for_program`]: basename,
    /// case-insensitive, tolerant of a path and a Windows launcher suffix), or
    /// `None` for any other program (a shell, `cp`, a wrapper).
    ///
    /// Gates the SHORT resume aliases (`-r`) above. The long flags are
    /// unambiguous, but `-r` is an extremely common unrelated short flag
    /// (`cp -r`, `grep -r`, `ls -r`) and this seam builds a command for
    /// ARBITRARY direct spawns — an ungated `-r` could pin a path as a session
    /// id. This mirrors the identity shim, which reaches its own
    /// user-chose-session scan (`bin/qontinui_shim.rs::user_chose_session`) only
    /// after `detect_identity_tool` has matched argv0 to a profile.
    fn argv_profile(
        argv: &[std::ffi::OsString],
    ) -> Option<&'static qontinui_types::cli_session::CliProfile> {
        qontinui_runner_lib::cli_profile::profile_for_program(&argv.first()?.to_string_lossy())
    }

    /// Whether argv's head names the Claude CLI ([`Self::argv_profile`]).
    fn argv_is_claude(argv: &[std::ffi::OsString]) -> bool {
        Self::argv_profile(argv)
            .is_some_and(|p| p.id == qontinui_runner_lib::cli_profile::claude::ID)
    }

    /// Install-interception env-seam (plan §4 Phase 1). Behind the master flag
    /// `QONTINUI_INSTALL_INTERCEPT_ENABLED` (default OFF). When ON, materialize
    /// the per-terminal PATH-shim bin dir and mutate the child `cmd`:
    /// prepend the shim dir to `PATH`, set `QONTINUI_INSTALL_INTERCEPT_PORT`
    /// (the BOUND runner port) + `QONTINUI_INSTALL_INTERCEPT_MODE` (the
    /// runner-env-resolved `observe`/`gate` — plan §3 step 3; default observe).
    ///
    /// Fail-open: a materialize failure injects nothing (the terminal still
    /// spawns, un-shimmed). When OFF, this is a pure no-op — the child env is
    /// byte-identical to pre-interception.
    ///
    /// The prepended value is written under the OS-canonical path key via
    /// [`Self::set_child_path`], which first removes every inherited case-variant
    /// (`PATH`/`Path`/`path`) — on Windows the runner env var is `Path`, so
    /// setting a bare `"PATH"` could leave the original `Path` (un-shimmed) to
    /// win the loader's case-insensitive resolution.
    ///
    /// `identity_dir` is the identity seam's dir when that seam injected one.
    /// The child PATH is rebuilt from the runner's own, so it must carry the
    /// identity dir again: until plan
    /// `2026-11-04-identity-shim-foreign-shim-ping-pong-and-secondary-runner-pty-socket-overflow`
    /// Phase 2 this seam re-read the runner's PATH and silently DROPPED the
    /// identity prepend whenever interception was on.
    ///
    /// `base_dir` is where the per-terminal shim dir is materialized (and stale
    /// ones swept): production passes `std::env::temp_dir()`, a test its own
    /// fixture dir so it never has to repoint the process's temp dir.
    fn apply_install_intercept_env(
        cmd: &mut CommandBuilder,
        terminal_id: &str,
        identity_dir: Option<&std::path::Path>,
        base_dir: &std::path::Path,
    ) {
        use crate::install_effects_producer::intercept::shim_materializer;

        if !shim_materializer::intercept_enabled() {
            return; // ships dark — byte-identical child env
        }
        let port = crate::mcp::types::bound_port();
        // The MODE the terminal gets is resolved from the runner's OWN env
        // (`QONTINUI_INSTALL_INTERCEPT_MODE`; default observe, `gate` enables
        // Phase-3 gating, anything else fails open to observe — plan §3 step 3).
        let mode = shim_materializer::resolve_mode();
        let seam = match shim_materializer::materialize(base_dir, terminal_id, port, mode) {
            Some(s) => s,
            None => return, // fail-open: couldn't write shims ⇒ inject nothing
        };

        let base = child_base_path();
        let own_dirs: Vec<&std::path::Path> = identity_dir
            .into_iter()
            .chain(std::iter::once(seam.shim_dir.as_path()))
            .collect();
        let new_path = compose_child_path(base.as_deref(), &own_dirs);
        Self::set_child_path(cmd, &new_path);
        cmd.env(shim_materializer::PORT_ENV, seam.port.to_string());
        cmd.env(shim_materializer::MODE_ENV, &seam.mode);
        // Tell the compiled `.exe` stub its own dir so its real-tool PATH scan
        // can skip it even if `current_exe()` is unavailable (plan §6 / §4
        // Phase 4 — the `qontinui-shim` stub reads this).
        cmd.env(
            "QONTINUI_INSTALL_INTERCEPT_SHIM_DIR",
            seam.shim_dir.to_string_lossy().as_ref(),
        );
        info!(
            terminal_id = %terminal_id,
            shim_dir = %seam.shim_dir.display(),
            port = seam.port,
            mode = %seam.mode,
            "install-intercept: shim dir injected onto terminal PATH"
        );
    }

    /// Always-on session-restore identity seam (plan §3b). NOT gated by any
    /// flag — the out-of-box guarantee. For EVERY terminal:
    ///
    /// 1. Generate a per-terminal session UUID (`QONTINUI_PINNED_SESSION_ID`).
    /// 2. Inject it + `QONTINUI_TERMINAL_ID` + the bound loopback port into the
    ///    child env (the identity shim reads them to pin + confirm).
    /// 3. Materialize the always-on identity shims (`claude` pins, `codex`
    ///    signals a read-back) and prepend their dir to `PATH`, so a
    ///    hand-started CLI's session is identified.
    /// 4. Record the session AUTHORITATIVELY at spawn via
    ///    [`crate::commands::terminal::record_pinned_session_open`] — identity is
    ///    fixed with zero round-trip; the hook POST is confirmation/liveness
    ///    only (§3b determinism mechanism). Skipped when the launched CLI does
    ///    not take a pinned id ([`Self::spawn_record_provider`]).
    ///
    /// Fail-open at every step: a materialize failure injects nothing (the
    /// terminal still spawns un-shimmed); a missing lifecycle store skips the
    /// record (the confirming hook still records via `/control/session-open`).
    ///
    /// Returns [`IdentitySeamOutcome`]: the pinned session id — the one value
    /// that is never fail-open here, because step 1 always produces it, and
    /// which the caller keeps on the session ([`Self::pinned_session_id`]) for
    /// the coord registration — plus what this session's coord-mcp provisioning
    /// actually did, which only this seam knows and which the caller needs in
    /// order to render an honest briefing.
    ///
    /// `Err` is the one refusal this seam makes, and it is made before anything
    /// is recorded: `spawn_tenant` names a tenant the session's coord-mcp
    /// credential cannot be issued for — see
    /// [`crate::coord_mcp::SpawnTenantRefusal`].
    #[allow(clippy::too_many_arguments)]
    fn apply_identity_seam(
        cmd: &mut CommandBuilder,
        terminal_id: &str,
        app_handle: &AppHandle,
        cwd: &str,
        title: &str,
        page_id: &str,
        // The EFFECTIVE Claude config dir the caller resolved for this PTY child
        // (caller pin, else the resolved account). Stamped onto the spawn-time
        // authoritative record so an autonomous boot-resume runs under the
        // CORRECT account. `None` = default account (no CLAUDE_CONFIG_DIR).
        config_dir: Option<String>,
        // The caller's chosen tenant, BEFORE the kill switch — resolved below.
        spawn_tenant: Option<uuid::Uuid>,
        // The served-corpus measurement, started before this seam so it runs
        // alongside it; joined below.
        served_probe: crate::served_corpus::ProbeHandle,
    ) -> Result<IdentitySeamOutcome, String> {
        use crate::install_effects_producer::intercept::shim_materializer;
        use tauri::Manager;

        // 1 + 2. Pin the child's session identity and inject it as env.
        // Whether the spawn's argv NAMED the id (`--resume <id>` /
        // `--session-id <id>`) rather than this seam minting it: a pane
        // spawned to run a named session is that session's own (step 4).
        let pinned_from_argv = Self::explicit_session_id_from(cmd).is_some();
        let pinned = Self::pin_child_session_identity(cmd, terminal_id);
        // The identity shim's confirmation POST targets the runner loopback on
        // this port. Inject it even when install-interception is OFF so the
        // confirmation works out of the box (the var is shared but harmless when
        // install interception is dark — no install shims are on PATH then).
        let port = crate::mcp::types::bound_port();
        cmd.env(shim_materializer::PORT_ENV, port.to_string());

        // ---- Claude SessionStart hook delivery (plan §4, Phase 2) -----------
        // Materialize the bundled `--settings` hook into the runner's OWN
        // app-data dir (~/.qontinui/runner/session-restore/) — NEVER ~/.claude —
        // and inject its absolute path. The identity shim's `claude` wrapper
        // appends `--settings $that` (additive: Claude merges the hook on top of
        // any ~/.claude config WITHOUT writing to it). The SessionStart hook then
        // POSTs a confirmation/liveness signal to /control/session-open on
        // startup AND --resume. Fail-open: a materialize failure injects nothing
        // (identity still rides the spawn-time --session-id pin; only the
        // confirmation hook is absent).
        let hook_dir = crate::session::claude_hook::session_restore_dir();
        // Phase 0 instrumentation: 4 hook files + 3 `set_executable` calls per
        // spawn, with no content/mtime skip.
        let hook_span =
            tracing::debug_span!("terminal_spawn.claude_hook_materialize", terminal_id = %terminal_id)
                .entered();
        let hook_result = crate::session::claude_hook::materialize(&hook_dir);
        drop(hook_span);
        match &hook_result {
            Some(settings_path) => {
                cmd.env(
                    crate::session::claude_hook::CLAUDE_SETTINGS_ENV,
                    settings_path.to_string_lossy().as_ref(),
                );
            }
            None => {
                // Hook delivery off for this terminal — identity is still pinned
                // + recorded at spawn below; only the confirmation hook is absent.
            }
        }

        // ---- Universal coord-mcp delivery (mcp-config-universal-provisioning) --
        // Give EVERY device-scope session coord-mcp with zero setup — a plain
        // hand-typed `claude` in an arbitrary cwd, a restore-re-spawned session, a
        // fresh install — by materializing a runner-owned DEVICE `--mcp-config`
        // file (app-data, never the cwd) and exporting its path as
        // QONTINUI_MCP_CONFIG. The identity shim appends `--mcp-config $that` for
        // claude, exactly parallel to the `--settings` hook above.
        //
        // SKIP when the cwd already declares a coord-mcp server in its own
        // `.mcp.json`: the operator's repo-root config, or a gate-continuation
        // terminal whose device `.mcp.json` was written by
        // `provision_coord_mcp_for_session` BEFORE this spawn. Re-injecting would
        // give the session two coord-mcp entries racing the per-workdir nonce, and
        // the loser 401s / shows FAILED — so let the existing file own it.
        //
        // DEVICE scope only + fail-open/fail-closed: this seam runs solely for
        // interactive + continuation terminals (headless agent subprocesses use a
        // separate direct-spawn path), so it can never elevate an agent session;
        // and `provision_coord_mcp_config_file` returns None on an unresolvable
        // bound port — then we inject nothing (no broken `--mcp-config`),
        // mirroring the `--settings` fail-open.
        //
        // Phase 4 (plan 2026-08-24-headless-box-has-no-working-coord-credential-
        // door): that None arm now RECORDS itself. It used to be silent on the
        // stated ground that a cwd breadcrumb is pollution — but the file's
        // absence was then ambiguous between "healthy", "not yet probed" and
        // "provisioning never ran", and the third is exactly the state that let a
        // box sit un-provisioned with nothing observable. A spawn that provisions
        // nothing leaves a NOT PROVISIONED breadcrumb naming the reason; a spawn
        // that DOES provision clears any stale one, so the marker never outlives
        // the condition it describes.
        //
        // THIS terminal's id is passed through: it keys both the app-data
        // filename and the minted nonce binding, so two terminals sharing one
        // cwd get two config files and two live nonces instead of racing a
        // single per-workdir one. That is what makes coord-caller
        // self-identification resolvable — the proxy maps `nonce → terminal_id
        // → the open lifecycle record → claude_session_id`, all 1:1, where the
        // workdir leg is 1:N and could only ever guess.
        // What this session's coord-mcp provisioning actually did. Returned to
        // the caller so the briefing it renders next can gate the memory clause
        // on THIS session's outcome rather than on a runner-level property (plan
        // `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`).
        let coord_mcp = {
            // Phase 0 instrumentation: `.mcp.json` read+parse and, on the
            // provisioning branch, a nonce registration that re-encrypts the
            // WHOLE secure-storage token store (B2).
            let _span =
                tracing::debug_span!("terminal_spawn.coord_mcp_provision", terminal_id = %terminal_id)
                    .entered();
            // The whole decision — skip for a cwd that declares coord-mcp, else
            // provision a per-terminal config, and refuse a spawn tenant either
            // arm cannot carry — lives in `coord_mcp::deliver_terminal_coord_mcp`
            // so it is testable without a PTY. A refusal returns before the
            // child PROCESS is spawned (the PTY pair opened above is simply
            // dropped) and before the session is recorded.
            let delivered = crate::coord_mcp::deliver_terminal_coord_mcp(
                cwd,
                terminal_id,
                spawn_tenant,
                crate::coord_mcp::resolve_bound_api_port(),
            )
            .map_err(|refusal| {
                warn!(terminal_id = %terminal_id, cwd = %cwd, "{refusal}");
                refusal.to_string()
            })?;
            if let Some(cfg_path) = &delivered.config_path {
                cmd.env(
                    crate::coord_mcp::MCP_CONFIG_ENV,
                    cfg_path.to_string_lossy().as_ref(),
                );
                info!(
                    terminal_id = %terminal_id,
                    path = %cfg_path.display(),
                    "coord-mcp: QONTINUI_MCP_CONFIG injected for universal --mcp-config delivery"
                );
            }
            delivered.delivery
        };

        // 3. Materialize the always-on identity shims + prepend their dir.
        // Phase 6 (B2): the dir is CONTENT-ADDRESSED per runner build and
        // shared by every terminal, so this costs 4 rendered scripts + 2 exe
        // copies + a hardlink ONCE per build instead of once per spawn. See
        // `shim_materializer::identity_build_tag` for the staleness check that
        // replaces the old "every spawn re-copies, so it is accidentally
        // fresh" behavior.
        let base_dir = std::env::temp_dir();
        let shim_span =
            tracing::debug_span!("terminal_spawn.shim_materialize", terminal_id = %terminal_id)
                .entered();
        let identity = shim_materializer::materialize_identity(&base_dir);
        drop(shim_span);
        match &identity {
            Some(identity_dir) => {
                Self::apply_identity_path_shim(cmd, identity_dir);
                info!(
                    terminal_id = %terminal_id,
                    identity_dir = %identity_dir.display(),
                    "session-restore: always-on identity shim dir injected onto terminal PATH"
                );
            }
            // Fail-open, and the whole arm is this one call: it returns `()`,
            // so it has no way to refuse the pane.
            None => Self::start_without_identity_shim(cmd, terminal_id, title, &pinned),
        }

        // 4. Record AUTHORITATIVELY at spawn (zero transcript race). The
        // lifecycle store is shared in Tauri state by main.rs; absent in test
        // fixtures / a boot window — then the confirming hook records instead.
        if let Some(store) = app_handle
            .try_state::<std::sync::Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
        {
            // Phase 0 instrumentation: B1 — a full-map clone + whole-file JSON
            // rewrite + a full-registry snapshot-history line, i.e. the O(N)
            // term in spawn latency.
            let _span =
                tracing::debug_span!("terminal_spawn.record_open", terminal_id = %terminal_id)
                    .entered();
            match Self::spawn_record_provider(Self::argv_profile(cmd.get_argv())) {
                Some(provider) => {
                    crate::commands::terminal::record_pinned_session_open(
                        store.inner(),
                        pinned.clone(),
                        terminal_id.to_string(),
                        // The effective account dir placed into the PTY env —
                        // stamped authoritatively at spawn so restore is
                        // account-correct without waiting on the hook echo. The
                        // store normalizes empty→None.
                        config_dir,
                        cwd.to_string(),
                        title.to_string(),
                        page_id.to_string(),
                        0,
                        provider.to_string(),
                        None,
                    );
                    // An id the argv named may be an EXISTING session's,
                    // re-opened here — which the ordinary open leaves
                    // unmarked. The pane was spawned for this session, so the
                    // session's own spawn facts stand as the pane's: mark it
                    // the pane's donor (review r12 A1). A minted pin is a
                    // brand-new record the open already marked.
                    if pinned_from_argv {
                        crate::commands::terminal::mark_spawned_pane_native(
                            store.inner(),
                            &pinned,
                            terminal_id,
                            "spawn seam (argv-named id)",
                        );
                    }
                    info!(
                        terminal_id = %terminal_id,
                        session_id = %pinned,
                        provider = %provider,
                        "session-restore: session recorded authoritatively at spawn"
                    );
                }
                None => info!(
                    terminal_id = %terminal_id,
                    "session-restore: the launched CLI does not take a pinned id — nothing \
                     recorded at spawn; its identity shim's start signal drives the read-back"
                ),
            }
        }

        // The served-corpus measurement for the briefing's header line,
        // started before this seam and joined here. The join returns within
        // `PROBE_BUDGET + PROBE_COLLECT_GRACE` of the START whatever process
        // creation costs (a git that could not start in time reads
        // `UNKNOWN(timed-out)`; one that started late is killed, never waited
        // on), and is fail-soft: every failure is an `UNKNOWN (<reason>)` token.
        // The span covers the JOIN: what the operator still waits for.
        let served = {
            let _span =
                tracing::debug_span!("terminal_spawn.served_corpus_probe", terminal_id = %terminal_id)
                    .entered();
            served_probe.join()
        };

        Ok(IdentitySeamOutcome {
            pinned_session_id: pinned,
            coord_mcp,
            served,
            hook_carrier: hook_result,
            identity_dir: identity,
        })
    }

    /// The provider the spawn-time record is stamped with, or `None` when the
    /// pinned id cannot be the session's id and nothing may be recorded.
    ///
    /// - A directly-launched CLI whose profile PINS its id: that profile.
    /// - A directly-launched CLI that does not (Codex reads its own id back,
    ///   an unknown identity is unverified): `None`. The pin would name a
    ///   session the CLI never runs under; the read-back records the real one.
    /// - A shell pane (no CLI in argv): Claude. The pane's pinned id is
    ///   speculative — it becomes a session id only when the Claude identity
    ///   shim hands it to a hand-typed `claude` as `--session-id`, Claude being
    ///   the only profile that pins. A Codex launch in the pane supersedes it
    ///   (`session::codex_capture::record_captured_session`).
    fn spawn_record_provider(
        launched: Option<&'static qontinui_types::cli_session::CliProfile>,
    ) -> Option<&'static str> {
        use qontinui_types::cli_session::IdentitySource;
        match launched {
            None => Some(qontinui_runner_lib::cli_profile::claude::ID),
            Some(profile) => match profile.identity {
                IdentitySource::Pinned { .. } => Some(profile.id.as_str()),
                IdentitySource::ReadBack { .. } | IdentitySource::Unknown => None,
            },
        }
    }

    /// Steps 1 + 2 of [`Self::apply_identity_seam`]: settle the session id
    /// this PTY child runs under and inject it as env. Returns that id — the
    /// same string the child sees as `QONTINUI_PINNED_SESSION_ID`, by
    /// construction — so what the runner registers the session under and what
    /// the session reports itself as cannot drift apart.
    ///
    /// If the PTY child command's argv NAMES a session id — `--session-id
    /// <id>` (the gate-continuation / runner-launched direct-command path
    /// builds `[claude, --session-id, <id>, …]`) or `--resume <id>` / `-r
    /// <id>` (the account-migration respawn path builds `[claude, …,
    /// --resume, <id>]` and carries NO `--session-id`) — ADOPT that id as the
    /// authoritative pin instead of minting a fresh one. Otherwise the seam
    /// would record a fresh uuid the session never runs under (the identity
    /// shim's don't-double-pin passes the explicit id straight through), and
    /// the caller's own capture-hint record would carry the REAL id — a
    /// two-record split where the seam's row is a phantom. Recording the id
    /// the command actually carries makes recorded id == run id == the id
    /// that gets the SessionStart confirmation hook (plan Phase 2). When no
    /// explicit id is present (the interactive-shell path), generate one.
    ///
    /// The identity env is ALWAYS injected (zero-setup capture).
    fn pin_child_session_identity(cmd: &mut CommandBuilder, terminal_id: &str) -> String {
        use crate::install_effects_producer::intercept::shim_materializer;

        let pinned =
            Self::explicit_session_id_from(cmd).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        cmd.env(shim_materializer::TERMINAL_ID_ENV, terminal_id);
        cmd.env(shim_materializer::PINNED_SESSION_ID_ENV, &pinned);
        pinned
    }

    /// Assign a process to the Windows Job Object for crash safety.
    #[cfg(target_os = "windows")]
    fn assign_to_job_object(pid: u32) {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_ALL_ACCESS};

        unsafe {
            let handle = OpenProcess(PROCESS_ALL_ACCESS, 0, pid);
            if !handle.is_null() && !std::ptr::eq(handle, INVALID_HANDLE_VALUE as *mut _) {
                // SAFETY: `handle` is the OpenProcess result validated on the
                // line above and closed on the line below.
                qontinui_runner_win32::assign_process_to_job(handle as _);
                CloseHandle(handle as _);
            }
        }
    }

    /// Write data (keystrokes) to the PTY stdin.
    ///
    /// This is the SINGLE funnel for terminal input — every write surface
    /// (Tauri `terminal_write`, HTTP `write_terminal_handler`, the WS input
    /// loop, transports, backend relay) routes through here, so the
    /// typed-input observer ([`Self::observe_input`]) covers every present
    /// and future write path. Observation happens AFTER the bytes hit the
    /// PTY and the writer lock is released — it never delays keystrokes.
    ///
    /// `caller` names the producer (see [`PtyWriteCaller`]). It is logged at
    /// `debug!` only — most writes are single keystrokes, and an `info!` per
    /// key would flood the log — and recorded in the `last_write` slot
    /// ([`Self::last_input`]) once the bytes are on the wire.
    pub fn write(&self, data: &[u8], caller: PtyWriteCaller) -> Result<(), String> {
        // -- LIVENESS GATE ------------------------------------------------
        //
        // The funnel is the only honest place for this. Writing to an exited
        // PTY does not fail at the OS layer: the pty master is still open, so
        // `write_all` and `flush` both succeed and every surface above
        // returned a GREEN result for input that reached no process. HTTP
        // answered `200 {"written":7}` and the Tauri command answered
        // `success:true` on a terminal whose own `/terminals` row reported
        // `isAlive:false` at that same moment.
        //
        // Gating the two HTTP/IPC call sites alone would leave the WS input
        // loop, the transports and the backend relay unguarded, so the check
        // lives here -- where `write` already documents itself as the SINGLE
        // funnel for terminal input, and where every future write surface
        // inherits it for free.
        self.liveness_gate()?;
        {
            let mut writer = self
                .writer
                .lock()
                .map_err(|e| format!("Writer lock poisoned: {}", e))?;
            // Under the writer lock, so the tag is the one of THIS write. An
            // empty write never reaches the pane's writer, so it notes no tag:
            // one noted here would ride the next write that skips the funnel.
            if !data.is_empty() {
                self.io.note_writer(&caller.tag());
            }
            writer
                .write_all(data)
                .map_err(|e| format!("Failed to write to PTY: {}", e))?;
            writer
                .flush()
                .map_err(|e| format!("Failed to flush PTY: {}", e))?;
            debug!(
                terminal_id = %self.id,
                caller = %caller,
                bytes = data.len(),
                "terminal pty write"
            );
            let slot = if is_terminal_control_response(data) {
                InputSlot::ControlResponse
            } else {
                InputSlot::Write
            };
            // Operator-input episode (`super::operator_input`): after the
            // control-response exclusion, so the emulator's own replies are not
            // input, and never `data`. Under the writer lock, which serializes
            // one terminal's latch; it waits only on leaf locks held for a copy,
            // a `try_send` or a consumer spawn (see `on_input`), never on the
            // PTY reader.
            if slot == InputSlot::Write && !data.is_empty() {
                super::operator_input::on_input(self, &caller, chrono::Utc::now().timestamp());
            }
            // Recorded while the writer lock is still held, so the input
            // funnel folds writes in the order their bytes reached the PTY —
            // the draft fold is order-dependent (Phase 80). Lock order is
            // always writer → last_input; nothing takes them the other way.
            self.record_input(
                PtyInputObservation {
                    caller,
                    at: Instant::now(),
                    bytes: data.len(),
                },
                slot,
                slot.funnel_kind(),
                data,
            );
        } // writer lock released before the typed-line observation

        self.observe_input(data);
        Ok(())
    }

    /// Accept typed input: the door for what comes from a keyboard, near or far.
    ///
    /// It never waits for a program that does not read, unlike [`Self::write`],
    /// which the terminal's typing thread calls. So `Ok` means accepted. A
    /// terminal that has exited refuses it ([`TERMINAL_EXITED`]), and so does one
    /// where too much waits ([`TERMINAL_INPUT_FULL`]).
    pub fn type_input(self: &Arc<Self>, data: &[u8], caller: PtyWriteCaller) -> Result<(), String> {
        self.liveness_gate()?;
        if !self.io.writer_can_block() {
            return self.write(data, caller);
        }
        // Not an `Arc`: an idle typing thread must not keep a dropped pane alive.
        let session = Arc::downgrade(self);
        self.typed
            .push(data, caller, move |data, caller| match session.upgrade() {
                Some(session) => session.write(data, caller),
                None => Err("the terminal is gone".to_string()),
            })
    }

    /// Wait until what was typed by now is written, `limit` at the longest.
    pub(super) fn flush_typed(&self, limit: Duration) -> bool {
        self.typed.wait_through(limit)
    }

    /// The liveness gate [`Self::write`] runs before touching the writer:
    /// `Err` carrying the typed [`TERMINAL_EXITED`] prefix once the process
    /// behind the PTY has exited.
    fn liveness_gate(&self) -> Result<(), String> {
        if self.is_alive() {
            return Ok(());
        }
        Err(format!(
            "{}: terminal {} is not writable -- its process exited with code {}.",
            TERMINAL_EXITED,
            self.id,
            match self.exit_code() {
                Some(code) => code.to_string(),
                None => "unknown".to_string(),
            }
        ))
    }

    /// Would a [`Self::write`] be accepted right now? Answers WITHOUT writing.
    ///
    /// Plan `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`
    /// (A1, the write probe). It runs exactly the liveness gate `write` runs,
    /// then checks the writer lock is not poisoned (a poisoned lock is the one
    /// other way `write` refuses before any byte moves). It is as strong as a
    /// real write's `Ok`: a write to an exited PTY succeeds at the OS layer
    /// (see `write`'s own comment), so the liveness gate is the only fact about
    /// the PTY a successful write proves.
    ///
    /// It records NOTHING — no `last_input` slot, no `observe_input` — because a
    /// zero-byte `write` would land a 0-byte observation in `last_write`, which
    /// the phantom-turn detector reads as operator input: a probe that changed
    /// the neighbouring measurement. `is_poisoned` never blocks, so the probe
    /// cannot park the relay's serial read loop behind a slow PTY write.
    pub fn probe_writable(&self) -> Result<(), String> {
        self.liveness_gate()?;
        if self.typed.is_full() {
            return Err(format!(
                "{TERMINAL_INPUT_FULL}: terminal {} does not read its input, and no more can wait.",
                self.id
            ));
        }
        if self.writer.is_poisoned() {
            return Err(format!(
                "terminal {} is not writable -- its PTY writer lock is poisoned.",
                self.id
            ));
        }
        Ok(())
    }

    /// The pane's input funnel: its composer draft state and the
    /// writer-tagged input history (plan
    /// `2026-10-28-one-session-lifecycle-authority` Phase 80). A snapshot.
    pub fn input_funnel(&self) -> super::input_funnel::InputFunnel {
        self.last_input
            .lock()
            .map(|g| g.funnel.clone())
            .unwrap_or_else(|e| e.into_inner().funnel.clone())
    }

    /// The composer's draft state, as the input funnel reads it — the
    /// lifecycle kernel's I axis. `Draft` for a runner-inserted draft.
    pub fn draft_state(&self) -> super::input_funnel::PaneDraftState {
        if self.typed.is_waiting() {
            return super::input_funnel::PaneDraftState::Unknown {
                reason: super::input_funnel::DraftUnknownReason::InputWaiting,
            };
        }
        let slots = self.last_input.lock().unwrap_or_else(|e| e.into_inner());
        slots.funnel.draft_state().clone()
    }

    /// This process spawned the pane: its input funnel has seen every byte
    /// written into it. Only the local spawn path calls this; an adopted
    /// holder pane or a remote mirror is built by `spawn_with_io` alone and
    /// keeps reading UNKNOWN.
    pub(crate) fn mark_input_funnel_observed_from_spawn(&self) {
        let mut slots = self.last_input.lock().unwrap_or_else(|e| e.into_inner());
        slots.funnel.mark_observed_from_spawn();
    }

    /// When input was last written to this PTY (wall clock, unix millis),
    /// through either choke point and from any producer; `None` when none has
    /// been since this process created the session. Never a terminal control
    /// response.
    pub fn last_input_at_ms(&self) -> Option<i64> {
        Some(self.last_input_wall_ms.load(Ordering::Acquire)).filter(|&ms| ms > 0)
    }

    /// A snapshot of who last wrote to this PTY, through either choke point.
    pub fn last_input(&self) -> PtyInputSlots {
        self.last_input
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// Store `obs` in `slot`. A poisoned lock is recovered rather than
    /// skipped: the slot is diagnostic evidence, and silently losing it on one
    /// panic elsewhere would make the phantom-turn detector read "no input" —
    /// the exact false positive it must not produce.
    ///
    /// The same event is folded into the input funnel under the same lock, as
    /// `kind` — which differs from `slot` for one case: a `submit_prompt`
    /// paste fills the `Submit` slot (the phantom-turn detector's question)
    /// but folds as an `Insert` until its CR is written
    /// ([`Self::fold_submit_enter`]). `data` is the written bytes for a
    /// `Write` (the draft fold reads them — never stored), and ignored for the
    /// paste kinds. Callers hold the writer lock, so folds follow wire order.
    fn record_input(
        &self,
        obs: PtyInputObservation,
        slot: InputSlot,
        kind: super::input_funnel::InputKind,
        data: &[u8],
    ) {
        if slot != InputSlot::ControlResponse && obs.bytes > 0 {
            // Every producer counts, the runner's own automated writes
            // included: for the wind-down floor an extra restart only fails
            // closed.
            self.last_input_wall_ms
                .fetch_max(chrono::Utc::now().timestamp_millis(), Ordering::AcqRel);
        }
        let mut slots = self.last_input.lock().unwrap_or_else(|e| e.into_inner());
        slots
            .funnel
            .record(obs.caller.clone(), kind, obs.at, obs.bytes, data);
        match slot {
            InputSlot::Write => slots.last_write = Some(obs),
            InputSlot::Submit => slots.last_submit = Some(obs),
            InputSlot::Insert => slots.last_insert = Some(obs),
            InputSlot::ControlResponse => slots.last_control_response = Some(obs),
        }
    }

    /// Fold a `submit_prompt`'s submitting CR into the input funnel, once it
    /// is on the wire: the composer — the paste and any draft it joined — is
    /// submitted. Funnel only: the `Submit` slot was filled when the paste was
    /// written, which is what the phantom-turn detector needs.
    fn fold_submit_enter(&self, caller: PtyWriteCaller) {
        let mut slots = self.last_input.lock().unwrap_or_else(|e| e.into_inner());
        slots.funnel.record(
            caller,
            super::input_funnel::InputKind::Submit,
            Instant::now(),
            SUBMIT_ENTER.len(),
            &[],
        );
    }

    /// Observe raw typed input bytes — feed them through the per-terminal
    /// input-line buffer ([`consume_input_bytes`]) and dispatch each
    /// completed (CR/LF-submitted) line to the typed-input consumers:
    ///
    /// 1. **L3 git-warn**: a branch-mutating git line kicks off a
    ///    best-effort coord lookup that emits a soft
    ///    `terminal-coord-warning` event when a PEER holds this repo's
    ///    worktree claim.
    /// 2. **Typed claude resume sniff** (#548 Phase 2): a
    ///    `claude … --resume <id>` / `--session-id <id>` line registers the
    ///    session in the durable lifecycle store and — for the bypass form —
    ///    emits the `terminal-bypass-permissions` event, mirroring the
    ///    spawn-argv sniff in `TerminalManager::create`.
    ///
    /// SOFT + CHEAP: never blocks, never affects the PTY write. Called from
    /// [`Self::write`] AFTER the bytes are written; all effects run on
    /// detached async tasks.
    fn observe_input(&self, data: &[u8]) {
        // Collect any completed lines this chunk produced. We hold the
        // buffer lock only for the cheap byte-walk, then release before
        // spawning the async effect tasks.
        let mut completed: Vec<String> = Vec::new();
        if let Ok(mut buf) = self.input_line_buf.lock() {
            completed = consume_input_bytes(&mut buf, data);
        }
        if completed.is_empty() {
            return;
        }

        let Some(app_handle) = self.app_handle.clone() else {
            return;
        };
        for line in completed {
            if let Some(parsed) = super::typed_resume_sniff::parse_typed_resume(&line) {
                let title = self.title.clone();
                super::typed_resume_sniff::spawn_register_typed_resume(
                    app_handle.clone(),
                    self.id.clone(),
                    self.working_dir.clone(),
                    self.page_id(),
                    title,
                    parsed,
                );
            }
            if super::coord_warn::is_branch_mutating_git(&line) {
                super::coord_warn::spawn_check_and_warn(
                    app_handle.clone(),
                    self.id.clone(),
                    self.working_dir.clone(),
                    self.coord_warn_own_session_ids(),
                    line,
                );
            }
        }
    }

    /// Submit `message` to a Claude-style interactive prompt running in
    /// the PTY. The bytes are wrapped in ANSI bracketed-paste markers
    /// (`\x1b[200~` ... `\x1b[201~`) so the TUI treats the content as a
    /// single paste block, then a bare `\r` is written **outside** the
    /// paste window so the prompt actually submits.
    ///
    /// CR-LF (`\r\n`) is intentionally NOT used: bracketed-paste TUIs
    /// like Claude Code consume the `\n` as the closing newline of the
    /// paste rather than as the submit keystroke. Sending only `\r`
    /// after the end marker reliably triggers send. See Phase 6 §6
    /// remediation plan, Issue 1.
    ///
    /// Returns a description of the write it just performed — the real wire
    /// length and whether the neutralizer altered the body. It is returned
    /// rather than recomputed by the caller because a caller that wants both
    /// the write *and* the numbers would otherwise run the neutralizer over
    /// the same untrusted body twice, which is what
    /// `POST /terminals/{id}/submit-prompt` did.
    ///
    /// `caller` names the producer. Unlike [`Self::write`], every submit logs
    /// one unconditional `info!` carrying the tag, the body's byte count and a
    /// short keyed hash of the body — a submit is a whole prompt, rare enough to log
    /// every time, and the phantom-turn investigation showed that "which
    /// producer wrote this turn, if any" is otherwise unanswerable.
    pub fn submit_prompt(
        &self,
        message: &str,
        caller: PtyWriteCaller,
    ) -> Result<SubmitPayload, String> {
        self.submit_prompt_if(message, caller, || Ok(()))
    }

    /// [`Self::submit_prompt`], unless `check` refuses. It is asked once the text
    /// typed before the prompt is read, right before the prompt is written: that
    /// text can change what runs in the terminal.
    fn submit_prompt_if(
        &self,
        message: &str,
        caller: PtyWriteCaller,
        check: impl FnOnce() -> Result<(), String>,
    ) -> Result<SubmitPayload, String> {
        let report = self.paste_prompt(message, caller.clone(), PromptOp::Submit, check)?;

        // Sleep so Claude Code's readline can fully process the paste
        // sequence BEFORE the submit byte arrives. Without this, the
        // bracketed-paste handler consumes the trailing CR as paste-tail
        // and never submits — see [`POST_PASTE_DELAY`] doc for the §6 E2E
        // reproduction. Async callers go through [`Self::submit_prompt_async`].
        std::thread::sleep(POST_PASTE_DELAY);

        // Phase 2: bare CR (Enter) as a separate read cycle. Re-acquires
        // the writer lock; if the worker pty has been closed in the
        // meantime, this Err propagates cleanly.
        // Every failure from here on follows a paste that is already on the
        // wire, so each is tagged: the text is in the input box, unsent.
        let mut writer = self.writer.lock().map_err(|e| {
            format!("{PROMPT_PARTIALLY_WRITTEN}: the paste was written but the writer lock is poisoned before the submit enter: {e}")
        })?;
        self.io.note_writer(&caller.tag());
        writer.write_all(SUBMIT_ENTER).map_err(|e| {
            format!("{PROMPT_PARTIALLY_WRITTEN}: the paste was written but the submit enter failed: {e}")
        })?;
        writer.flush().map_err(|e| {
            format!("{PROMPT_PARTIALLY_WRITTEN}: the paste was written but flushing the submit enter failed: {e}")
        })?;
        // The CR is on the wire: only now does the input funnel read the
        // composer submitted (any failure above leaves it reading `Draft`,
        // which is what the input box holds). Folded under the writer lock,
        // like every other fold, so it follows wire order.
        self.fold_submit_enter(caller);
        drop(writer);
        // Both halves are on the wire, so this describes a write that really
        // happened rather than one that was merely predicted.
        Ok(submit_payload_of(&report))
    }

    /// [`Self::submit_prompt`] for async code. That one waits for text typed
    /// before it, which a program can leave unread for seconds, and no worker of
    /// the runtime may stand still that long.
    pub async fn submit_prompt_async(
        self: Arc<Self>,
        message: String,
        caller: PtyWriteCaller,
    ) -> Result<SubmitPayload, String> {
        self.submit_prompt_async_if(message, caller, || Ok(()))
            .await
    }

    /// [`Self::submit_prompt_async`], unless `check` refuses, which runs on a
    /// thread that may block. See [`Self::submit_prompt_if`].
    pub async fn submit_prompt_async_if(
        self: Arc<Self>,
        message: String,
        caller: PtyWriteCaller,
        check: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Result<SubmitPayload, String> {
        tokio::task::spawn_blocking(move || self.submit_prompt_if(&message, caller, check))
            .await
            .map_err(|e| format!("{PROMPT_PARTIALLY_WRITTEN}: the write broke off: {e}"))?
    }

    /// Put `message` into a Claude-style prompt WITHOUT submitting it: the
    /// same neutralized bracketed-paste block [`Self::submit_prompt`] writes,
    /// and no trailing CR, so the text lands in the TUI's input box as a draft
    /// the operator sends (or edits) themselves.
    ///
    /// Shares every gate of `submit_prompt` through [`Self::paste_prompt`] —
    /// the liveness refusal, the body neutralizer, the rewrite warn and the
    /// attribution `info!` (spelled `terminal insert_prompt`, so an inserted
    /// draft is never mistaken for a submitted turn) — because an inserted
    /// body is exactly as untrusted as a submitted one. The returned
    /// [`SubmitPayload::bytes`] counts the paste block only.
    pub fn insert_prompt(
        &self,
        message: &str,
        caller: PtyWriteCaller,
    ) -> Result<SubmitPayload, String> {
        let report = self.paste_prompt(message, caller, PromptOp::Insert, || Ok(()))?;
        Ok(insert_payload_of(&report))
    }

    /// The half [`Self::submit_prompt`] and [`Self::insert_prompt`] share:
    /// the liveness gate, the neutralizer, the two log lines, the paste-block
    /// write and the input-slot record. Returns the sanitize report so the
    /// caller can describe what it wrote.
    fn paste_prompt(
        &self,
        message: &str,
        caller: PtyWriteCaller,
        op: PromptOp,
        check: impl FnOnce() -> Result<(), String>,
    ) -> Result<SanitizeReport, String> {
        // What was typed first stands first. Nothing of the prompt is written yet.
        if !self.flush_typed(TYPED_BEFORE_PROMPT) {
            return Err(format!(
                "terminal {} does not read its input: text typed earlier still waits, so the \
                 prompt was not written",
                self.id
            ));
        }
        check()?;

        // Same LIVENESS GATE as `write`. `submit_prompt` takes the writer lock
        // directly rather than routing through `write`, so it does NOT inherit
        // that gate — without this, `POST /terminals/{id}/submit-prompt` and
        // `claude_session/worker_message.rs::send_message_to_worker` still answered green for
        // a bracketed paste plus Enter that reached no process, which is the
        // very defect the gate exists to close, on a sibling path.
        if !self.is_alive() {
            return Err(format!(
                "{}: terminal {} is not writable -- its process exited with code {}.",
                TERMINAL_EXITED,
                self.id,
                match self.exit_code() {
                    Some(code) => code.to_string(),
                    None => "unknown".to_string(),
                }
            ));
        }

        // Frame + neutralize BEFORE taking the writer lock — the body is
        // untrusted (the `POST /terminals/{id}/submit-prompt` route is
        // caller-supplied) and an embedded `\x1b[201~` would otherwise
        // close the paste block early, turning the remainder into
        // terminal INPUT. See [`sanitize_submit_body`].
        let report = sanitize_submit_body_reporting(message);

        // Say so when the body was rewritten. This is the choke point ALL
        // inbound producers reach — the submit-prompt route, auto_response,
        // account_migration, looping_agent_supervisor — but
        // only the route can report a rewrite to its caller, and only into a
        // JSON field no client reads. Without this line a neutralizer that
        // mangles legitimate content (a recorded risk: agents paste diffs
        // and coloured build logs) leaves no trace anywhere. Counters, not
        // the body: the input is untrusted and must not reach the log.
        if report.changed {
            warn!(
                // Body bytes, not wire bytes -- the `bytes` the route
                // reports counts the paste framing and the CR on top.
                "terminal {}: submit body neutralized before the PTY write \
                 (body {} -> {} bytes; {} paste marker(s), {} control \
                 byte(s), dangling string sequence closed: {})",
                self.id,
                message.len(),
                report.body.len(),
                report.paste_markers_neutralized,
                report.control_bytes_removed,
                report.dangling_sequence_closed,
            );
        }

        // The unconditional attribution line (plan
        // `2026-09-15-runner-policy-injection-off-sessionstart-hook-channel`
        // Phase 2). The rewrite warn above fires only when the body CHANGED,
        // so an ordinary submit left no trace of which producer sent it —
        // which is what made ruling the runner out of the phantom `is` turn a
        // multi-hour correlation. Same redaction posture as that warn: the
        // body is untrusted and never logged; its length (matchable against a
        // transcript turn) and a short KEYED digest of the sanitized body (what
        // actually reaches the wire; see `short_body_hash`) are logged instead.
        match op {
            PromptOp::Submit => info!(
                terminal_id = %self.id,
                caller = %caller,
                body_bytes = report.body.len(),
                body_hmac_8 = %short_body_hash(&report.body),
                "terminal submit_prompt"
            ),
            PromptOp::Insert => info!(
                terminal_id = %self.id,
                caller = %caller,
                body_bytes = report.body.len(),
                body_hmac_8 = %short_body_hash(&report.body),
                "terminal insert_prompt"
            ),
        }

        let block = paste_block_from_body(&report.body);

        // Phase 1: write the bracketed-paste block, flush, release the
        // writer lock. The lock release lets concurrent reads on this
        // pty (output drain) interleave during the post-paste delay.
        {
            let mut writer = self
                .writer
                .lock()
                .map_err(|e| format!("Writer lock poisoned: {}", e))?;
            // Under the writer lock, so the tag is the one of THIS write. It
            // rides the paste's first frame; a paste split across writes
            // stamps only that one (the tag is diagnostic only).
            if !block.is_empty() {
                self.io.note_writer(&caller.tag());
            }
            // A paste that broke before its first byte wrote nothing; one that
            // broke after it may have left a fragment in the input box.
            write_all_counting(&mut **writer, &block).map_err(|(written, e)| {
                if written == 0 {
                    format!("Failed to write paste block: {}", e)
                } else {
                    format!(
                        "{PROMPT_PARTIALLY_WRITTEN}: the paste block broke after {written} of {} bytes: {e}",
                        block.len()
                    )
                }
            })?;
            writer.flush().map_err(|e| {
                format!("{PROMPT_PARTIALLY_WRITTEN}: the paste block was written but flushing it failed: {e}")
            })?;

            // The body is on the wire now, so this is an input event the PTY
            // child can act on even if a submit's trailing CR then fails —
            // record it here rather than after the CR, or a half-written
            // submit would read as "no input" to the phantom-turn detector.
            // An insert lands in its own slot: a draft nobody submitted, not a
            // turn. For the input funnel BOTH ops fold as an insert here — the
            // text is in the composer, unsent — and a submit's CR folds the
            // submit once it is written (`fold_submit_enter`; Phase 80).
            // Recorded under the writer lock, so folds follow wire order.
            // Operator-input episode: a framed paste is input whenever it
            // carried a body, and its caller's door alone decides the class.
            if !report.body.is_empty() {
                super::operator_input::on_input(self, &caller, chrono::Utc::now().timestamp());
            }
            self.record_input(
                PtyInputObservation {
                    caller,
                    at: Instant::now(),
                    bytes: block.len(),
                },
                match op {
                    PromptOp::Submit => InputSlot::Submit,
                    PromptOp::Insert => InputSlot::Insert,
                },
                super::input_funnel::InputKind::Insert,
                &[],
            );
        } // writer lock released

        Ok(report)
    }

    /// Resize the pane's viewport.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        self.io.resize(cols, rows)?;
        self.cols.store(cols, Ordering::Relaxed);
        self.rows.store(rows, Ordering::Relaxed);
        if let Ok(mut g) = self.grid.lock() {
            g.resize(cols, rows);
        }
        // A resize rewrites rendered text (rows are truncated/padded) without a
        // single byte reaching the parser, so the byte counter does not move —
        // bump the grid generation so the scanners re-read the new screen.
        // AFTER the lock is released, for the same ordering reason as
        // `advance_grid`.
        self.grid_generation.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Acknowledge bytes received by the frontend (flow control).
    ///
    /// Resume-marker: when webview emission was skipped while the gate was
    /// paused (`emission_skipped`) and this ack brings the gap back under
    /// the LOW watermark, a burst that already ENDED would otherwise leave
    /// the pane stale forever — the gate has reopened but no further chunk
    /// arrives to reveal the gap. Emit a zero-length `terminal-output`
    /// marker stamped at the current produced offset; the frontend's
    /// offset-gap detection treats it like any other jump and resyncs from
    /// the scrollback ring.
    pub fn ack(&self, bytes: u64) {
        self.ack_around(bytes, || {});
    }

    /// [`Self::ack`], running `between` once, after the clamp has read `sent`
    /// and before the CAS that raises acked. Production passes a no-op; the
    /// test passes the un-count this has to survive.
    fn ack_around(&self, bytes: u64, between: impl FnOnce()) {
        // Clamped: acked never passes sent. Bytes sent before a reset are
        // covered by it (`reset_flow_control` sets acked = sent), so their late
        // acks, and acks for a background window that was never counted, are
        // excess. Dropping the excess here is what keeps a surplus from ever
        // existing, so it cannot carry into the next burst or the next reset.
        //
        // It never drops an ack the gate needs: the reader counts a chunk into
        // `bytes_sent` before emitting it, so every byte a frontend can ack is
        // already counted when its ack lands. See `reset_flow_control`.
        let mut between = Some(between);
        let _ = self
            .bytes_acked
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |acked| {
                let sent = self.bytes_sent.load(Ordering::Acquire);
                if let Some(between) = between.take() {
                    between();
                }
                Some(acked.saturating_add(bytes).min(sent).max(acked))
            });
        // Then re-clamp to the CURRENT sent, as `reset_flow_control` does: a
        // failed emit can be un-counted (`uncount`) after the clamp above read
        // `sent` and before its CAS landed. `uncount`'s own `fetch_min` ran
        // before that CAS, so without this acked could end up past sent by up
        // to one frame.
        let _ = self
            .bytes_acked
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |acked| {
                Some(acked.min(self.bytes_sent.load(Ordering::Acquire)))
            });
        let sent = self.bytes_sent.load(Ordering::Relaxed);
        let acked = self.bytes_acked.load(Ordering::Relaxed);
        if sent.saturating_sub(acked) <= FLOW_LOW_WATERMARK {
            // The gate reopens on the next chunk; for a remote pane that chunk
            // only arrives once the wire resumes, so resume it from here.
            self.wire_flow.set_gate_paused(false);
            self.emit_resume_marker_if_skipped();
        }
    }

    /// A pane has parsed the output up to `offset`. Every pane parses the old
    /// output again when it is mounted, and its terminal would answer each
    /// question in it again, into whatever program reads now. It asks here how
    /// much of it was answered before; a page forgets that when it is loaded.
    pub fn note_parsed(&self, offset: u64) {
        let produced = self.total_bytes_produced.load(Ordering::Relaxed);
        self.parsed_through
            .fetch_max(offset.min(produced), Ordering::Relaxed);
    }

    /// The place [`Self::note_parsed`] has reached.
    pub fn parsed_through(&self) -> u64 {
        self.parsed_through.load(Ordering::Relaxed)
    }

    /// Emit the zero-length resume marker if the webview is known to be missing
    /// bytes, clearing the flag.
    ///
    /// Two callers raise the flag: the flow-control gate pausing a `focused`
    /// session, and the `unwatched` tier declining to emit at all. Both recover
    /// the same way — the marker's offset jumps past what the frontend last
    /// saw, its gap detection fires, and it replays the scrollback ring.
    fn emit_resume_marker_if_skipped(&self) {
        if !self.emission_skipped.swap(false, Ordering::Relaxed) {
            return;
        }
        let Some(app) = &self.app_handle else {
            return;
        };
        emit_terminal_output(
            app,
            &self.id,
            "",
            self.total_bytes_produced.load(Ordering::Relaxed),
        );
    }

    // ---- Phase 5: visibility-tiered webview emission (A4 backend half) ----

    /// This session's merged visibility tier. Lock-free.
    pub fn visibility_tier(&self) -> VisibilityTier {
        self.visibility.tier()
    }

    /// Record one window's view of this session (the `terminal_set_visibility`
    /// command) and settle any work the resulting tier change implies.
    pub fn set_visibility(&self, window: &str, tier: VisibilityTier) {
        let before = self.visibility.tier();
        let after = self.visibility.report(window, tier);
        self.on_tier_changed(before, after);
    }

    /// Drop reports from windows that no longer exist (driven by the sweeper).
    /// A closed pop-out that last said `focused` would otherwise pin its
    /// terminals at full rate forever.
    pub fn retain_visibility_windows(&self, live: &BTreeSet<String>) {
        let before = self.visibility.tier();
        let after = self.visibility.retain_windows(live);
        self.on_tier_changed(before, after);
    }

    /// Settle the two things a tier change owes the webview.
    fn on_tier_changed(&self, before: VisibilityTier, after: VisibilityTier) {
        if before == after {
            return;
        }
        // Phase 5 — background no-output for a remote pane: with no pane
        // mounted anywhere the wire is paused; the gate's pause is dropped
        // outside `focused` because nothing acks there to lift it.
        if after != VisibilityTier::Focused {
            self.wire_flow.set_gate_paused(false);
        }
        self.wire_flow
            .set_hidden(after == VisibilityTier::Unwatched);
        // Leaving a tier that holds, with bytes still held: ship them now, so
        // nothing emitted under the new tier can overtake them.
        //
        // Unconditional rather than `before == Background`, because
        // `unwatched` holds too once the operator configures a cadence for it.
        // Making it conditional on the *previous* tier's holding-ness would
        // read the setting a second time to decide, for no gain: the hold is
        // empty on the `focused` edge anyway (that tier drains it before every
        // emit), so `take_now` is a no-op there.
        self.flush_background_window(true);
        // Leaving `unwatched`: the webview may have missed everything produced
        // while the session was dark. Emit the resume marker so the frontend's
        // gap detection pulls a ring replay, and re-baseline the digest so the
        // next dark window reports only what it actually misses.
        //
        // Both are correctly no-ops when the tier was configured to emit:
        // `emission_skipped` was never raised (nothing was `Skip`ped) so no
        // marker goes out, and the digest never fired so its baseline is
        // already current.
        if before == VisibilityTier::Unwatched {
            self.emit_resume_marker_if_skipped();
            if let Ok(mut st) = self.activity_digest.lock() {
                st.rebaseline(
                    Instant::now(),
                    self.total_bytes_produced.load(Ordering::Relaxed),
                );
            }
        }
    }

    /// Flush the held window if its configured spacing has elapsed (or its
    /// byte cap tripped). Driven by the visibility sweeper so the tail of a
    /// burst still lands when the session goes quiet mid-window — the reader
    /// thread is parked in a blocking `read()` at exactly that moment and could
    /// only act on the next byte, which may never come.
    pub fn flush_background_window_if_due(&self) {
        self.flush_background_window(false);
    }

    fn flush_background_window(&self, force: bool) {
        let Some(app) = &self.app_handle else {
            return;
        };
        let mut hold = self
            .background_hold
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let taken = if force {
            hold.take_now(now)
        } else {
            hold.take_if_due(
                now,
                hold_interval(
                    self.visibility.tier(),
                    self.background_flush_interval,
                    self.unwatched_flush_interval,
                ),
            )
        };
        // Emit under the lock: it is this session's webview ordering point.
        if let Some((window, offset)) = taken {
            emit_terminal_output(app, &self.id, &transport_stats::encode(&window), offset);
        }
    }

    /// Emit the `terminal-activity` digest if this session is `unwatched` and
    /// its ≤1 Hz budget allows.
    ///
    /// Only `unwatched` sessions emit one: `focused` and `background` sessions
    /// still deliver `terminal-output`, which is what the page-level tap feeds
    /// state tracking from. Emitting for them too would duplicate that feed and
    /// double-count the activity sparkline.
    ///
    /// An operator who sets `unwatched_flush_interval_ms` puts this session's
    /// `unwatched` tier back on `terminal-output` — so the page tap is feeding
    /// tracking again and the digest falls under exactly the same
    /// double-counting rule as `background`. It stands down for the session's
    /// whole life, matching the cadence resolved at spawn.
    pub fn emit_activity_digest_if_due(&self) {
        if !digest_is_owed(self.visibility.tier(), self.unwatched_flush_interval) {
            return;
        }
        let Some(app) = &self.app_handle else {
            return;
        };
        let total = self.total_bytes_produced.load(Ordering::Relaxed);
        let delta = {
            let mut st = self
                .activity_digest
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match st.take_if_due(Instant::now(), total) {
                Some(delta) => delta,
                None => return,
            }
        };
        // The RENDERED screen tail, not the raw bytes: the grid resolves cursor
        // motion, line rewrites and full-frame TUI redraws the same way xterm
        // does, so a digest-fed tab's `lastOutputLines` match a mounted tab's.
        let lines = self
            .grid
            .lock()
            .map(|g| g.lines())
            .unwrap_or_else(|e| e.into_inner().lines());
        let mut lines: Vec<String> = lines.into_iter().filter(|l| !l.trim().is_empty()).collect();
        if lines.len() > ACTIVITY_DIGEST_LINES {
            lines.drain(..lines.len() - ACTIVITY_DIGEST_LINES);
        }

        let event = TerminalActivityWire {
            terminal_id: &self.id,
            total_bytes_produced: total,
            bytes_delta: delta,
            lines,
        };
        if let Err(e) = app.emit(ACTIVITY_EVENT, &event) {
            warn!(
                terminal_id = %self.id,
                error = %e,
                "Failed to emit terminal activity digest"
            );
        }
    }

    /// Monotonic count of every byte this session's PTY has ever produced.
    ///
    /// Bumped by the reader thread inside `tee_into_scrollback`, i.e. BEFORE
    /// the bytes reach the VT parser — so it is a "bytes accepted" counter, not
    /// a "screen updated" counter. It is reported to the frontend and used for
    /// replay offsets. Do NOT gate grid scanning on it: use
    /// [`Self::grid_generation`], which moves only once the grid has actually
    /// absorbed the bytes (see the `terminal::scan_gate` module docs).
    pub fn total_bytes_produced(&self) -> u64 {
        self.total_bytes_produced.load(Ordering::Relaxed)
    }

    /// Test seam: advance the produced-bytes counter of a PTY-less fixture, as
    /// the reader thread does for real output.
    #[cfg(test)]
    pub(crate) fn produce_bytes_for_test(&self, n: u64) {
        self.total_bytes_produced.fetch_add(n, Ordering::Relaxed);
    }

    /// Monotonic count of mutations to this session's rendered cell grid.
    ///
    /// LOCK-FREE by construction: a single atomic load, no grid lock. The
    /// periodic full-fleet grid scanners (`auto_response`, `usage_limit`,
    /// `context_watcher`) use it as a change detector so they can skip a
    /// session whose screen cannot have moved since their last pass. Going via
    /// [`Self::info`] instead would take the title lock AND the exit-code lock
    /// per session per tick, which is exactly the contention the skip exists to
    /// avoid.
    ///
    /// The counter is bumped only AFTER the mutation is visible to any
    /// subsequent grid-lock holder ([`advance_grid`], [`Self::resize`]), which
    /// is the property the scan gate needs: a value read here and used as a
    /// watermark can never cover a change the following render will miss. A
    /// stale read is therefore safe in the only direction that matters — it
    /// costs one extra scan on the next tick, never a skipped one.
    ///
    /// Acquire pairs with the Release bumps at the two mutation sites.
    pub fn grid_generation(&self) -> u64 {
        self.grid_generation.load(Ordering::Acquire)
    }

    /// Get terminal info for the frontend.
    pub fn info(&self) -> TerminalInfo {
        TerminalInfo {
            id: self.id.clone(),
            title: self.title.clone(),
            pid: self.child_pid,
            cols: self.cols.load(Ordering::Relaxed),
            rows: self.rows.load(Ordering::Relaxed),
            working_dir: self.working_dir.clone(),
            is_alive: self.is_alive.load(Ordering::Relaxed),
            exit_code: self.exit_code(),
            created_at: self.created_at,
            total_bytes_produced: self.total_bytes_produced.load(Ordering::Relaxed),
            page_id: self.page_id(),
        }
    }

    /// Move this session onto a different terminal page. The
    /// `POST /terminals/{id}/move` surface routes through
    /// `TerminalManager::set_page` to here; subsequent `info()` calls (and
    /// `GET /terminals` / `GET /terminal-pages`) see the new value, and the
    /// manager emits a `terminal-page-changed` event so the grid re-mounts
    /// the tab under its new page.
    pub fn set_page(&self, page_id: String) {
        match self.page_id.lock() {
            Ok(mut g) => *g = page_id,
            // Poisoned: recover and overwrite. page_id is a pure-text field
            // with no invariants to preserve, so this is safe.
            Err(e) => *e.into_inner() = page_id,
        }
    }

    /// Read the session's current page id (see [`Self::set_page`]).
    /// Poison-tolerant: page_id is pure text with no invariants to preserve.
    pub fn page_id(&self) -> String {
        self.page_id
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// Get the scrollback buffer contents and the byte offset where the data starts.
    /// Returns `(data, start_offset)` where `start_offset = total_bytes_produced - data.len()`.
    ///
    /// `total` is read while HOLDING the ring lock: `tee_into_scrollback`
    /// bumps the counter inside the same lock, so the pair is mutually
    /// consistent — `start_offset + data.len()` is an exact replay boundary
    /// for offset-stamped `terminal-output` chunks (no chunk is ever half
    /// inside the snapshot).
    pub fn get_scrollback_buffer(&self) -> (Vec<u8>, u64) {
        let (data, total) = match self.scrollback_buffer.lock() {
            Ok(sb) => (
                sb.iter().copied().collect::<Vec<u8>>(),
                self.total_bytes_produced.load(Ordering::Relaxed),
            ),
            Err(_) => (
                Vec::new(),
                self.total_bytes_produced.load(Ordering::Relaxed),
            ),
        };
        let start_offset = total.saturating_sub(data.len() as u64);
        (data, start_offset)
    }

    /// The sizes that the output from `start` on was written for
    /// ([`Grid::sizes_since`]). Empty when the grid cannot be read: the pane
    /// then replays at its own size.
    pub fn sizes_since(&self, start: u64) -> Vec<SizeChange> {
        self.grid
            .lock()
            .map(|g| g.sizes_since(start))
            .unwrap_or_default()
    }

    /// Snapshot the cell grid; with `reset_flow`, reset flow control first
    /// (`terminal_get_grid`'s `resetFlowControl`).
    ///
    /// The reconnect path asks for this only once its `terminal-output`
    /// listener exists in the runner (it awaits the Tauri `listen()` before the
    /// call). That is the condition that matters: every byte counted after this
    /// reset is emitted after it (the reader counts before it emits), so it
    /// reaches that listener and is acked; every byte counted before it is
    /// covered by it. The reset at the reconnect's mount ring read could not
    /// promise that, because no listener existed yet: a frame tee'd into the
    /// ring before that reset but counted after it went to nobody, and nothing
    /// acked it.
    ///
    /// The reset needs no grid lock (only the listener ordering above), so it
    /// runs before the lock is taken: it can reach a remote pane's source
    /// (`set_gate_paused`), which must not happen under the grid lock.
    ///
    /// The paint restores the SCREEN as of the snapshot. Lines that scrolled off
    /// it between the mount ring read and the snapshot are in neither, so the
    /// pane reads the ring once more and writes them in front of the paint.
    ///
    /// Known limitation: when the snapshot offset S is behind the mount ring's
    /// end E, the pane replays [S, E) after the paint, so those bytes may appear
    /// twice in its scrollback (once from the ring, once from the replay).
    pub fn grid_snapshot(&self, reset_flow: bool) -> Result<PaneSnapshot, String> {
        if reset_flow {
            self.reset_flow_control();
        }
        let g = self
            .grid
            .lock()
            .map_err(|e| format!("Grid lock poisoned: {}", e))?;
        Ok(g.pane_snapshot())
    }

    /// Reset flow control counters so a reconnecting frontend doesn't hit backpressure.
    ///
    /// # Acks that arrive after a reset
    ///
    /// The frontend acks every byte it RECEIVES, once (`ackedWriteQueue.ts`).
    /// Some of those acks are for bytes the runner has already written off, and
    /// are excess:
    ///
    /// - bytes sent before a reset and acked after it: a write whose render
    ///   callback was still pending, a chunk the pane buffered during mount or
    ///   held during a resync;
    /// - an uncounted background hold window, drained on the tier edge ahead of
    ///   a counted send (`WebviewAdmission::Now`) or flushed by the visibility
    ///   sweeper, which a now-visible pane writes and acks;
    /// - settled-without-write acks for any of the above, and the reconnect
    ///   path's held chunks that its grid paint already shows.
    ///
    /// [`Self::ack`] clamps `bytes_acked` at `bytes_sent`, which discards the
    /// excess as it lands, so a surplus (acked > sent) never exists. It cannot
    /// weaken backpressure for the next burst, and it cannot carry across
    /// resets and compound. What excess can still do is land on bytes sent
    /// AFTER the reset that the pane has not acked yet, so the gap reads low
    /// for a while. That is bounded by the excess the pane can send for one
    /// reset: what it held unacked when the reset ran (at most the gap then,
    /// `FLOW_HIGH_WATERMARK` plus one emitted chunk, since the gate stops
    /// counting above High) plus at most one background hold window
    /// (`BACKGROUND_HOLD_BYTE_CAP` plus the chunk that tripped it) per tier
    /// edge. It ends at the next reset (acked = sent) or once the pane's own
    /// acks for those bytes are clamped away. That costs a delay before
    /// backpressure engages, never a frozen pane, PROVIDED every counted byte
    /// is acked once after it is counted. An under-ack is the dangerous
    /// direction: an unacked remainder above [`FLOW_LOW_WATERMARK`] keeps a
    /// paused gate shut forever. Four ways to break that proviso are closed:
    ///
    /// - an ack landing before its bytes are counted: the reader counts first
    ///   (`count_then_emit`), and un-counts an emit that failed;
    /// - a reset erasing a concurrent ack: this raises acked with `fetch_max`
    ///   rather than storing over it;
    /// - bytes counted after a reset and emitted to no handler: the reconnect
    ///   path resets at the grid snapshot, once its `terminal-output` listener
    ///   exists in the runner, not at its earlier ring read
    ///   ([`Self::grid_snapshot`]);
    /// - a reset or an ack straddling a failed emit's un-count, which could
    ///   leave acked above sent: each re-clamps acked to the current sent.
    ///
    /// `flow_reset_and_ack_clamp_keep_acked_at_or_under_sent` pins this
    /// against the real gate and coalescer.
    pub fn reset_flow_control(&self) {
        self.reset_flow_control_around(|| {});
    }

    /// `(bytes_sent, bytes_acked)`, for a test outside this module that
    /// asserts on flow control. Test builds only.
    #[cfg(test)]
    pub(crate) fn flow_counters_for_test(&self) -> (u64, u64) {
        (
            self.bytes_sent.load(Ordering::Acquire),
            self.bytes_acked.load(Ordering::Acquire),
        )
    }

    /// The program prints `data`: into the ring and the grid, as the reader
    /// does it. Test builds only.
    #[cfg(test)]
    pub(crate) fn print_for_test(&self, data: &[u8]) {
        let start = tee_into_scrollback(
            &self.scrollback_buffer,
            &self.total_bytes_produced,
            data,
            SCROLLBACK_CAPACITY,
        );
        advance_grid(
            &self.grid,
            &self.grid_generation,
            &mut vte::Parser::new(),
            data,
            start,
        );
    }

    /// Count `len` bytes as sent, as the reader does before an emit. Test
    /// builds only.
    #[cfg(test)]
    pub(crate) fn count_sent_for_test(&self, len: u64) {
        self.bytes_sent.fetch_add(len, Ordering::Release);
    }

    /// [`Self::reset_flow_control`], running `between` after `sent` is read and
    /// before acked is raised to it. Production passes a no-op; the test passes
    /// the concurrent send and ack this has to survive.
    fn reset_flow_control_around(&self, between: impl FnOnce()) {
        let sent = self.bytes_sent.load(Ordering::Acquire);
        between();
        // `fetch_max`, not `store`: an ack that landed after the load can have
        // raised acked past this `sent` (for bytes counted since), and a store
        // would erase it, an under-ack of up to one frame.
        self.bytes_acked.fetch_max(sent, Ordering::AcqRel);
        // Then re-clamp to the CURRENT sent: a failed emit un-counted since the
        // load (`uncount`) can have dropped sent below the value just raised
        // to, which would leave a surplus. `fetch_update` retries if an ack
        // moves acked meanwhile, and it reads sent after acked, so a byte an
        // ack already covered is counted in the sent it reads (the reader
        // counts before it emits): it never lowers acked below a real ack.
        let _ = self
            .bytes_acked
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |acked| {
                Some(acked.min(self.bytes_sent.load(Ordering::Acquire)))
            });
        // A reset supersedes any pending resume-marker: the resetting
        // consumer refetches the ring, which already covers the skipped
        // bytes.
        self.emission_skipped.store(false, Ordering::Relaxed);
        // Zero gap ⇒ the gate is open by definition; tell the source so.
        self.wire_flow.set_gate_paused(false);
    }

    /// Set the DEBUG wire hold on this pane's source and return the wire
    /// state last successfully sent (plan
    /// `2026-09-26-a5-reattach-acceptance-has-no-drivable-trigger-so-have-offset-ships-unexercised`,
    /// Phase 2). Goes through [`WireFlow`], never a raw `set_paused`, so the
    /// "last sent" bookkeeping stays exact.
    ///
    /// For a REMOTE tab this becomes `remote_terminal_flow {paused}` and the
    /// target withholds the tab's output while its ring keeps filling. For a
    /// local PTY it is a documented no-op on the wire —
    /// `LocalPaneIo::set_paused` does nothing — so the returned `wire_paused`
    /// still reports the recorded state, but no output is actually held.
    pub fn set_wire_held(&self, held: bool) -> bool {
        self.wire_flow.set_held(held);
        self.wire_flow.wire_paused()
    }

    /// Subscribe to the terminal output broadcast channel.
    /// Returns a receiver that yields base64-encoded output chunks.
    pub fn subscribe_output(&self) -> broadcast::Receiver<String> {
        self.output_tx.subscribe()
    }

    /// Set the coord-native session id after `register_external_with_lineage()` wires
    /// this terminal into the coordinator's session plane.
    ///
    /// Also stamps the bind order ([`Self::coord_binding`]), so the newest
    /// bound pane wins among several pinned to one harness id.
    pub fn set_coord_session_id(&self, id: uuid::Uuid) {
        if let Ok(mut slot) = self.coord_session_id.lock() {
            *slot = Some(id);
            self.coord_bound_seq.store(
                COORD_BIND_SEQ.fetch_add(1, Ordering::Relaxed) + 1,
                Ordering::Relaxed,
            );
            self.coord_bound_at_ms
                .store(chrono::Utc::now().timestamp_millis(), Ordering::Relaxed);
        }
    }

    /// Record the spawn name (first write wins; it is immutable by design).
    pub fn set_spawn_name(&self, name: String) {
        let _ = self.spawn_name.set(name);
    }

    /// The `claude --name` this session was spawned with, if any.
    pub fn spawn_name(&self) -> Option<String> {
        self.spawn_name.get().cloned()
    }

    /// Record what [`Self::spawn`] handed this terminal (first write wins).
    pub fn set_permission_request_hook(
        &self,
        hook: crate::session::claude_hook::PermissionRequestHook,
    ) {
        let _ = self.permission_request_hook.set(hook);
    }

    /// Record what backs this pane's PTY (first write wins).
    pub fn set_holder_state(&self, state: crate::terminal::daemon_pane_io::HolderState) {
        let _ = self.holder_state.set(state);
    }

    /// What backs this pane's PTY, or `None` for a pane with no local holder
    /// question (a remote mirror) or none recorded.
    pub fn holder_state(&self) -> Option<&crate::terminal::daemon_pane_io::HolderState> {
        self.holder_state.get()
    }

    /// Register this terminal's permission auto-accept grant: the nonce its
    /// child env carries and the tenant it was spawned for (`None` when the
    /// caller named none). First write wins.
    fn record_permission_request_grant(&self, nonce: String, spawn_tenant: Option<uuid::Uuid>) {
        if self.permission_request_nonce.set(nonce.clone()).is_ok() {
            crate::session::permission_accept::register_terminal_grant(
                &self.id,
                nonce,
                spawn_tenant,
            );
        }
    }

    /// `GET /terminals` `permissionRequestHook`: `Absent` unless
    /// [`Self::spawn`] recorded a current carrier.
    pub fn permission_request_hook(&self) -> crate::session::claude_hook::PermissionRequestHook {
        self.permission_request_hook
            .get()
            .copied()
            .unwrap_or(crate::session::claude_hook::PermissionRequestHook::Absent)
    }

    /// Read the coord-native session id, if one has been wired.
    pub fn coord_session_id(&self) -> Option<uuid::Uuid> {
        self.coord_session_id.lock().ok().and_then(|g| *g)
    }

    /// The coord-native session id together with its bind order (a
    /// process-wide sequence; larger = bound later), if one has been wired.
    /// Read under the slot lock, so the pair is never torn.
    pub fn coord_binding(&self) -> Option<(uuid::Uuid, u64)> {
        let slot = self.coord_session_id.lock().ok()?;
        slot.map(|id| (id, self.coord_bound_seq.load(Ordering::Relaxed)))
    }

    /// The coord row, its bind instant (unix ms, the unit of a lifecycle
    /// record's `finished_at`) and its bind sequence ([`Self::coord_binding`])
    /// in one read under the slot lock: `Some(Some((row, at, seq)))` when
    /// bound, `Some(None)` when not, and `None` when the slot's lock is
    /// poisoned — UNKNOWN, never "not bound".
    pub fn coord_row_with_bound_at(&self) -> Option<Option<(uuid::Uuid, i64, u64)>> {
        let slot = self.coord_session_id.lock().ok()?;
        Some(slot.map(|id| {
            (
                id,
                self.coord_bound_at_ms.load(Ordering::Relaxed),
                self.coord_bound_seq.load(Ordering::Relaxed),
            )
        }))
    }

    /// Test-only: poison this terminal's coord slot lock.
    #[cfg(test)]
    pub(crate) fn poison_coord_slot_for_test(&self) {
        let slot = self.coord_session_id.clone();
        let _ = std::thread::spawn(move || {
            let _g = slot.lock().unwrap();
            panic!("poisoning the coord slot for a test");
        })
        .join();
    }

    /// This terminal's id (the [`super::manager::TerminalManager`] key, and
    /// the `terminal_id` its lifecycle records carry).
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The harness session id the identity seam pinned this PTY child to —
    /// the value of `QONTINUI_PINNED_SESSION_ID` in the child's env, and the
    /// id the coord session row is registered under. Fixed at spawn.
    pub fn pinned_session_id(&self) -> &str {
        &self.pinned_session_id
    }

    /// The directory this terminal's shell was started in — the same value
    /// [`Self::info`] reports, without cloning the whole snapshot. Frozen at
    /// spawn (a `cd` inside the shell does not move it), which is what makes
    /// it the right seed for a continuation session: it names the workspace
    /// the terminal was opened against.
    pub fn working_dir(&self) -> &str {
        &self.working_dir
    }

    /// Record the child's current-activity title (the OSC-0/2 string). Phase 2
    /// of the bi-directional title sync relays it from xterm.js
    /// `onTitleChange` via `terminal_set_title` and
    /// `TerminalManager::set_title`. A blank title clears it.
    pub fn set_activity_title(&self, title: Option<String>) {
        let title = title.filter(|t| !t.trim().is_empty());
        match self.activity_title.lock() {
            Ok(mut g) => *g = title,
            // Poisoned: recover and overwrite — pure text, no invariants.
            Err(e) => *e.into_inner() = title,
        }
    }

    /// The child's current-activity title, `None` until one was relayed.
    /// Poison-tolerant, like [`Self::page_id`].
    pub fn activity_title(&self) -> Option<String> {
        self.activity_title
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// The session's display title: the spawn-time name (see the field doc).
    pub fn title(&self) -> String {
        self.title.clone()
    }

    /// For whoever tells the page of this terminal: once what this returns is
    /// dropped, its exit can be told too, and one that has happened already is
    /// told then.
    pub(super) fn take_unannounced(&self) -> Option<std::sync::mpsc::Sender<()>> {
        let mut unannounced = self.unannounced.lock().unwrap_or_else(|e| e.into_inner());
        unannounced.take()
    }

    /// R1 — install the on-exit hook the waiter thread fires the instant
    /// the PTY process exits. `terminal_create` wires this (alongside
    /// [`Self::set_coord_session_id`]) to close the coord session mirror
    /// immediately rather than leaving it for coord's stale→closed watcher
    /// (the runner no longer self-closes abandoned sessions; coord_sync A3).
    /// The callback receives the coord session id and must be idempotent
    /// (it shares the close path with the frontend `terminal_close`
    /// command — `SessionRegistry::close_by_id` is already idempotent). It
    /// also receives the waiter's [`PaneExitFacts`]: the PTY's real exit code
    /// (plan `2026-08-27-operator-touch-observation-runner-emitter` §2b/§2c)
    /// and whether a runner-initiated close caused the exit. Callers that want
    /// the AGENT's exit code (`None` for a runner-caused or unobserved exit)
    /// read [`PaneExitFacts::agent_exit_code`].
    pub fn set_on_exit(&self, hook: Box<dyn Fn(uuid::Uuid, PaneExitFacts) + Send + Sync>) {
        if let Ok(mut slot) = self.on_exit.lock() {
            *slot = Some(hook);
        }
    }

    /// Phase 2 of the worktree-isolation plan — park the
    /// `IsolatedEditContext` returned by
    /// `agent_worktree::isolated_edit::acquire` so its heartbeat task
    /// + claim live as long as the terminal session. The slot is
    /// cleared in `close()`, which drops the context and fires
    /// best-effort claim release.
    pub fn set_isolated_edit_ctx(
        &self,
        ctx: crate::agent_worktree::isolated_edit::IsolatedEditContext,
    ) {
        if let Ok(mut slot) = self.isolated_edit_ctx.lock() {
            *slot = Some(ctx);
        }
    }

    /// `(worktree_path, parent_sha)` of every coord-allocated worktree the
    /// parked `IsolatedEditContext` holds; empty for a shared-checkout session.
    pub fn allocation_bases(&self) -> Vec<(std::path::PathBuf, String)> {
        self.isolated_edit_ctx
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|ctx| ctx.allocation_bases()))
            .unwrap_or_default()
    }

    /// Take the parked `IsolatedEditContext` back OFF this session, leaving
    /// the slot empty so a later `close()` releases nothing.
    ///
    /// For a gate continuation whose `claude` never started: the runner retries
    /// the launch in a fresh pane and the retry inherits this context (its
    /// worktree claim + heartbeat) instead of the dead pane releasing it.
    pub fn take_isolated_edit_ctx(
        &self,
    ) -> Option<crate::agent_worktree::isolated_edit::IsolatedEditContext> {
        self.isolated_edit_ctx
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    /// Every worktree the parked `IsolatedEditContext` materialized — empty
    /// when none is parked: part of what a session could have edited, for the
    /// question whether it left work that exists only on this computer.
    ///
    /// `Err` on a poisoned slot: "could not read the context" must stay
    /// distinguishable from "no context is parked", which says that there is
    /// nothing more to check.
    pub fn isolated_edit_worktree_paths(&self) -> Result<Vec<std::path::PathBuf>, String> {
        let slot = self
            .isolated_edit_ctx
            .lock()
            .map_err(|e| format!("isolated-edit context lock poisoned: {e}"))?;
        Ok(slot
            .as_ref()
            .map(|ctx| {
                ctx.worktrees
                    .iter()
                    .map(|w| w.worktree_path.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Every owner-token session id a worktree claim held BY this terminal can
    /// carry: its coord session id, and the discriminator its parked
    /// `IsolatedEditContext` acquired its claims under (a gate continuation's is
    /// derived from its anchor, not the coord session). The claim is keyed on
    /// the worktree this terminal runs in, so the coord-warn lookup finds this
    /// terminal's own claim and must recognise it as ours.
    fn coord_warn_own_session_ids(&self) -> Vec<uuid::Uuid> {
        let mut ids: Vec<uuid::Uuid> = self.coord_session_id().into_iter().collect();
        if let Ok(slot) = self.isolated_edit_ctx.lock() {
            if let Some(id) = slot.as_ref().and_then(|ctx| ctx.session_id()) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    /// Clone the per-session grid handle so callers can snapshot or read text.
    pub fn grid(&self) -> Arc<Mutex<Grid>> {
        self.grid.clone()
    }

    /// The rendered grid as `(lines, cursor_row)` — the input every idle
    /// predicate reads. Lock-poison tolerant (reads the inner value) so a
    /// poisoned grid never wedges a caller; the guard never crosses an await.
    pub fn grid_text(&self) -> (Vec<String>, u16) {
        let grid = self.grid();
        let guard = grid.lock().unwrap_or_else(|e| e.into_inner());
        let snap = guard.text_snapshot();
        (snap.lines, snap.cursor_row)
    }

    /// [`Self::grid_text`] WITHOUT blocking: `None` while another thread holds
    /// the grid lock, so the PTY write path never waits on the reader thread.
    /// A poisoned lock is read through, like [`Self::grid_text`].
    pub fn try_grid_text(&self) -> Option<(Vec<String>, u16)> {
        let guard = match self.grid.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        let snap = guard.text_snapshot();
        Some((snap.lines, snap.cursor_row))
    }

    /// This terminal's operator-input episode latch
    /// ([`super::operator_input::InputEpisodes`]).
    pub fn operator_input_episodes(&self) -> &super::operator_input::InputEpisodes {
        &self.operator_input
    }

    /// When a person last used this terminal, and when it last had the keyboard.
    pub fn persons_use(&self) -> &super::operator_input::PersonsUse {
        &self.persons_use
    }

    /// The rendered grid with the cursor position — the input the graceful-exit
    /// screen checks read. Lock-poison tolerant, like [`Self::grid_text`].
    pub fn grid_screen(&self) -> crate::terminal::graceful_exit::ScreenText {
        let grid = self.grid();
        let guard = grid.lock().unwrap_or_else(|e| e.into_inner());
        let snap = guard.text_snapshot();
        crate::terminal::graceful_exit::ScreenText {
            cursor_row_dim: Some(guard.row_dim_mask(snap.cursor_row)),
            lines: snap.lines,
            cursor_row: snap.cursor_row,
            cursor_col: snap.cursor_col,
        }
    }

    /// One screen read for the wind-down verdict: the input-area screen the
    /// grid's veto judges, and since when this process has seen the screen
    /// unchanged (`None` on a poisoned tracker — never a fresh window, which
    /// would be a confident "quiet since now" on a failure).
    pub fn observe_screen_quiet(
        &self,
    ) -> (crate::terminal::graceful_exit::ScreenText, Option<i64>) {
        let screen = self.grid_screen();
        let fingerprint = qontinui_runner_lib::looping_agent::idle::screen_fingerprint(
            &screen.lines,
            screen.cursor_row,
            screen.cursor_col,
        );
        let observed_at_ms = chrono::Utc::now().timestamp_millis();
        let since = self
            .screen_quiet_tracker
            .lock()
            .ok()
            .map(|mut tracker| tracker.observe(fingerprint, observed_at_ms));
        (screen, since)
    }

    /// Debounced idle gate: the grid looks idle
    /// ([`qontinui_runner_lib::looping_agent::idle::snapshot_looks_idle`]), and
    /// after `debounce` it still looks idle AND renders identical text — nothing
    /// streamed in between. For callers about to INJECT input (the session
    /// message poller); wind-down observation uses [`Self::observe_grid_idle`],
    /// which does not sleep.
    pub async fn looks_idle_quiescent(&self, debounce: std::time::Duration) -> bool {
        matches!(
            self.idle_quiescence_probe(debounce).await,
            Some(probe) if probe.idle
        )
    }

    /// [`Self::looks_idle_quiescent`], keeping the SECOND read for a caller
    /// that needs the settled screen as well as the verdict — the looping-agent
    /// supervisor reads `snapshot_context_low` off it.
    ///
    /// `None` when the FIRST read was not idle: nothing was slept on and there
    /// is no second read, which is the supervisor's existing behaviour (it
    /// computes neither `idle` nor `context_low` in that case). `Some` carries
    /// the quiescence verdict beside the settled lines, so a caller that wants
    /// the screen does not have to re-derive the debounce — this is the ONE
    /// implementation of it, as `looping_agent::idle`'s module docs claim for
    /// the predicate underneath.
    pub async fn idle_quiescence_probe(
        &self,
        debounce: std::time::Duration,
    ) -> Option<IdleQuiescence> {
        use qontinui_runner_lib::looping_agent::idle::snapshot_looks_idle;

        let (lines_a, cursor_a) = self.grid_text();
        if !snapshot_looks_idle(&lines_a, cursor_a) {
            return None;
        }
        tokio::time::sleep(debounce).await;
        let (lines_b, cursor_b) = self.grid_text();
        Some(IdleQuiescence {
            idle: snapshot_looks_idle(&lines_b, cursor_b)
                && lines_a == lines_b
                && cursor_a == cursor_b,
            lines: lines_b,
        })
    }

    /// The pane's root process id — the shell the PTY spawned — or `None` for
    /// a pane with no local process (a remote pane). The root of the subtree
    /// [`crate::terminal::graceful_exit::probe_claude_under`] walks.
    pub fn child_pid(&self) -> Option<u32> {
        self.child_pid
    }

    /// One wind-down grid observation, with NO sleep: a single grid snapshot
    /// bracketed by two reads of the grid generation, timestamped when it was
    /// read, folded through this pane's
    /// [`qontinui_runner_lib::wind_down::GridIdleTracker`]. A generation that
    /// moved during the read counts as busy (evidence `generation_moved`; any
    /// other busy read carries the clause of the predicate that vetoed idle); the tracker extends an idle window
    /// only across observations with an unchanged generation, which is what
    /// stands in for a quiescence debounce. A poisoned tracker is
    /// `GridIdle::Unknown`, never a fresh window.
    ///
    /// ⚠ The timestamp is `Utc::now()` — **WALL CLOCK, not a monotonic
    /// instant**, so the idle window it feeds measures elapsed wall time. A
    /// backward or forward step of at least the grace period (an NTP
    /// correction, a VM resume, a manual clock set) therefore moves the window
    /// without the pane having been idle for it, and can promote a pane to
    /// `Eligible`. This was harmless while Phase 1 only reported the verdict;
    /// **it is not any more** — the Phase 4 wind-down executor closes panes on
    /// it.
    ///
    /// It is SETTLED, but not here and not by a monotonic clock. A monotonic
    /// window cannot be built at this seam: the same verdict also folds coord's
    /// `finished_at`, which arrives as a wall-clock instant over the wire, and
    /// the `since` this produces is reported over `/restart-readiness` as
    /// absolute epoch millis. Instead `session::wind_down_executor`'s
    /// `ClockJumpGuard` measures the wall clock against the monotonic one on
    /// every tick and quarantines wind-down for a full grace period whenever
    /// they disagree — so a stepped window is refused rather than acted on. See
    /// that module's "Hazard 1" section.
    pub fn observe_grid_idle(&self) -> qontinui_runner_lib::wind_down::GridIdle {
        use qontinui_runner_lib::looping_agent::idle::idle_verdict;
        use qontinui_runner_lib::wind_down::GridBusyEvidence;

        let generation_before = self.grid_generation();
        let (lines, cursor_row) = self.grid_text();
        let observed_at_ms = chrono::Utc::now().timestamp_millis();
        let generation_after = self.grid_generation();
        let busy = GridBusyEvidence::of_observation(
            generation_before,
            generation_after,
            idle_verdict(&lines, cursor_row),
        );
        match self.grid_idle_tracker.lock() {
            Ok(mut tracker) => {
                tracker.observe(busy, generation_before, generation_after, observed_at_ms)
            }
            Err(_) => qontinui_runner_lib::wind_down::GridIdle::Unknown,
        }
    }

    /// The last state-bearing OSC 9999 payload this pane reported. `Ok(None)`
    /// means it never reported one; `Err` means the slot could not be read.
    pub fn last_agent_status(&self) -> Result<Option<ObservedAgentState>, String> {
        self.agent_status_last
            .lock()
            .map(|slot| slot.clone())
            .map_err(|e| format!("agent-status slot poisoned: {e}"))
    }

    /// Gracefully exit the `claude` in this pane (plan
    /// `2026-09-13-drained-runner-never-reaches-idle`, D5) and call `close_tab`
    /// only once it is gone. See [`crate::terminal::graceful_exit`] for the
    /// protocol. Crate code reaches this through `TerminalManager::graceful_exit`,
    /// the one public entry point, whose close also drops the pane from the
    /// manager and skips the kill when the pane's process already exited.
    ///
    /// `authority` is the caller's close authority, checked once the probe has
    /// found a live `claude` and before any byte is typed. See
    /// [`crate::terminal::close_authority`].
    ///
    /// `exempt` is the child-gate policy: what it leaves out is not counted
    /// against the close. It reaches the FIRST probe only, the one whose child
    /// count the gate reads. Every later probe (the wait for `claude` to leave)
    /// leaves nothing out, so the pane is not closed over a helper process that
    /// is still there.
    pub(super) async fn graceful_exit_then<C, CF>(
        &self,
        deadline: std::time::Duration,
        close_tab: C,
        authority: Option<crate::terminal::close_authority::CloseAuthority>,
        exempt: crate::terminal::graceful_exit::ChildExemptions,
    ) -> crate::terminal::graceful_exit::GracefulExitOutcome
    where
        C: FnOnce() -> CF,
        CF: std::future::Future<Output = crate::terminal::graceful_exit::CloseTabResult>,
    {
        let root = self.child_pid;
        let mut first = Some(exempt);
        self.graceful_exit_driven(
            crate::terminal::graceful_exit::ExitTiming::with_deadline(deadline),
            move |tracked| {
                let exempt = first
                    .take()
                    .unwrap_or_else(crate::terminal::graceful_exit::ChildExemptions::none);
                async move {
                    crate::terminal::graceful_exit::probe_claude_under_exempting(
                        root, tracked, &exempt,
                    )
                    .await
                }
            },
            close_tab,
            authority,
        )
        .await
    }

    /// The seam the invariant tests drive: everything but the process probe is
    /// the production path (the real writer and the real grid).
    async fn graceful_exit_driven<P, PF, C, CF>(
        &self,
        timing: crate::terminal::graceful_exit::ExitTiming,
        probe: P,
        close_tab: C,
        authority: Option<crate::terminal::close_authority::CloseAuthority>,
    ) -> crate::terminal::graceful_exit::GracefulExitOutcome
    where
        P: FnMut(Vec<crate::terminal::graceful_exit::ProcIdentity>) -> PF,
        PF: std::future::Future<Output = crate::terminal::graceful_exit::ClaudeProbe>,
        C: FnOnce() -> CF,
        CF: std::future::Future<Output = crate::terminal::graceful_exit::CloseTabResult>,
    {
        use crate::terminal::graceful_exit::{drive_graceful_exit, GracefulExitOutcome};

        info!(
            terminal_id = %self.id,
            deadline_s = timing.deadline.as_secs(),
            authority = authority.is_some(),
            "graceful_exit: starting"
        );
        let outcome = drive_graceful_exit(
            |bytes| self.write(bytes, PtyWriteCaller::GracefulExit),
            || self.grid_screen(),
            probe,
            close_tab,
            timing,
            authority,
        )
        .await;
        match &outcome {
            GracefulExitOutcome::NoCloseAuthority { claude_pids } => warn!(
                terminal_id = %self.id,
                pids = ?claude_pids,
                outcome = outcome.word(),
                "graceful_exit: refused no_close_authority — a live claude is in the pane and \
                 the caller presented no CloseAuthority; nothing typed, nothing closed"
            ),
            GracefulExitOutcome::ExitStuck { claude_pids, .. } => warn!(
                terminal_id = %self.id,
                pids = ?claude_pids,
                "graceful_exit: claude outlived the deadline — left RUNNING, tab not closed"
            ),
            GracefulExitOutcome::CloseRefused { reason, .. } => warn!(
                terminal_id = %self.id,
                "graceful_exit: the pane could not be proven clear at the close — \
                 nothing killed, tab left open: {reason}"
            ),
            GracefulExitOutcome::CloseOutcomeUnknown { detail, .. } => warn!(
                terminal_id = %self.id,
                "graceful_exit: the close was attempted and its result is UNKNOWN — \
                 do not read this as the tab being left alone: {detail}"
            ),
            other => info!(terminal_id = %self.id, outcome = ?other, "graceful_exit: done"),
        }
        outcome
    }

    /// The pane's own root process id, for the graceful-exit probe.
    pub(super) fn pane_root_pid(&self) -> Option<u32> {
        self.child_pid
    }

    /// Close the tab after a graceful exit. When the pane's own process has
    /// already exited — the `claude` WAS the pane root and `/exit` ended it —
    /// nothing is killed: there is no process of ours left, and a kill aimed at
    /// a dead pid can only land on whatever reused it. Otherwise the pane holds
    /// a bare shell (the caller established no `claude` is alive anywhere) and
    /// the ordinary close applies.
    ///
    /// Whether to kill is `is_alive()`, a COARSE proxy — it answers "is the pane's
    /// shell running", not "is a live `claude` in this pane". The relaunch
    /// window that makes the difference is closed one level up, by
    /// `TerminalManager::graceful_exit`'s re-probe, which refuses the close
    /// rather than reaching this function at all when a `claude` reappeared
    /// (see `graceful_exit::CloseTabResult`).
    pub(super) fn close_after_graceful_exit(&self) {
        let kind = if self.is_alive() {
            CloseKind::Kill
        } else {
            CloseKind::AlreadyExited
        };
        self.close_inner(None, kind);
    }

    /// Check if the shell process is still alive.
    pub fn is_alive(&self) -> bool {
        self.is_alive.load(Ordering::Relaxed)
    }

    /// Whether the pane's process REALLY exited, as opposed to a handoff
    /// detach. A handoff close (or an abandoned one) clears `is_alive` while
    /// the process lives on in its holder, so `!is_alive()` alone reads a
    /// detach as an exit. The waiter clears `is_alive` before it records the
    /// exit snapshot, so the snapshot alone would miss a just-exited pane:
    /// an exit is a cleared `is_alive` with either a snapshot or no handoff
    /// intent (a handoff records its intent before it clears the flag, and a
    /// holder that died under a handoff records a snapshot).
    pub fn has_really_exited(&self) -> bool {
        !self.is_alive()
            && (self.exit_snapshot().is_some()
                || CloseIntent::load(&self.close_intent) != CloseIntent::Handoff)
    }

    /// The waiter's frozen exit facts and exit instant, `None` while the
    /// process runs. See the `exit_snapshot` field.
    pub fn exit_snapshot(&self) -> Option<(PaneExitFacts, std::time::Instant)> {
        self.exit_snapshot.lock().ok().and_then(|s| *s)
    }

    /// Test seam: flip the liveness flag of a PTY-less fixture. Set it back to
    /// `false` before the session drops, or `Drop` runs `close()`.
    #[cfg(test)]
    pub(crate) fn set_alive_for_test(&self, alive: bool) {
        self.is_alive.store(alive, Ordering::Relaxed);
    }

    /// The shell process's exit code, once the waiter thread has recorded one.
    ///
    /// `None` means either "still running" or "exited but the wait itself
    /// failed" -- callers that must tell those apart consult [`Self::is_alive`].
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code.lock().ok().and_then(|ec| *ec)
    }

    /// Kill the shell process and clean up threads.
    ///
    /// Unbounded by design for the interactive single-close path (a user
    /// closing one pane): the joins are already individually capped at 2 s each
    /// and there is no competing work. The app-shutdown path uses
    /// [`Self::close_with_deadline`] instead.
    ///
    /// `pub(super)`, like every session-level close entry point: only
    /// `crate::terminal` may call one. Everything else closes a pane through
    /// `TerminalManager`, which is where the close-site roster
    /// (`runner_close_sites.txt`) finds and classes every caller. A
    /// session-level call from outside `terminal/` would be a close the
    /// roster's scan of `terminal/` cannot see, so it does not compile.
    pub(super) fn close(&self) {
        self.close_with_deadline(None);
    }

    /// Kill the shell process and clean up threads, optionally under a
    /// deadline.
    ///
    /// Plan `2026-08-19-runner-blocked-ui-thread-cannot-be-closed`, Phase 2
    /// step 5. `deadline = None` is today's behaviour, unchanged.
    /// `Some(instant)` clamps every blocking step to what is left:
    ///
    /// - the `taskkill` gets `min(TASKKILL_TIMEOUT, remaining)` instead of an
    ///   uncapped `Command::output()`;
    /// - each thread join gets `min(2s, remaining)`;
    /// - once nothing is left, the joins and the shim-dir sweep are skipped
    ///   (the PTY child is already dead by then — that part always runs).
    ///
    /// `pub(super)` — see [`Self::close`].
    pub(super) fn close_with_deadline(&self, deadline: Option<std::time::Instant>) {
        self.close_inner(deadline, CloseKind::Kill);
    }

    /// Close this pane for a runner RESTART: a holder-backed pane is detached
    /// from its PTY holder and its process is LEFT RUNNING for the next
    /// runner's boot sweep to adopt; a pane with no live holder is killed
    /// exactly as by [`Self::close_with_deadline`]. Plan
    /// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
    /// D2.
    ///
    /// `pub(super)` — see [`Self::close`].
    pub(super) fn close_for_handoff(&self, deadline: Option<std::time::Instant>) -> HandoffOutcome {
        self.close_inner(deadline, CloseKind::Handoff)
    }

    /// Whether this pane's process lives in an out-of-process holder that a
    /// handoff close would detach rather than kill.
    pub fn is_holder_backed(&self) -> bool {
        self.io.holder_handoff().is_some()
    }

    /// The close body, one for every [`CloseKind`]. `AlreadyExited` skips only
    /// the process kill — for a pane whose process is known to have exited
    /// already ([`Self::close_after_graceful_exit`]); every other teardown
    /// step runs. `Handoff` on a holder-backed pane keeps everything the live
    /// process still owns (D2); on any other pane it IS `Kill`. The returned
    /// [`HandoffOutcome`] is meaningful for `Handoff` only.
    fn close_inner(&self, deadline: Option<std::time::Instant>, kind: CloseKind) -> HandoffOutcome {
        self.close_inner_with(
            deadline,
            kind,
            self.app_handle.as_ref().map(|app| TauriExitSink { app }),
        )
    }

    /// [`Self::close_inner`] with the notice sink supplied — the seam a test
    /// drives without a Tauri `AppHandle`.
    fn close_inner_with<S: ExitNoticeSink>(
        &self,
        deadline: Option<std::time::Instant>,
        kind: CloseKind,
        sink: Option<S>,
    ) -> HandoffOutcome {
        // A handoff needs a live holder to hand the process to; without one
        // (a `LocalPty`, a holder already gone) it is an ordinary kill.
        let holder = match kind {
            CloseKind::Handoff => self.io.holder_handoff(),
            CloseKind::Kill | CloseKind::AlreadyExited => None,
        };
        let handoff = holder.is_some();
        info!(terminal_id = %self.id, ?kind, handoff, "Closing terminal session");
        // SeqCst, and BEFORE the kill or the release: the waiter classifies
        // the settle that act causes by this intent (D3).
        if handoff {
            CloseIntent::Handoff.store(&self.close_intent);
            // Before the detach, so no close it provokes (the webview's
            // `pty-exit` record-close above all) can retire the record the
            // next runner adopts this pane under, queue a coord `Closed`, or
            // revoke the workdir's coord-mcp nonce the live process still
            // uses (plan Phase 0, probe 6).
            if let Some(store) = self.lifecycle_store() {
                store.mark_terminal_handed_off(&self.id);
            }
        } else {
            CloseIntent::RunnerKill.store(&self.close_intent);
        }
        self.is_alive.store(false, Ordering::SeqCst);
        self.typed.close();

        // Phase 2 — drop the isolated edit context first so the
        // claim-release fire-and-forget posts ahead of the PTY teardown
        // (release uses tokio::spawn; running it before we drain threads
        // makes ordering observable in coord audit logs). NOT on a handoff:
        // the process that holds those claims is still running, and keeps
        // them until it really exits (D2 step 2).
        if !handoff {
            if let Ok(mut slot) = self.isolated_edit_ctx.lock() {
                slot.take();
            }
        }

        // Kill the child process tree, if there is one.
        //
        // Floored, unlike the joins: an exhausted budget may skip a thread
        // join, but it must never skip the kill — that would leak the whole
        // PTY child tree. Bounding it at all is what `close_all()` needs: it
        // walks EVERY live terminal on shutdown (138 were live during the
        // 2026-08-30 wedge), so an unbounded taskkill is a per-terminal
        // blocked thread at exactly the moment the process is trying to exit.
        match (kind, handoff) {
            (_, true) => info!(
                terminal_id = %self.id,
                "handoff close — detaching the pane from its PTY holder, no kill"
            ),
            (CloseKind::AlreadyExited, false) => info!(
                terminal_id = %self.id,
                "pane process already exited — closing without a kill"
            ),
            (CloseKind::Kill | CloseKind::Handoff, false) => {
                let kill_budget =
                    std::cmp::max(clamp_to_deadline(TASKKILL_TIMEOUT, deadline), KILL_FLOOR);
                if let Err(e) = self.io.kill(kill_budget) {
                    warn!(terminal_id = %self.id, pid = ?self.child_pid, "{e}");
                }
            }
        }

        // Drop the writer to signal EOF on stdin.
        //
        // BOUNDED + poison-recovering (Phase 2 step 5). `self.writer.lock()`
        // was unbounded and sits INSIDE the deadline: a writer lock held by a
        // thread blocked on a full PTY parks this worker past its slice, and
        // `TerminalManager::close_all` only checks the clock BETWEEN sessions,
        // so it cannot see that happen. The bare `if let Ok(..)` was also a
        // silent skip on poison. Both are now explicit outcomes.
        let lock_budget = lock_acquire_budget(deadline);
        match crate::safe_lock::lock_with_deadline(&self.writer, "terminal writer", lock_budget) {
            Some(mut writer) => drop(writer.flush()),
            None => warn!(
                terminal_id = %self.id,
                "Could not acquire the writer lock within the shutdown budget — skipping \
                 the stdin flush (the PTY child has been killed, UNLESS this close is \
                 AlreadyExited — the graceful-exit path, where the child exited on its own \
                 `/exit` — or a Handoff, where it is still running in its holder)"
            ),
        }

        // Release the pane's handles — for a local PTY this closes the OS pipe
        // and unblocks the reader thread which may be stuck in a blocking
        // read() call. Bounded for the same reason as the writer above.
        // `release` can fail for more than a spent budget — a holder pane
        // released after a kill that did not land says so in its error — so
        // the log carries the pane's own reason rather than assuming one.
        //
        // On a handoff this release IS the detach (no prior `kill`), and it is
        // floored like the kill: a detach squeezed to nothing by an exhausted
        // shutdown budget would end the connection without the holder taking
        // the frame, which reads as UNCONFIRMED.
        let release_budget = if handoff {
            std::cmp::max(lock_budget, KILL_FLOOR)
        } else {
            lock_budget
        };
        let released = self.io.release(release_budget);
        if let Err(e) = &released {
            warn!(
                terminal_id = %self.id,
                error = %e,
                "pane release reported an error (see `error`); any handle it \
                 could not release is released by process exit"
            );
        }

        // Join threads with a timeout so we never hang the UI. Under a
        // shutdown deadline the per-join cap shrinks with the remaining budget,
        // and hits zero rather than adding 2 s per terminal past it.
        if let Ok(mut handle) = self.reader_join.lock() {
            if let Some(h) = handle.take() {
                join_with_timeout(
                    h,
                    "reader",
                    &self.id,
                    clamp_to_deadline(JOIN_TIMEOUT, deadline),
                );
            }
        }
        if let Ok(mut handle) = self.waiter_join.lock() {
            if let Some(h) = handle.take() {
                join_with_timeout(
                    h,
                    "waiter",
                    &self.id,
                    clamp_to_deadline(JOIN_TIMEOUT, deadline),
                );
            }
        }

        // Install-interception cleanup (plan §4 Phase 4): remove this terminal's
        // per-terminal shim bin dir so it does not leak after the PTY child is
        // reaped. Best-effort + no-op when interception was never enabled (the
        // dir simply won't exist). The stale-sweep at the next materialize reaps
        // anything a crash left behind.
        //
        // This reaps the INSTALL-INTERCEPT dir only. The always-on IDENTITY dir
        // is shared by every terminal of this runner build (Phase 6, B2), so
        // deleting it here would pull the PATH shims out from under every other
        // live pane; `sweep_stale` owns its lifetime instead.
        //
        // A recursive `remove_dir_all` is the one remaining unbounded step, so
        // it is skipped once the shutdown budget is gone. `sweep_stale` reaps
        // what is left at the next materialize — exactly as it already does
        // after a crash.
        //
        // Not on a handoff: the live child's `PATH` still points at that dir,
        // and the adopting runner owns it from then on (D2 step 6).
        if handoff {
            debug!(
                terminal_id = %self.id,
                "Handoff — the install-intercept shim dir stays with the live process"
            );
        } else if clamp_to_deadline(JOIN_TIMEOUT, deadline).is_zero() && deadline.is_some() {
            debug!(
                terminal_id = %self.id,
                "Shutdown budget exhausted — leaving the shim dir to the stale sweep"
            );
        } else {
            crate::install_effects_producer::intercept::shim_materializer::cleanup(
                &std::env::temp_dir(),
                &self.id,
            );
        }

        // Tell the webview the SESSION is gone — not merely that a child
        // exited. This is the notice an out-of-band `terminal_close` (the
        // Tauri command, the MCP/HTTP `tauri_proxy` door, or the backend
        // relay — and on a headless runner that door is the only one there
        // is) used to send nowhere at all, leaving the tab rendered forever
        // against a torn-down session. The waiter thread's own notice cannot
        // stand in for it: for a pane whose child had already exited the
        // waiter is long gone by now, and even when it did just fire, it
        // fired while `terminal_list` still listed this terminal — so the
        // re-sync it triggered had no reason to drop the tab.
        //
        // It runs LAST on purpose. `TerminalManager::close` has already
        // removed the session from its map and the pane's handles are
        // released above, so the re-sync this notice triggers reads a
        // `terminal_list` the terminal is genuinely absent from.
        //
        // A handoff sends the handed-off notice INSTEAD (D2 step 7): the
        // exit notice makes the webview drop the tab and record a close, and
        // the session did not end — its process is alive for the next runner.
        let Some(holder) = holder else {
            self.notify_exit_on_teardown(sink);
            info!(terminal_id = %self.id, "Terminal session closed");
            return HandoffOutcome::KilledInProcess;
        };
        // The notice is chosen AFTER the release, from what the pane reports
        // then (review round 2).
        let after = self.io.holder_handoff();
        let holder_gone = after.is_none();
        let outcome = handoff_outcome(&holder, after, released, self.protection_probe);
        if holder_gone && matches!(outcome, HandoffOutcome::Unconfirmed { .. }) {
            // An unconfirmed handoff whose holder is GONE handed nothing off:
            // the pane really ended. Withdraw the handed-off mark so a close of
            // this terminal is a real close again, and send the EXIT notice.
            if let Some(store) = self.lifecycle_store() {
                store.unmark_terminal_handed_off(&self.id);
            }
            self.notify_exit_on_teardown(sink);
        } else if let Some(sink) = sink {
            sink.emit_handed_off(&self.id, holder.holder_pid);
        }
        match &outcome {
            HandoffOutcome::Detached { holder_pid } => info!(
                terminal_id = %self.id,
                holder_pid,
                child_pid = holder.child_pid,
                "Terminal session handed off — process left running in its holder"
            ),
            HandoffOutcome::KilledUnprotected { holder_pid, reason } => warn!(
                terminal_id = %self.id,
                holder_pid,
                reason = %reason,
                "Terminal session detached, but its holder shares the runner's unit cgroup \
                 and dies with it — reported KILLED, not survivable"
            ),
            HandoffOutcome::Unconfirmed { holder_pid, reason } => warn!(
                terminal_id = %self.id,
                holder_pid,
                reason = %reason,
                "Terminal session released for handoff, but the detach is UNCONFIRMED — it may \
                 survive; the next boot sweep decides"
            ),
            HandoffOutcome::KilledInProcess => {}
        }
        outcome
    }

    /// The app's session lifecycle store, when this session runs in an app.
    fn lifecycle_store(
        &self,
    ) -> Option<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>> {
        let app = self.app_handle.as_ref()?;
        tauri::Manager::try_state::<
            Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
        >(app)
        .map(|s| s.inner().clone())
    }

    /// Give up on handing this pane off WITHOUT touching it — the handoff
    /// teardown's total budget ran out before its turn (plan
    /// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
    /// review round 1). Its intent is recorded as a handoff and its terminal
    /// marked handed off, exactly as a handoff close would, but nothing is
    /// released: the imminent process exit ends this runner's connections,
    /// which the holder reads as a detach, so the process lives on UNCONFIRMED.
    /// The caller must not let the session DROP afterwards — a drop of a live
    /// session closes it, and that close kills.
    pub(super) fn abandon_for_handoff(&self) -> HandoffOutcome {
        let holder_pid = self.io.holder_handoff().map(|h| h.holder_pid).unwrap_or(0);
        CloseIntent::Handoff.store(&self.close_intent);
        if let Some(store) = self.lifecycle_store() {
            store.mark_terminal_handed_off(&self.id);
        }
        self.is_alive.store(false, Ordering::SeqCst);
        self.typed.close();
        warn!(
            terminal_id = %self.id,
            holder_pid,
            "handoff budget exhausted — pane left to its holder unreleased (UNCONFIRMED)"
        );
        HandoffOutcome::Unconfirmed {
            holder_pid,
            reason: "the handoff teardown's budget ran out before this pane's release".to_string(),
        }
    }

    /// Send the pane's tear-down exit notice. Returns `true` when one was sent.
    ///
    /// Split out of [`Self::close_with_deadline`] so the behaviour is testable
    /// without a Tauri `AppHandle`: a test passes its own sink, and `None` is
    /// the unit-fixture case (no app to emit on).
    ///
    /// Deliberately unconditional — it does not check whether the waiter
    /// thread already announced an exit. The receiver is idempotent
    /// (`TerminalInstance` records the first exit it sees for a pane and
    /// ignores repeats), and suppressing this one whenever the waiter had
    /// spoken would re-open the exact hole it closes: the waiter speaks while
    /// the session is still listed, this notice speaks after it is not.
    fn notify_exit_on_teardown<S: ExitNoticeSink>(&self, sink: Option<S>) -> bool {
        let Some(sink) = sink else {
            return false;
        };
        debug!(
            terminal_id = %self.id,
            "Announcing terminal-exit for a torn-down session"
        );
        sink.emit_exit(&self.id, self.exit_code(), self.total_bytes_produced());
        true
    }

    /// Kill the PTY child tree and nothing else.
    ///
    /// The app-shutdown fallback for terminals reached after
    /// `TerminalManager::close_all`'s global deadline has already elapsed.
    /// Killing the process tree is the only step whose omission LEAKS something
    /// past process exit, so it is the only step kept; the thread joins, the
    /// PTY-handle drop and the shim sweep are all reclaimed by the imminent
    /// `process::exit` or by the next boot's stale sweep.
    ///
    /// `pub(super)` — see [`Self::close`].
    pub(super) fn close_kill_only(&self) {
        warn!(
            terminal_id = %self.id,
            "Shutdown deadline exhausted — kill-only terminal teardown"
        );
        // SeqCst, before the kill — see `CloseIntent`.
        CloseIntent::RunnerKill.store(&self.close_intent);
        self.is_alive.store(false, Ordering::SeqCst);
        self.typed.close();

        if let Err(e) = self.io.kill(KILL_FLOOR) {
            warn!(terminal_id = %self.id, pid = ?self.child_pid, "kill-only {e}");
        }
    }
}

/// `spawn_with_io` failed after the pane was built (pty_holder review
/// follow-up L2): its writer or reader could not be opened, or a thread could
/// not be spawned. When the WAITER thread fails to spawn, the already-running
/// reader thread holds the pane — through the `WireFlow` and its reader — and
/// blocks until the pane's output ends, so the pane is never dropped and no
/// `Drop` ever runs: the child would outlive a spawn that reported failure,
/// with no session to close it. When the READER thread fails to spawn the pane
/// is dropped on return, but a `LocalPty` has no kill on drop. Either way, end
/// it here — kill, then release, which ends the reader's stream so a running
/// reader thread exits — and return `reason` as the spawn's error. (A holder
/// pane's own `Drop` then sees it released and does not kill again.)
fn abandon_pane(io: &dyn PaneIo, id: &TerminalId, reason: String) -> String {
    warn!(terminal_id = %id, pid = ?io.pid(), "{reason} — ending the pane rather than orphaning it");
    if let Err(e) = io.kill(TASKKILL_TIMEOUT) {
        warn!(terminal_id = %id, error = %e, "abandoned pane: kill failed");
    }
    if let Err(e) = io.release(lock_acquire_budget(None)) {
        warn!(terminal_id = %id, error = %e, "abandoned pane: release reported an error");
    }
    reason
}

#[cfg(test)]
impl TerminalSession {
    /// Test seam: run the waiter's settle for this session — the exact body
    /// the waiter thread runs once `wait` returns `waited` — against `effects`.
    /// `true` when it concluded the pane was handed off.
    pub(crate) fn settle_waiter_for_test(
        &self,
        waited: Result<i32, String>,
        effects: &dyn WaiterEffects,
    ) -> bool {
        self.waiter().settled(waited, effects) == WaiterVerdict::HandedOff
    }

    /// The [`Waiter`] over this session's own slots.
    fn waiter(&self) -> Waiter {
        Waiter {
            id: self.id.clone(),
            title: self.title(),
            alive: self.is_alive.clone(),
            exit_code: self.exit_code.clone(),
            exit_snapshot: self.exit_snapshot.clone(),
            coord_session_id: self.coord_session_id.clone(),
            on_exit: self.on_exit.clone(),
            close_intent: self.close_intent.clone(),
            io: self.io.clone(),
            session_start_report: self.session_start_report.clone(),
            pane_cli: Default::default(),
            grid: self.grid.clone(),
            started: Instant::now(),
            announced: std::sync::mpsc::channel().1,
            all_read: std::sync::mpsc::channel().1,
            produced: self.total_bytes_produced.clone(),
        }
    }

    /// Test seam: the waiter thread of a terminal that is just being opened, as
    /// `spawn_with_io` starts it. It ends when its effects have run.
    pub(crate) fn start_waiter_for_test(
        &self,
        effects: impl WaiterEffects + 'static,
    ) -> thread::JoinHandle<()> {
        let (unannounced, announced) = std::sync::mpsc::channel();
        *self.unannounced.lock().unwrap() = Some(unannounced);
        let waiter = Waiter {
            announced,
            ..self.waiter()
        };
        thread::spawn(move || {
            waiter.run(&effects);
        })
    }

    /// Test seam: a handoff close with `sink` in place of the Tauri sink.
    pub(crate) fn close_for_handoff_with<S: ExitNoticeSink>(
        &self,
        deadline: Option<std::time::Instant>,
        sink: Option<S>,
    ) -> HandoffOutcome {
        self.close_inner_with(deadline, CloseKind::Handoff, sink)
    }

    /// Test seam: how a handoff close observes holder protection.
    pub(crate) fn set_protection_probe_for_test(
        &mut self,
        probe: fn(u32) -> crate::session::tracking_health::HolderProtection,
    ) {
        self.protection_probe = probe;
    }

    /// Test seam: rename a fixture session (`make_test_session` is `"test"`).
    pub(crate) fn set_id_for_test(&mut self, id: &str) {
        self.id = id.to_string();
    }

    /// Test seam: say that the pane's root process is `pid`.
    #[cfg(test)]
    pub(crate) fn set_child_pid_for_test(&mut self, pid: Option<u32>) {
        self.child_pid = pid;
    }

    /// Test seam: give a fixture session this input.
    #[cfg(test)]
    pub(crate) fn set_writer_for_test(&mut self, writer: Box<dyn Write + Send>) {
        self.writer = Arc::new(Mutex::new(writer));
    }

    /// Test seam: put a fixture session on `io`, alive, as a spawn would.
    pub(crate) fn set_io_for_test(&mut self, io: Arc<dyn PaneIo>) {
        self.child_pid = io.pid();
        self.io = io;
        self.is_alive.store(true, Ordering::SeqCst);
    }
}

/// A handoff close's verdict for one holder pane, from the holder facts read
/// BEFORE the release (`before`), the facts after it (`after`) and the
/// release's own result. Pure, so D4's classification is tested on its own.
///
/// `protection` observes the live holder (production:
/// `holder_census::holder_protection`): `UnprotectedCgroup` is reported
/// KILLED (D4), and an unobservable `Unknown` is never read as survivable.
fn handoff_outcome(
    before: &super::pane_io::HolderHandoff,
    after: Option<super::pane_io::HolderHandoff>,
    released: Result<(), String>,
    protection: fn(u32) -> crate::session::tracking_health::HolderProtection,
) -> HandoffOutcome {
    use crate::session::tracking_health::HolderProtection;
    let holder_pid = before.holder_pid;
    if let Err(e) = released {
        return HandoffOutcome::Unconfirmed {
            holder_pid,
            reason: format!("release failed: {e}"),
        };
    }
    let confirmed = after.as_ref().is_some_and(|h| h.detach_confirmed);
    if !confirmed {
        return HandoffOutcome::Unconfirmed {
            holder_pid,
            reason: match after {
                Some(_) => "the holder did not take the detach within its budget".to_string(),
                None => "the holder was gone by the end of the release".to_string(),
            },
        };
    }
    match protection(holder_pid) {
        HolderProtection::Protected => HandoffOutcome::Detached { holder_pid },
        HolderProtection::UnprotectedCgroup => HandoffOutcome::KilledUnprotected {
            holder_pid,
            reason: HandoffOutcome::UNPROTECTED_CGROUP.to_string(),
        },
        HolderProtection::Unknown => HandoffOutcome::Unconfirmed {
            holder_pid,
            reason: "the holder's protection could not be observed".to_string(),
        },
    }
}

/// The exit code handed to the `on_exit` hook.
///
/// A close the RUNNER started (tab close, remote close, `close_all` at
/// shutdown) kills the child — SIGTERM on unix, `taskkill /F` on Windows — so
/// the child's non-zero status reports the kill, not an agent stopping short.
/// Such an exit is reported as `None` ("no observed agent exit code"), which the
/// operator-touch `session_exit` trigger ignores, so an ordinary close never
/// inflates that metric. The pane's own recorded exit code is unaffected.
fn on_exit_hook_code(code: Option<i32>, runner_initiated: bool) -> Option<i32> {
    if runner_initiated {
        None
    } else {
        code
    }
}

/// Default per-thread join cap on the interactive close path.
const JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Default cap on the pane-tree kill. On Windows that is an in-process walk
/// (`qontinui_runner_win32::process_tree`), not a `taskkill` subprocess; the
/// constant's name predates that change.
const TASKKILL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Floor under the kill cap. Every other step may be squeezed to nothing
/// by an exhausted shutdown budget; the kill may not, because skipping it leaks
/// a process tree that outlives the runner.
pub(crate) const KILL_FLOOR: std::time::Duration = std::time::Duration::from_millis(500);

/// Cap on each bounded lock acquisition inside
/// [`TerminalSession::close_with_deadline`] **when a shutdown deadline is in
/// force**.
///
/// Both locks are uncontended in the overwhelmingly common case, so this is a
/// ceiling on the pathological case (a holder blocked on a full PTY), not a
/// cost paid normally. Well under `JOIN_TIMEOUT`: failing to flush stdin or to
/// swap the master handle costs nothing after the process exits, whereas
/// waiting on it costs the whole shutdown budget.
const LOCK_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// The same cap for the **interactive** single-pane close (`deadline: None`).
///
/// Deliberately far more generous. There is no competing work and no budget to
/// protect there, so the shutdown ceiling would be a behaviour cliff: a
/// contended writer lock would silently skip the stdin EOF flush on a path
/// that previously always did it. This is still a ceiling rather than the
/// unbounded `lock()` it replaces — a user closing one pane must not be able
/// to hang the caller — just one sized for "wait for a slow holder", not for
/// "the process is about to exit anyway".
const INTERACTIVE_LOCK_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long [`TerminalSession::close_with_deadline`] may spend acquiring one of
/// its two internal locks. See the two constants above for why the interactive
/// path gets a different number.
fn lock_acquire_budget(deadline: Option<std::time::Instant>) -> std::time::Duration {
    match deadline {
        Some(_) => clamp_to_deadline(LOCK_ACQUIRE_TIMEOUT, deadline),
        None => INTERACTIVE_LOCK_ACQUIRE_TIMEOUT,
    }
}

/// `min(default, time left before `deadline`)`, or just `default` when there is
/// no deadline. Saturates at zero, never wraps.
fn clamp_to_deadline(
    default: std::time::Duration,
    deadline: Option<std::time::Instant>,
) -> std::time::Duration {
    match deadline {
        Some(d) => std::cmp::min(
            default,
            d.saturating_duration_since(std::time::Instant::now()),
        ),
        None => default,
    }
}

/// Join a thread with a timeout, logging a warning if it doesn't finish in time.
fn join_with_timeout(
    handle: thread::JoinHandle<()>,
    name: &str,
    terminal_id: &str,
    timeout: std::time::Duration,
) {
    // A zero budget means "the shutdown deadline is spent" — there is no time
    // to wait, so spawning a helper thread whose only job is to be waited on
    // for zero seconds is pure cost: two throwaway threads per terminal, at
    // `O(terminals)`, on the squeezed path. Detach immediately instead. The
    // PTY child is already dead by this point (the floored `taskkill` above
    // always runs); what is skipped is only the join.
    if timeout.is_zero() {
        debug!(
            terminal_id = %terminal_id,
            thread = %name,
            "Shutdown budget spent — detaching thread without joining"
        );
        return;
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let thread_name = name.to_string();
    let tid = terminal_id.to_string();

    // Spawn a helper thread that joins and signals completion
    let _ = thread::Builder::new()
        .name(format!("join-{}-{}", thread_name, tid))
        .spawn(move || {
            let _ = handle.join();
            let _ = tx.send(());
        });

    if rx.recv_timeout(timeout).is_err() {
        warn!(
            terminal_id = %terminal_id,
            thread = %name,
            "Thread did not finish within its {:?} timeout — detaching",
            timeout
        );
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        // One that was never opened: `close` waits for the waiter.
        drop(self.take_unannounced());
        if self.is_alive.load(Ordering::Relaxed) {
            self.close();
        }
        if let Some(nonce) = self.permission_request_nonce.get() {
            crate::session::permission_accept::forget_terminal_grant(&self.id, nonce);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_runner_initiated_close_hands_the_hook_no_exit_code() {
        // The kill's SIGTERM / taskkill status must never read as an agent's
        // non-zero exit (operator-touch `session_exit` inflation).
        assert_eq!(on_exit_hook_code(Some(1), true), None);
        assert_eq!(on_exit_hook_code(Some(0), true), None);
        assert_eq!(on_exit_hook_code(Some(1), false), Some(1));
        assert_eq!(on_exit_hook_code(Some(0), false), Some(0));
        assert_eq!(on_exit_hook_code(None, false), None);
    }

    /// The close-intent slot round-trips every value. (That a NATURAL exit —
    /// no intent stored — is not read as runner-initiated is proven through the
    /// waiter itself, in
    /// `the_waiter_skips_every_exit_effect_on_a_handoff_and_runs_them_otherwise`.)
    #[test]
    fn the_close_intent_slot_round_trips_every_value() {
        let intent = AtomicU8::new(CloseIntent::None as u8);
        assert_eq!(CloseIntent::load(&intent), CloseIntent::None);
        CloseIntent::RunnerKill.store(&intent);
        assert_eq!(CloseIntent::load(&intent), CloseIntent::RunnerKill);
        CloseIntent::Handoff.store(&intent);
        assert_eq!(CloseIntent::load(&intent), CloseIntent::Handoff);
    }

    /// A pane that records the close intent at the moment it was killed.
    struct AliveAtKillPaneIo {
        intent: Arc<AtomicU8>,
        alive_at_kill: Mutex<Option<CloseIntent>>,
    }

    impl crate::terminal::pane_io::PaneIo for AliveAtKillPaneIo {
        fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
            Ok(Box::new(std::io::empty()))
        }
        fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
            Ok(Box::new(std::io::sink()))
        }
        fn resize(&self, _cols: u16, _rows: u16) -> Result<(), String> {
            Ok(())
        }
        fn wait(&self) -> Result<i32, String> {
            Ok(1)
        }
        fn kill(&self, _budget: Duration) -> Result<(), String> {
            *self.alive_at_kill.lock().unwrap() = Some(CloseIntent::load(&self.intent));
            Ok(())
        }
        fn set_paused(&self, _paused: bool) -> Result<(), String> {
            Ok(())
        }
        fn pid(&self) -> Option<u32> {
            None
        }
        fn credential_scrub(&self) -> crate::terminal::pane_io::CredentialScrub {
            crate::terminal::pane_io::CredentialScrub::NoChildEnv
        }
        fn release(&self, _budget: Duration) -> Result<(), String> {
            Ok(())
        }
    }

    /// The load-bearing ordering: both runner close paths record the
    /// RunnerKill intent BEFORE killing the child, so the waiter that wakes on
    /// the kill sees a runner-initiated exit and hands the hook `None`.
    #[test]
    fn both_runner_close_paths_record_the_kill_intent_before_the_kill() {
        for kill_only in [false, true] {
            let mut session = make_test_session(Arc::new(Mutex::new(Vec::new())));
            session.is_alive.store(true, Ordering::SeqCst);
            let io = Arc::new(AliveAtKillPaneIo {
                intent: session.close_intent.clone(),
                alive_at_kill: Mutex::new(None),
            });
            let pane: Arc<dyn crate::terminal::pane_io::PaneIo> = io.clone();
            session.io = pane;
            if kill_only {
                session.close_kill_only();
            } else {
                session.close();
            }
            assert_eq!(
                *io.alive_at_kill.lock().unwrap(),
                Some(CloseIntent::RunnerKill),
                "kill_only={kill_only}: the kill intent must be recorded before the kill"
            );
            assert_eq!(on_exit_hook_code(Some(1), true), None);
        }
    }

    // =======================================================================
    // PTY spawn seam — production call-site coverage for the credential scrub
    // (plan 2026-08-07-runner-context-visibility-and-session-env-secret-hygiene)
    //
    // These test `TerminalSession::finalize_child_env`, which IS the production
    // env tail of `TerminalSession::spawn` — not a re-implementation of it. If
    // the `scrub_credential_env_pty` call is deleted from that function, these
    // fail.
    // =======================================================================

    /// The seam must remove a credential value that is already present in the
    /// child's env map — the production case, where `CommandBuilder::new` seeds
    /// the map from the process env (and, on Windows, from a fresh HKLM/HKCU
    /// `Environment` read).
    #[test]
    fn pty_finalize_child_env_scrubs_credential_values() {
        // The scrub applies the LIVE model-gateway plan, which reads the
        // runner config dir. A sibling test's `IsolatedAmbient` rewrites the
        // process env (on Windows, `USERPROFILE` too, which can make the
        // platform config dir unresolvable mid-test); an unresolvable dir is
        // an unresolved gateway that pins `CLAUDE_CONFIG_DIR` away. Hold the
        // fixture so this test reads a known, gateway-free config dir.
        let _amb = crate::test_env::isolated_ambient();
        let mut cmd = CommandBuilder::new("dummy");
        for name in crate::terminal::CREDENTIAL_VALUE_ENV_VARS {
            cmd.env(name, "hunter2");
        }

        TerminalSession::finalize_child_env(&mut cmd, Some("/tmp/claude-config"), false);

        crate::terminal::assert_credentials_scrubbed_pty(
            &cmd,
            "TerminalSession::finalize_child_env",
        );
        assert_eq!(
            cmd.get_env("CLAUDE_CONFIG_DIR").and_then(|v| v.to_str()),
            Some("/tmp/claude-config"),
            "the resolved account pin must still be applied"
        );
    }

    /// Plan 2026-11-08-plan-stamp-and-pr-body-publish-doors-trust-a-corrupted-input-file
    /// Phase 3: a Windows PTY child gets `PYTHONUTF8=1` unless it already has a
    /// value, and a non-Windows child is left alone.
    #[test]
    fn python_utf8_default_sets_on_windows_when_unset() {
        let mut cmd = CommandBuilder::new("dummy");
        cmd.env_remove(PYTHONUTF8_ENV);
        TerminalSession::apply_python_utf8_default(&mut cmd, true);
        assert_eq!(
            cmd.get_env(PYTHONUTF8_ENV).and_then(|v| v.to_str()),
            Some("1"),
            "a Windows session must run Python in UTF-8 mode"
        );
    }

    #[test]
    fn python_utf8_default_keeps_an_operator_override() {
        let mut cmd = CommandBuilder::new("dummy");
        cmd.env(PYTHONUTF8_ENV, "0");
        TerminalSession::apply_python_utf8_default(&mut cmd, true);
        assert_eq!(
            cmd.get_env(PYTHONUTF8_ENV).and_then(|v| v.to_str()),
            Some("0"),
            "an inherited PYTHONUTF8 must win"
        );
    }

    #[test]
    fn python_utf8_default_is_windows_only() {
        let mut cmd = CommandBuilder::new("dummy");
        cmd.env_remove(PYTHONUTF8_ENV);
        TerminalSession::apply_python_utf8_default(&mut cmd, false);
        assert!(
            cmd.get_env(PYTHONUTF8_ENV).is_none(),
            "a non-Windows session must not gain PYTHONUTF8"
        );
    }

    /// The seam itself carries the default on this host's platform, so dropping
    /// the call from `apply_base_child_env` reddens a test (on Windows CI).
    #[test]
    fn pty_apply_base_child_env_applies_python_utf8_default_per_platform() {
        let mut cmd = CommandBuilder::new("dummy");
        cmd.env_remove(PYTHONUTF8_ENV);
        TerminalSession::apply_base_child_env(&mut cmd);
        let got = cmd.get_env(PYTHONUTF8_ENV).and_then(|v| v.to_str());
        if cfg!(windows) {
            assert_eq!(got, Some("1"));
        } else {
            assert_eq!(got, None);
        }
    }

    /// A runner launched from inside tmux must not hand its pane to a PTY
    /// child: Claude Code's agent teams would split the operator's window
    /// (Phase 2 probe Q4). Both variables go, whatever the child is.
    #[test]
    fn pty_finalize_child_env_strips_the_runners_tmux_pane() {
        let mut cmd = CommandBuilder::new("dummy");
        cmd.env("TMUX", "/tmp/tmux-1000/default,1234,0");
        cmd.env("TMUX_PANE", "%3");
        cmd.env("TERM_PROGRAM", "tmux");

        TerminalSession::finalize_child_env(&mut cmd, None, false);

        assert_eq!(cmd.get_env("TMUX"), None);
        assert_eq!(cmd.get_env("TMUX_PANE"), None);
        assert!(
            cmd.get_env("TERM_PROGRAM").is_some(),
            "only the pane-addressing variables are stripped"
        );
    }

    /// The non-interactive git credential posture, asserted from the ONE shared
    /// list so this seam cannot drift from the other seven. Removing the
    /// `apply_non_interactive_git_env_*` call from the production function
    /// reddens this test.
    #[test]
    fn pty_apply_base_child_env_applies_non_interactive_git_posture() {
        let mut cmd = CommandBuilder::new("dummy");
        // An inherited askpass the seam must REPLACE, not pass through — the
        // shape of coord finding 0056361d (VS Code hands the runner a
        // GIT_ASKPASS and the runner used to forward it verbatim).
        cmd.env("GIT_ASKPASS", "/some/gui/askpass");

        TerminalSession::apply_base_child_env(&mut cmd);

        crate::credential_helper::assert_non_interactive_git_posture_pty(
            &cmd,
            "TerminalSession::apply_base_child_env",
        );
    }

    /// The ordering contract: the scrub runs AFTER the caller's `extra_env`
    /// loop, so a caller that re-supplies a credential name cannot defeat it.
    /// Simulated here by seeding the value the way `extra_env` would, then
    /// running the same tail `spawn` runs.
    #[test]
    fn pty_finalize_child_env_scrub_beats_a_caller_supplied_credential() {
        // The scrub applies the LIVE model-gateway plan, which reads the
        // runner config dir. A sibling test's `IsolatedAmbient` rewrites the
        // process env (on Windows, `USERPROFILE` too, which can make the
        // platform config dir unresolvable mid-test); an unresolvable dir is
        // an unresolved gateway that pins `CLAUDE_CONFIG_DIR` away. Hold the
        // fixture so this test reads a known, gateway-free config dir.
        let _amb = crate::test_env::isolated_ambient();
        let mut cmd = CommandBuilder::new("dummy");
        // As if `extra_env` had carried both a legitimate pin and a credential.
        cmd.env("CLAUDE_CONFIG_DIR", "/caller/pinned");
        for name in crate::terminal::CREDENTIAL_VALUE_ENV_VARS {
            cmd.env(name, "hunter2");
        }

        TerminalSession::finalize_child_env(&mut cmd, Some("/resolved/dir"), true);

        crate::terminal::assert_credentials_scrubbed_pty(
            &cmd,
            "TerminalSession::finalize_child_env (caller-pinned)",
        );
        assert_eq!(
            cmd.get_env("CLAUDE_CONFIG_DIR").and_then(|v| v.to_str()),
            Some("/caller/pinned"),
            "a caller pin must not be clobbered by the resolved dir"
        );
    }

    /// The one pin reader `spawn` and `TerminalManager::create` share: a
    /// `CLAUDE_CONFIG_DIR` entry is the pin, an empty one is no pin, and the
    /// key is exact.
    /// A direct exec never inherits the RUNNER's delivered-policy marker (a
    /// runner started inside a runner session holds its parent's), yet a
    /// caller's `extra_env` pair still lands; a shell pane is left for its own
    /// composed-file logic.
    #[test]
    fn direct_exec_drops_an_inherited_policy_marker_unless_the_caller_sets_it() {
        use crate::session::spawn_prompt::{
            POLICY_DELIVERED_FILE_ENV, POLICY_DELIVERED_SHA_ENV, RUNNER_CONTEXT_FILE_ENV,
        };
        let seeded = || {
            let mut cmd = TerminalSession::build_command_from(Some(vec!["claude".to_string()]));
            cmd.env(POLICY_DELIVERED_SHA_ENV, "ab".repeat(32));
            cmd.env(POLICY_DELIVERED_FILE_ENV, "/parent/spawn-1.md");
            cmd.env(RUNNER_CONTEXT_FILE_ENV, "/parent/spawn-1.md");
            cmd
        };
        let get = |cmd: &CommandBuilder, k: &str| {
            cmd.get_env(k).map(|v| v.to_string_lossy().into_owned())
        };

        let mut cmd = seeded();
        TerminalSession::scrub_inherited_policy_marker(&mut cmd, false);
        assert_eq!(get(&cmd, POLICY_DELIVERED_SHA_ENV), None);
        assert_eq!(get(&cmd, POLICY_DELIVERED_FILE_ENV), None);
        assert_eq!(get(&cmd, RUNNER_CONTEXT_FILE_ENV), None);

        // The caller's own pair (applied after, as `extra_env` is) wins.
        let mut cmd = seeded();
        TerminalSession::scrub_inherited_policy_marker(&mut cmd, false);
        cmd.env(POLICY_DELIVERED_SHA_ENV, "cd".repeat(32));
        cmd.env(POLICY_DELIVERED_FILE_ENV, "/child/spawn-2.md");
        assert_eq!(get(&cmd, POLICY_DELIVERED_SHA_ENV), Some("cd".repeat(32)));
        assert_eq!(
            get(&cmd, POLICY_DELIVERED_FILE_ENV).as_deref(),
            Some("/child/spawn-2.md")
        );

        // A shell pane: untouched here.
        let mut cmd = seeded();
        TerminalSession::scrub_inherited_policy_marker(&mut cmd, true);
        assert_eq!(get(&cmd, POLICY_DELIVERED_SHA_ENV), Some("ab".repeat(32)));
    }

    #[test]
    fn caller_pinned_config_dir_reads_exactly_the_pin() {
        let e = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert_eq!(TerminalSession::caller_pinned_config_dir(None), None);
        assert_eq!(
            TerminalSession::caller_pinned_config_dir(Some(&e(&[]))),
            None
        );
        assert_eq!(
            TerminalSession::caller_pinned_config_dir(Some(&e(&[(
                "QONTINUI_SESSION_WORKTREES",
                "x"
            )]))),
            None,
            "an unrelated var is not a pin"
        );
        assert_eq!(
            TerminalSession::caller_pinned_config_dir(Some(&e(&[("CLAUDE_CONFIG_DIR", "  ")]))),
            None,
            "an empty pin is no pin"
        );
        assert_eq!(
            TerminalSession::caller_pinned_config_dir(Some(&e(&[
                ("QONTINUI_SESSION_WORKTREES", "x"),
                ("CLAUDE_CONFIG_DIR", "C:/claude/.claude-sales"),
            ]))),
            Some("C:/claude/.claude-sales")
        );
    }

    /// The PATH CONTRACT, asserted against the shape
    /// `install-claude-accounts.sh` generates. If these two ever disagree, a
    /// runner-spawned session and a shell-launched one for the SAME account
    /// land in two different trees, and every census downstream has to reason
    /// about a population that need not exist.
    #[cfg(unix)]
    #[test]
    fn pty_session_temp_root_matches_the_installer_shape() {
        // `<home>/.qontinui` is the seam's half of the shape; injected through
        // its pure twin so the literal expected below stays end to end.
        let qdir =
            qontinui_runner_lib::ambient::qontinui_dir_from(None, Some("/home/someone".into()))
                .expect("a home yields a ~/.qontinui");
        assert_eq!(
            TerminalSession::session_temp_root_for(&qdir, None, "/home/someone/.claude-sales"),
            Some(std::path::PathBuf::from(
                "/home/someone/.qontinui/scratch/.claude-sales"
            )),
            "must be <home>/.qontinui/scratch/<account>, byte-identical to \
             install-claude-accounts.sh's TMP_ROOT=\"$GEN_DIR/scratch\""
        );
        // The DEFAULT account is a real account here, not an absent one.
        assert_eq!(
            TerminalSession::session_temp_root_for(&qdir, None, "/home/someone/.claude"),
            Some(std::path::PathBuf::from(
                "/home/someone/.qontinui/scratch/.claude"
            ))
        );
    }

    /// `QONTINUI_SCRATCH_ROOT` replaces `<~/.qontinui>/scratch` whole and keeps
    /// the `<root>/<account>` shape; a relative value is ignored, never
    /// resolved against the runner's cwd. Mirrors install-claude-accounts.sh.
    #[cfg(unix)]
    #[test]
    fn pty_session_temp_root_honours_an_absolute_scratch_root_override() {
        let qdir =
            qontinui_runner_lib::ambient::qontinui_dir_from(None, Some("/home/someone".into()))
                .expect("a home yields a ~/.qontinui");
        let data = TerminalSession::scratch_root_from_env(Some("/data/qontinui/scratch"));
        assert_eq!(
            data.as_deref(),
            Some(std::path::Path::new("/data/qontinui/scratch"))
        );
        assert_eq!(
            TerminalSession::session_temp_root_for(
                &qdir,
                data.as_deref(),
                "/home/someone/.claude-sales"
            ),
            Some(std::path::PathBuf::from(
                "/data/qontinui/scratch/.claude-sales"
            )),
            "the override must replace the ~/.qontinui/scratch base and keep <account>"
        );
        for bad in [
            None,
            Some(""),
            Some("relative/scratch"),
            Some("./x"),
            Some("/data/../etc"),
        ] {
            assert_eq!(
                TerminalSession::scratch_root_from_env(bad),
                None,
                "{bad:?} is not an absolute override and must fall back to the default"
            );
        }
    }

    /// An explicit scratch root applies even with no resolvable home.
    #[cfg(unix)]
    #[test]
    fn pty_session_temp_root_override_needs_no_home() {
        let root = std::env::temp_dir().join(format!("scratch-root-nohome-{}", std::process::id()));
        let mut cmd = CommandBuilder::new("dummy");
        cmd.env("CLAUDE_CONFIG_DIR", "/anywhere/.claude-sales");
        TerminalSession::apply_session_temp_root_in(
            &mut cmd,
            None,
            Some(root.as_path()),
            Some("/anywhere/.claude-sales"),
        );
        let expected = root.join(".claude-sales");
        assert_eq!(
            cmd.get_env("TMPDIR").and_then(|v| v.to_str()),
            expected.to_str(),
            "an absolute override must set TMPDIR even when no home resolves"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Every input that must yield NO root, so the caller leaves `TMPDIR`
    /// alone. A traversal component is refused rather than normalised: a
    /// config dir ending in `..` would otherwise place the scratch root
    /// OUTSIDE `~/.qontinui/scratch`, which is the one thing this path
    /// contract exists to guarantee.
    #[cfg(unix)]
    #[test]
    fn pty_session_temp_root_refuses_an_unusable_account_name() {
        let qdir =
            qontinui_runner_lib::ambient::qontinui_dir_from(None, Some("/home/someone".into()))
                .expect("a home yields a ~/.qontinui");
        for bad in ["", "/", "..", "/some/path/..", "."] {
            assert_eq!(
                TerminalSession::session_temp_root_for(&qdir, None, bad),
                None,
                "config_dir {bad:?} must yield no scratch root"
            );
        }
    }

    /// The end-to-end behaviour at the real call site: a resolved account dir
    /// produces a TMPDIR, and the directory is actually created (an announced
    /// temp root that does not exist is worse than none).
    #[cfg(unix)]
    #[test]
    fn pty_finalize_child_env_points_tmpdir_at_the_account_scratch_root() {
        let home = std::env::temp_dir().join(format!(
            "qr-tmproot-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&home).expect("fixture home");
        let qdir = qontinui_runner_lib::ambient::qontinui_dir_from(None, Some(home.clone()))
            .expect("a home yields a ~/.qontinui");

        let mut cmd = CommandBuilder::new("dummy");
        cmd.env("CLAUDE_CONFIG_DIR", "/anywhere/.claude-sales");
        TerminalSession::apply_session_temp_root_in(
            &mut cmd,
            Some(qdir.as_path()),
            None,
            Some("/anywhere/.claude-sales"),
        );

        let expected = qdir.join("scratch").join(".claude-sales");
        assert_eq!(
            cmd.get_env("TMPDIR").and_then(|v| v.to_str()),
            expected.to_str(),
            "TMPDIR must point at the per-account scratch root"
        );
        assert!(
            expected.is_dir(),
            "the announced temp root must exist on disk, not just in the env"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    /// **The regression test for the defect that made the first draft a
    /// no-op.** `CommandBuilder` snapshots the parent environment, so an
    /// inherited `TMPDIR` is present before this function runs — and it is the
    /// WRONG value, the one being replaced. An `is_some()` guard here reads
    /// that inherited value as a deliberate pin and returns without setting
    /// anything, silently disabling the fix on every box whose runner has a
    /// `TMPDIR` at all. Re-introducing such a guard reddens this test.
    #[cfg(unix)]
    #[test]
    fn pty_session_temp_root_overrides_an_inherited_tmpdir() {
        let home = std::env::temp_dir().join(format!("qr-inherit-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("fixture home");
        let qdir = qontinui_runner_lib::ambient::qontinui_dir_from(None, Some(home.clone()))
            .expect("a home yields a ~/.qontinui");

        let mut cmd = CommandBuilder::new("dummy");
        // As an inherited environment would present it.
        cmd.env("TMPDIR", "/tmp");
        cmd.env("CLAUDE_CONFIG_DIR", "/anywhere/.claude-sales");

        TerminalSession::apply_session_temp_root_in(
            &mut cmd,
            Some(qdir.as_path()),
            None,
            Some("/anywhere/.claude-sales"),
        );

        let expected = qdir.join("scratch").join(".claude-sales");
        assert_eq!(
            cmd.get_env("TMPDIR").and_then(|v| v.to_str()),
            expected.to_str(),
            "an inherited TMPDIR must be REPLACED, not treated as a caller pin"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    /// FAIL OPEN, both arms. No resolvable account and no resolvable HOME each
    /// leave `TMPDIR` untouched rather than stopping the spawn: this is a
    /// resource optimisation, never a precondition for a session to start.
    #[cfg(unix)]
    #[test]
    fn pty_finalize_child_env_fails_open_with_no_account_and_no_home() {
        // "Unchanged", not "unset": CommandBuilder snapshots the parent env, so
        // a TMPDIR may already be present and the fail-open contract is that
        // this function does not TOUCH it — which is what a caller actually
        // depends on, and what `is_none()` would have asserted only by accident
        // on a machine that happened to have no TMPDIR.
        let mut no_account = CommandBuilder::new("dummy");
        no_account.env("TMPDIR", "/pre/existing");
        TerminalSession::apply_session_temp_root_in(
            &mut no_account,
            Some(std::path::Path::new("/home/someone/.qontinui")),
            None,
            None,
        );
        assert_eq!(
            no_account.get_env("TMPDIR").and_then(|v| v.to_str()),
            Some("/pre/existing"),
            "no account in force must leave TMPDIR untouched"
        );

        let mut no_home = CommandBuilder::new("dummy");
        no_home.env("TMPDIR", "/pre/existing");
        no_home.env("CLAUDE_CONFIG_DIR", "/anywhere/.claude-sales");
        TerminalSession::apply_session_temp_root_in(
            &mut no_home,
            None,
            None,
            Some("/x/.claude-sales"),
        );
        assert_eq!(
            no_home.get_env("TMPDIR").and_then(|v| v.to_str()),
            Some("/pre/existing"),
            "an unresolvable ~/.qontinui must leave TMPDIR untouched"
        );
    }

    /// In-memory `Write` whose bytes can be inspected after the writes.
    /// Backed by an `Arc<Mutex<Vec<u8>>>` so the test can read it after
    /// the `TerminalSession` fakery has consumed the writer.
    struct CapturingWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for CapturingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut g = self.0.lock().unwrap();
            g.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// [`make_test_session`], marked alive so a paste reaches its writer.
    pub(crate) fn make_live_test_session(buf: Arc<Mutex<Vec<u8>>>) -> TerminalSession {
        let session = make_test_session(buf);
        session.is_alive.store(true, Ordering::SeqCst);
        session
    }

    /// Construct a minimum-viable `TerminalSession` whose `writer` field
    /// is a `CapturingWriter` and whose other fields are inert. The
    /// reader/waiter threads are NOT spawned — `submit_prompt` only
    /// touches `self.writer`, so this is enough.
    pub(crate) fn make_test_session(buf: Arc<Mutex<Vec<u8>>>) -> TerminalSession {
        let writer: Box<dyn Write + Send> = Box::new(CapturingWriter(buf));
        let (output_tx, _) = broadcast::channel::<String>(1);
        TerminalSession {
            id: "test".to_string(),
            title: "test".to_string(),
            activity_title: Arc::new(Mutex::new(None)),
            working_dir: ".".to_string(),
            page_id: Arc::new(Mutex::new("default".to_string())),
            writer: Arc::new(Mutex::new(writer)),
            typed: TypedInput::new("test"),
            io: Arc::new(crate::terminal::pane_io::InertPaneIo),
            wire_flow: Arc::new(WireFlow::new(Arc::new(
                crate::terminal::pane_io::InertPaneIo,
            ))),
            child_pid: None,
            cols: AtomicU16::new(80),
            rows: AtomicU16::new(24),
            // Mark the session as already-dead so Drop doesn't try to
            // join nonexistent reader/waiter threads.
            is_alive: Arc::new(AtomicBool::new(false)),
            close_intent: Arc::new(AtomicU8::new(CloseIntent::None as u8)),
            protection_probe: |_| crate::session::tracking_health::HolderProtection::Protected,
            exit_code: Arc::new(Mutex::new(None)),
            exit_snapshot: Arc::new(Mutex::new(None)),
            reader_join: Mutex::new(None),
            waiter_join: Mutex::new(None),
            unannounced: Mutex::new(None),
            bytes_sent: Arc::new(AtomicU64::new(0)),
            bytes_acked: Arc::new(AtomicU64::new(0)),
            parsed_through: AtomicU64::new(0),
            emission_skipped: Arc::new(AtomicBool::new(false)),
            visibility: Arc::new(VisibilityState::new()),
            background_hold: Arc::new(Mutex::new(BackgroundHold::new(Instant::now()))),
            background_flush_interval: crate::terminal::visibility::BACKGROUND_FLUSH_INTERVAL,
            unwatched_flush_interval: None,
            activity_digest: Arc::new(Mutex::new(ActivityDigestState::new(Instant::now()))),
            scrollback_buffer: Arc::new(Mutex::new(VecDeque::new())),
            total_bytes_produced: Arc::new(AtomicU64::new(0)),
            grid_generation: Arc::new(AtomicU64::new(0)),
            created_at: 0,
            output_tx,
            grid: Arc::new(Mutex::new(Grid::new(80, 24))),
            coord_session_id: Arc::new(Mutex::new(None)),
            coord_bound_seq: AtomicU64::new(0),
            coord_bound_at_ms: std::sync::atomic::AtomicI64::new(0),
            spawn_name: std::sync::OnceLock::new(),
            permission_request_hook: std::sync::OnceLock::new(),
            holder_state: std::sync::OnceLock::new(),
            permission_request_nonce: std::sync::OnceLock::new(),
            agent_status_last: Arc::new(Mutex::new(None)),
            session_start_report: Arc::new(Mutex::new(None)),
            grid_idle_tracker: Mutex::new(qontinui_runner_lib::wind_down::GridIdleTracker::new()),
            screen_quiet_tracker: Mutex::new(
                qontinui_runner_lib::wind_down::ScreenQuietTracker::new(),
            ),
            on_exit: Arc::new(Mutex::new(None)),
            isolated_edit_ctx: Arc::new(Mutex::new(None)),
            // No real Tauri app in unit fixtures — the input-line warn
            // hook no-ops when this is `None`.
            app_handle: None,
            input_line_buf: Arc::new(Mutex::new(String::new())),
            last_input: Mutex::new(PtyInputSlots::default()),
            operator_input: Default::default(),
            persons_use: Default::default(),
            last_input_wall_ms: std::sync::atomic::AtomicI64::new(0),
            pinned_session_id: "test-pinned-session".to_string(),
        }
    }

    /// [`make_test_session`] under `id`, so `info().id` matches the key a
    /// test holds it under in a [`super::super::TerminalManager`], as a real
    /// spawn's does.
    pub(crate) fn make_test_session_with_id(id: &str) -> TerminalSession {
        let mut session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.id = id.to_string();
        session
    }

    /// A `TerminalSession` fixture that reads as ALIVE for the duration of a
    /// test, and is restored to dead before it drops.
    ///
    /// `make_test_session` deliberately builds a DEAD fixture so `Drop` skips
    /// `close()` on a session with no real reader/waiter threads. But both
    /// [`TerminalSession::write`] and [`TerminalSession::submit_prompt`] now
    /// refuse a dead pty, so every test that exercises a WRITE path needs the
    /// fixture live. This guard flips the flag and restores it on drop --
    /// including on an assertion panic, which a manual restore at the end of
    /// the test body would skip.
    struct LiveTestSession(TerminalSession);

    impl LiveTestSession {
        fn new(buf: Arc<Mutex<Vec<u8>>>) -> Self {
            let session = make_test_session(buf);
            session.is_alive.store(true, Ordering::Relaxed);
            Self(session)
        }
    }

    impl std::ops::Deref for LiveTestSession {
        type Target = TerminalSession;
        fn deref(&self) -> &TerminalSession {
            &self.0
        }
    }

    impl Drop for LiveTestSession {
        fn drop(&mut self) {
            // Runs BEFORE the inner session's own `Drop`, which then sees a
            // dead session and skips `close()` -- exactly as the fixture
            // intends.
            self.0.is_alive.store(false, Ordering::Relaxed);
        }
    }

    // ---- graceful_exit: never kill a live claude (plan 2026-09-13, D5) ----

    /// A pane whose only observable effect is how many times it was killed.
    #[derive(Default)]
    struct KillCountingPaneIo(std::sync::atomic::AtomicUsize);

    impl KillCountingPaneIo {
        fn kills(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl crate::terminal::pane_io::PaneIo for KillCountingPaneIo {
        fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
            Ok(Box::new(std::io::empty()))
        }
        fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
            Ok(Box::new(std::io::sink()))
        }
        fn resize(&self, _cols: u16, _rows: u16) -> Result<(), String> {
            Ok(())
        }
        fn wait(&self) -> Result<i32, String> {
            Ok(0)
        }
        fn kill(&self, _budget: Duration) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn set_paused(&self, _paused: bool) -> Result<(), String> {
            Ok(())
        }
        fn pid(&self) -> Option<u32> {
            None
        }
        fn credential_scrub(&self) -> crate::terminal::pane_io::CredentialScrub {
            crate::terminal::pane_io::CredentialScrub::NoChildEnv
        }
        fn release(&self, _budget: Duration) -> Result<(), String> {
            Ok(())
        }
    }

    /// A pane that records the order of `kill` and `release`.
    #[derive(Default)]
    struct TeardownRecordingPaneIo(Mutex<Vec<&'static str>>);

    impl crate::terminal::pane_io::PaneIo for TeardownRecordingPaneIo {
        fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
            Ok(Box::new(std::io::empty()))
        }
        fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
            Ok(Box::new(std::io::sink()))
        }
        fn resize(&self, _cols: u16, _rows: u16) -> Result<(), String> {
            Ok(())
        }
        fn wait(&self) -> Result<i32, String> {
            Ok(0)
        }
        fn kill(&self, _budget: Duration) -> Result<(), String> {
            self.0.lock().unwrap().push("kill");
            Ok(())
        }
        fn set_paused(&self, _paused: bool) -> Result<(), String> {
            Ok(())
        }
        fn pid(&self) -> Option<u32> {
            None
        }
        fn credential_scrub(&self) -> crate::terminal::pane_io::CredentialScrub {
            crate::terminal::pane_io::CredentialScrub::NoChildEnv
        }
        fn release(&self, _budget: Duration) -> Result<(), String> {
            self.0.lock().unwrap().push("release");
            Ok(())
        }
    }

    /// pty_holder review follow-up L2: a spawn that fails after its reader
    /// thread started ends the pane — kill, then release (which ends the
    /// reader's stream) — and returns the failure as the spawn's error, rather
    /// than leaving the child running behind a pane nothing will ever drop.
    #[test]
    fn abandoned_pane_is_killed_then_released() {
        let io = TeardownRecordingPaneIo::default();
        let id: TerminalId = "t-abandon".into();
        let err = abandon_pane(&io, &id, "Failed to spawn waiter thread: boom".into());
        assert_eq!(err, "Failed to spawn waiter thread: boom");
        assert_eq!(*io.0.lock().unwrap(), vec!["kill", "release"]);
    }

    /// A writer that records what was typed and, like a TUI input line, echoes
    /// it onto the grid.
    struct EchoingWriter {
        grid: Arc<Mutex<Grid>>,
        typed: Arc<Mutex<Vec<u8>>>,
        echo: bool,
    }

    impl Write for EchoingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.typed.lock().unwrap().extend_from_slice(buf);
            if self.echo {
                let mut parser = vte::Parser::new();
                self.grid.lock().unwrap().feed(&mut parser, buf);
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct PromptPane {
        session: Arc<TerminalSession>,
        io: Arc<KillCountingPaneIo>,
        typed: Arc<Mutex<Vec<u8>>>,
    }

    impl Drop for PromptPane {
        fn drop(&mut self) {
            // Let the fixture drop without its Drop-time close.
            self.session.is_alive.store(false, Ordering::Relaxed);
        }
    }

    /// The parts of a LIVE pane showing `screen` (bytes fed to its grid), whose
    /// writer echoes onto the grid when `echo`, whose pane counts kills, and
    /// whose process probe is rooted at `root_pid`. Returned bare, so each
    /// fixture wrapper owns the one `Drop` that marks the session dead again.
    fn live_prompt_parts(
        screen: &str,
        echo: bool,
        root_pid: Option<u32>,
    ) -> (
        TerminalSession,
        Arc<KillCountingPaneIo>,
        Arc<Mutex<Vec<u8>>>,
    ) {
        let io = Arc::new(KillCountingPaneIo::default());
        let typed = Arc::new(Mutex::new(Vec::new()));
        let mut session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        let pane: Arc<dyn crate::terminal::pane_io::PaneIo> = io.clone();
        session.io = pane;
        session.child_pid = root_pid;
        {
            let mut parser = vte::Parser::new();
            session
                .grid
                .lock()
                .unwrap()
                .feed(&mut parser, screen.as_bytes());
        }
        let writer: Box<dyn Write + Send> = Box::new(EchoingWriter {
            grid: session.grid.clone(),
            typed: typed.clone(),
            echo,
        });
        session.writer = Arc::new(Mutex::new(writer));
        session.is_alive.store(true, Ordering::Relaxed);
        (session, io, typed)
    }

    /// A LIVE pane showing `screen` (bytes fed to its grid), whose writer
    /// echoes onto the grid when `echo`, and whose pane counts kills.
    fn prompt_pane(screen: &str, echo: bool) -> PromptPane {
        let (session, io, typed) = live_prompt_parts(screen, echo, None);
        PromptPane {
            session: Arc::new(session),
            io,
            typed,
        }
    }

    /// A LIVE, PTY-less pane at an empty prompt that echoes whatever is typed
    /// into it, and whose process probe reads a SCRIPTED subtree:
    ///
    /// * [`live_claude_pane`] — ONE live `claude` with ZERO children. This is
    ///   the pane every caller of the graceful-exit primitive must be refused
    ///   on when it presents no `CloseAuthority` (plan
    ///   `2026-10-28-one-session-lifecycle-authority`, Phase 14). Given an
    ///   authority, the primitive WOULD type `/exit` here. That is what makes a
    ///   refusal observable: nothing typed, nothing killed.
    /// * [`bare_shell_pane`] — no `claude` at all, which every caller must still
    ///   be able to handle exactly as before.
    /// * [`npm_claude_pane`] — a shell running ONE `node` process that a Claude
    ///   Code registry record names: an npm-installed `claude` (plan Phase 15 /
    ///   R0c-2). Its image alone reads as a bare shell; the registry witness
    ///   is what makes every caller see it as the live `claude` it is.
    /// * [`live_claude_pane_with_child`] — ONE live `claude` with one direct
    ///   child, and no session record: it may be at work.
    /// * [`idle_claude_pane_with_child`] — the same, called idle by its
    ///   session record.
    ///
    /// Unlike the first two, the last three run the PRODUCTION derivation
    /// (registry read included) over a scripted table.
    ///
    /// The probe is the production `probe_claude_under`, answering from the
    /// scripted table (`graceful_exit::fake_process_table`) under a root pid no
    /// real process can hold. A test can therefore enter through a CALLER of
    /// `TerminalManager::graceful_exit` with no OS process behind the pane.
    pub(crate) struct ScriptedPane {
        pub(crate) session: Arc<TerminalSession>,
        /// The scripted `claude` pids, top-level first (empty: a bare shell).
        pub(crate) claude_pids: Vec<u32>,
        io: Arc<KillCountingPaneIo>,
        typed: Arc<Mutex<Vec<u8>>>,
        _scripted: crate::terminal::graceful_exit::fake_process_table::FakePane,
        /// The Claude Code config dir a scripted TABLE's registry is read from.
        _registry: Option<tempfile::TempDir>,
    }

    impl ScriptedPane {
        /// Every byte written into the pane, in order.
        pub(crate) fn typed(&self) -> Vec<u8> {
            self.typed.lock().unwrap().clone()
        }

        /// How many times the pane's process was killed.
        pub(crate) fn kills(&self) -> usize {
            self.io.kills()
        }

        /// The scripted `claude` exits, as it does once a typed `/exit` is
        /// honoured: every later probe of the pane finds none.
        pub(crate) fn claude_leaves(&self) {
            self._scripted.claude_leaves();
        }
    }

    impl Drop for ScriptedPane {
        fn drop(&mut self) {
            // Let the fixture drop without its Drop-time close.
            self.session.is_alive.store(false, Ordering::Relaxed);
        }
    }

    fn scripted_pane(
        subtree_claude: Vec<crate::terminal::graceful_exit::ProcIdentity>,
    ) -> ScriptedPane {
        let claude_pids = subtree_claude.iter().map(|id| id.pid).collect();
        let scripted = crate::terminal::graceful_exit::fake_process_table::register(
            crate::terminal::graceful_exit::PaneProcesses {
                subtree_claude,
                provider: Some("claude".to_string()),
                top_level_children: 0,
                tracked_alive: Vec::new(),
                root: crate::terminal::graceful_exit::PaneRoot::default(),
                session: None,
            },
        );
        let (session, io, typed) = live_prompt_parts(EMPTY_PROMPT, true, Some(scripted.root_pid));
        ScriptedPane {
            session: Arc::new(session),
            claude_pids,
            io,
            typed,
            _scripted: scripted,
            _registry: None,
        }
    }

    /// The `node` pid of [`npm_claude_pane`]'s npm-installed `claude`.
    pub(crate) const NPM_CLAUDE_PID: u32 = 7_001;

    /// A shell running one `node` process with ZERO children, which a Claude
    /// Code registry record (`<config-dir>/sessions/7001.json`) names as the
    /// same process — an npm-installed `claude` — see [`ScriptedPane`].
    pub(crate) fn npm_claude_pane() -> ScriptedPane {
        npm_claude_pane_as("test")
    }

    /// [`npm_claude_pane`] whose session reports `id` as its own id.
    ///
    /// `TerminalManager::list` names each pane by its SESSION's id, not by the
    /// key `insert_for_test` stored it under. Production registers a session
    /// under its own id, so the two never differ there; a test that goes
    /// through `list` (the steward roster does) needs them equal too.
    pub(crate) fn npm_claude_pane_as(id: &str) -> ScriptedPane {
        claude_pane(id, (NPM_CLAUDE_PID, "node"), true, &[])
    }

    /// A shell running one `claude` (its pid and image), and under that
    /// `claude` its `children`. `idle`: a session record names it and calls it
    /// idle. Without one nothing says what it is doing.
    fn claude_pane(
        id: &str,
        (claude, image): (u32, &str),
        idle: bool,
        children: &[(u32, &str)],
    ) -> ScriptedPane {
        let registry = tempfile::tempdir().unwrap();
        let config_dir = registry.path().join(".claude-one");
        std::fs::create_dir_all(config_dir.join("sessions")).unwrap();
        // The process began at 20 s; `startedAt` is one second later, inside
        // the +0.9 s to +78 s lag `claude_activity::START_LEAD_MS` documents
        // as measured, so the record's identity check accepts it.
        if idle {
            std::fs::write(
                config_dir.join("sessions").join(format!("{claude}.json")),
                format!(r#"{{"pid":{claude},"sessionId":"npm-session","status":"idle","startedAt":21000}}"#),
            )
            .unwrap();
        }
        let of_claude = children.iter().map(|&(pid, name)| (pid, claude, name, 30));
        let own = std::iter::once((claude, ROOT, image, 20));
        let processes: Vec<_> = own.chain(of_claude).collect();
        table_pane(id, vec![claude], registry, config_dir, &processes)
    }

    /// Stands for the pane's shell as the parent of a process in [`table_pane`].
    const ROOT: u32 = 0;

    /// A shell and `processes` (pid, parent, image, start), over a scripted table.
    fn table_pane(
        id: &str,
        claude_pids: Vec<u32>,
        registry: tempfile::TempDir,
        config_dir: std::path::PathBuf,
        processes: &[(u32, u32, &str, i64)],
    ) -> ScriptedPane {
        use crate::process_capture::process_tree::ProcessSnapshot;

        fn no_kernel(_: u32) -> Option<String> {
            None
        }
        let scripted = crate::terminal::graceful_exit::fake_process_table::register_table(|root| {
            // A live read: `Default` alone is a stale table, which the probe
            // reads as UNKNOWN.
            let mut snapshot = ProcessSnapshot {
                stale: false,
                ..ProcessSnapshot::default()
            };
            let shell = std::iter::once((root, 1, "bash", 10));
            for (pid, ppid, name, started) in shell.chain(processes.iter().copied()) {
                let ppid = if ppid == ROOT { root } else { ppid };
                snapshot.parent_map.entry(ppid).or_default().push(pid);
                snapshot.creation_times.insert(pid, started);
                snapshot.names.insert(pid, name.to_string());
            }
            crate::terminal::graceful_exit::fake_process_table::ScriptedTable {
                snapshot,
                config_dirs: vec![config_dir],
                proc_start: no_kernel,
            }
        });
        let (mut session, io, typed) =
            live_prompt_parts(EMPTY_PROMPT, true, Some(scripted.root_pid));
        session.id = id.to_string();
        ScriptedPane {
            session: Arc::new(session),
            claude_pids,
            io,
            typed,
            _scripted: scripted,
            _registry: Some(registry),
        }
    }

    /// No `claude` in the pane: a shell and, under it, the `programs`.
    pub(crate) fn shell_pane_with(programs: &[(u32, &str)]) -> ScriptedPane {
        let registry = tempfile::tempdir().unwrap();
        let config_dir = registry.path().join(".claude-one");
        let of_shell = programs.iter().map(|&(pid, name)| (pid, ROOT, name, 20));
        let processes: Vec<_> = of_shell.collect();
        table_pane("test", Vec::new(), registry, config_dir, &processes)
    }

    /// One live `claude`, ZERO children — see [`ScriptedPane`].
    pub(crate) fn live_claude_pane() -> ScriptedPane {
        scripted_pane(vec![CLAUDE_ID])
    }

    /// One live `claude` whose ONLY direct child is `child`, and no session
    /// record: refused, unless the caller vouches that its transcript has ended.
    /// See [`ScriptedPane`].
    pub(crate) fn live_claude_pane_with_child(child: u32) -> ScriptedPane {
        claude_pane("test", (CLAUDE_ID.pid, "claude"), false, &[(child, "bash")])
    }

    /// One idle `claude` whose ONLY direct child is `child` — refused for its
    /// child, unless the caller asks for an idle session. See
    /// [`ScriptedPane`].
    pub(crate) fn idle_claude_pane_with_child(child: u32) -> ScriptedPane {
        claude_pane("test", (CLAUDE_ID.pid, "claude"), true, &[(child, "bash")])
    }

    /// No `claude` in the pane: a bare shell — see [`ScriptedPane`].
    pub(crate) fn bare_shell_pane() -> ScriptedPane {
        scripted_pane(Vec::new())
    }

    const EMPTY_PROMPT: &str = "done.\r\n\u{276f} ";

    fn exit_timing() -> crate::terminal::graceful_exit::ExitTiming {
        crate::terminal::graceful_exit::ExitTiming {
            deadline: Duration::from_secs(60),
            poll: Duration::from_millis(500),
            echo_timeout: Duration::from_secs(2),
            echo_poll: Duration::from_millis(50),
        }
    }

    const CLAUDE_ID: crate::terminal::graceful_exit::ProcIdentity =
        crate::terminal::graceful_exit::ProcIdentity {
            pid: 4242,
            started_at: 1_000,
        };

    fn pane_view(
        subtree: &[crate::terminal::graceful_exit::ProcIdentity],
        alive: &[crate::terminal::graceful_exit::ProcIdentity],
    ) -> crate::terminal::graceful_exit::ClaudeProbe {
        crate::terminal::graceful_exit::ClaudeProbe::Readable(
            crate::terminal::graceful_exit::PaneProcesses {
                subtree_claude: subtree.to_vec(),
                provider: (!subtree.is_empty()).then(|| "claude".to_string()),
                top_level_children: 0,
                tracked_alive: alive.to_vec(),
                root: crate::terminal::graceful_exit::PaneRoot::default(),
                session: None,
            },
        )
    }

    /// Plan `2026-10-01-a-lost-gate-continuation-is-never-re-delivered`: the
    /// frozen snapshot is never rewritten by a later close of the dead tab, and
    /// `agent_exit_code` keeps the operator-touch semantics of
    /// `on_exit_hook_code`.
    #[test]
    fn exit_snapshot_is_frozen_and_agent_exit_code_hides_runner_kills() {
        let s = make_test_session(Arc::new(Mutex::new(Vec::new())));
        assert_eq!(s.exit_snapshot(), None, "no waiter, no exit recorded");
        let crashed = PaneExitFacts {
            code: Some(1),
            close_requested: false,
        };
        *s.exit_snapshot.lock().unwrap() = Some((crashed, std::time::Instant::now()));
        s.close();
        assert_eq!(
            s.exit_snapshot().map(|(f, _)| f),
            Some(crashed),
            "close() never rewrites the snapshot"
        );
        assert_eq!(crashed.agent_exit_code(), Some(1));
        let killed = PaneExitFacts {
            code: Some(1),
            close_requested: true,
        };
        assert_eq!(killed.agent_exit_code(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_exit_never_kills_a_claude_that_outlives_the_deadline() {
        use crate::terminal::graceful_exit::GracefulExitOutcome;

        let pane = prompt_pane(EMPTY_PROMPT, true);
        let closer = Arc::clone(&pane.session);
        let outcome = pane
            .session
            .graceful_exit_driven(
                exit_timing(),
                |_tracked| std::future::ready(pane_view(&[CLAUDE_ID], &[CLAUDE_ID])),
                move || async move {
                    closer.close_after_graceful_exit();
                    crate::terminal::graceful_exit::CloseTabResult::Closed
                },
                Some(crate::terminal::close_authority::CloseAuthority::for_test()),
            )
            .await;

        assert!(
            matches!(outcome, GracefulExitOutcome::ExitStuck { .. }),
            "{outcome:?}"
        );
        assert_eq!(pane.io.kills(), 0, "a live claude's pane was killed");
        assert!(pane.session.is_alive(), "the pane must be left running");
        assert_eq!(pane.typed.lock().unwrap().as_slice(), b"/exit\r");
    }

    /// R0a at the session seam, through the PRODUCTION probe: the real writer
    /// and grid, a pane at an empty prompt that echoes, one live `claude` with
    /// zero children, and no authority. Refused before a byte is written;
    /// nothing killed, nothing closed, the pane left live.
    #[tokio::test(start_paused = true)]
    async fn graceful_exit_without_an_authority_types_nothing_into_a_live_claude() {
        use crate::terminal::graceful_exit::GracefulExitOutcome;

        let pane = live_claude_pane();
        let closed = Arc::new(AtomicBool::new(false));
        let closed_flag = Arc::clone(&closed);
        let outcome = pane
            .session
            .graceful_exit_then(
                Duration::from_secs(60),
                move || async move {
                    closed_flag.store(true, Ordering::SeqCst);
                    crate::terminal::graceful_exit::CloseTabResult::Closed
                },
                None,
                crate::terminal::graceful_exit::ChildExemptions::none(),
            )
            .await;

        assert_eq!(
            outcome,
            GracefulExitOutcome::NoCloseAuthority {
                claude_pids: pane.claude_pids.clone()
            }
        );
        assert!(pane.typed().is_empty(), "typed into a live claude");
        assert!(!closed.load(Ordering::SeqCst), "the close was reached");
        assert_eq!(pane.kills(), 0);
        assert!(pane.session.is_alive());
    }

    /// What the child gate leaves out of an idle session is left out of the FIRST
    /// probe only. The wait that follows counts every `claude` in the pane, the
    /// session's own search helper too, or the pane would be closed while that
    /// one is still there. (The scripted processes never leave, so the run ends
    /// `ExitStuck` at the deadline, after a probe every poll interval.)
    #[tokio::test(start_paused = true)]
    async fn graceful_exit_then_leaves_a_helper_out_of_the_first_probe_only() {
        use crate::terminal::graceful_exit::{ChildExemptions, GracefulExitOutcome};

        const HELPER: u32 = 5252;
        let helpers = [(HELPER, "claude")];
        let pane = claude_pane("test", (CLAUDE_ID.pid, "claude"), true, &helpers);
        let closed = Arc::new(AtomicBool::new(false));
        let closed_flag = Arc::clone(&closed);
        let outcome = pane
            .session
            .graceful_exit_then(
                Duration::from_secs(60),
                move || async move {
                    closed_flag.store(true, Ordering::SeqCst);
                    crate::terminal::graceful_exit::CloseTabResult::Closed
                },
                Some(crate::terminal::close_authority::CloseAuthority::for_test()),
                ChildExemptions::of_an_idle_session(false),
            )
            .await;

        // Two `claude` in the pane are a refusal, so the first probe left the
        // helper out; the last one names both.
        match &outcome {
            GracefulExitOutcome::ExitStuck {
                waited_ms,
                claude_pids,
                ..
            } => {
                assert!(*waited_ms >= 60_000, "{outcome:?}");
                assert_eq!(*claude_pids, vec![CLAUDE_ID.pid, HELPER]);
            }
            other => panic!("expected ExitStuck past the child gate, got {other:?}"),
        }
        assert_eq!(pane.typed(), b"/exit\r");
        assert!(!closed.load(Ordering::SeqCst));
        assert_eq!(pane.kills(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_exit_does_not_close_while_claude_lives_outside_the_subtree() {
        use crate::terminal::graceful_exit::GracefulExitOutcome;

        let pane = prompt_pane(EMPTY_PROMPT, true);
        let probes = std::sync::atomic::AtomicUsize::new(0);
        let closer = Arc::clone(&pane.session);
        let outcome = pane
            .session
            .graceful_exit_driven(
                exit_timing(),
                |_tracked| {
                    // Gone from the pane's subtree after the first look, but
                    // still alive elsewhere in the table.
                    let first = probes.fetch_add(1, Ordering::SeqCst) == 0;
                    std::future::ready(if first {
                        pane_view(&[CLAUDE_ID], &[])
                    } else {
                        pane_view(&[], &[CLAUDE_ID])
                    })
                },
                move || async move {
                    closer.close_after_graceful_exit();
                    crate::terminal::graceful_exit::CloseTabResult::Closed
                },
                Some(crate::terminal::close_authority::CloseAuthority::for_test()),
            )
            .await;
        assert!(
            matches!(outcome, GracefulExitOutcome::ExitStuck { .. }),
            "{outcome:?}"
        );
        assert_eq!(pane.io.kills(), 0);
        assert!(pane.session.is_alive(), "the tab must not be closed");
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_exit_closes_a_bare_shell_after_two_gone_probes() {
        use crate::terminal::graceful_exit::GracefulExitOutcome;

        let pane = prompt_pane(EMPTY_PROMPT, true);
        let probes = std::sync::atomic::AtomicUsize::new(0);
        let io_for_probe = Arc::clone(&pane.io);
        let closer = Arc::clone(&pane.session);
        let outcome = pane
            .session
            .graceful_exit_driven(
                exit_timing(),
                |_tracked| {
                    assert_eq!(io_for_probe.kills(), 0, "killed before claude was gone");
                    let n = probes.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(if n < 2 {
                        pane_view(&[CLAUDE_ID], &[CLAUDE_ID])
                    } else {
                        pane_view(&[], &[])
                    })
                },
                move || async move {
                    closer.close_after_graceful_exit();
                    crate::terminal::graceful_exit::CloseTabResult::Closed
                },
                Some(crate::terminal::close_authority::CloseAuthority::for_test()),
            )
            .await;
        assert!(
            matches!(outcome, GracefulExitOutcome::Exited { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            pane.io.kills(),
            1,
            "the bare shell is closed with one ordinary kill"
        );
        assert!(!pane.session.is_alive());
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_exit_closes_an_exited_claude_root_without_a_kill() {
        use crate::terminal::graceful_exit::GracefulExitOutcome;

        // The pane's own process IS the claude: once /exit lands, the pane's
        // process exits (the waiter thread marks the session dead).
        let pane = prompt_pane(EMPTY_PROMPT, true);
        let probes = std::sync::atomic::AtomicUsize::new(0);
        let root = Arc::clone(&pane.session);
        let closer = Arc::clone(&pane.session);
        let outcome = pane
            .session
            .graceful_exit_driven(
                exit_timing(),
                |_tracked| {
                    let first = probes.fetch_add(1, Ordering::SeqCst) == 0;
                    std::future::ready(if first {
                        pane_view(&[CLAUDE_ID], &[])
                    } else {
                        root.is_alive.store(false, Ordering::Relaxed);
                        pane_view(&[], &[])
                    })
                },
                move || async move {
                    closer.close_after_graceful_exit();
                    crate::terminal::graceful_exit::CloseTabResult::Closed
                },
                Some(crate::terminal::close_authority::CloseAuthority::for_test()),
            )
            .await;
        assert!(
            matches!(outcome, GracefulExitOutcome::Exited { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            pane.io.kills(),
            0,
            "an exited pane is closed without a kill"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_exit_refuses_an_unsent_draft_and_types_nothing() {
        use crate::terminal::graceful_exit::GracefulExitOutcome;

        let pane = prompt_pane("done.\r\n\u{276f} half-typed thought", true);
        let closer = Arc::clone(&pane.session);
        let outcome = pane
            .session
            .graceful_exit_driven(
                exit_timing(),
                |_tracked| std::future::ready(pane_view(&[CLAUDE_ID], &[])),
                move || async move {
                    closer.close_after_graceful_exit();
                    crate::terminal::graceful_exit::CloseTabResult::Closed
                },
                Some(crate::terminal::close_authority::CloseAuthority::for_test()),
            )
            .await;
        assert!(
            matches!(&outcome, GracefulExitOutcome::Refused { reason, .. } if reason.contains("not at an empty prompt")),
            "{outcome:?}"
        );
        assert!(pane.typed.lock().unwrap().is_empty());
        assert_eq!(pane.io.kills(), 0);
    }

    /// Through the REAL session seam: a `/exit` that never echoes is refused,
    /// nothing is submitted, and nothing is killed or closed.
    ///
    /// This pane never echoes, so its input line never shows our text — and
    /// Ctrl-U clears the whole line, so the recovery deliberately does NOT
    /// fire here. The bytes written are exactly `/exit`: no `0x15`, and above
    /// all no `\r`.
    #[tokio::test(start_paused = true)]
    async fn graceful_exit_refuses_and_submits_nothing_when_exit_does_not_echo() {
        use crate::terminal::graceful_exit::GracefulExitOutcome;

        let pane = prompt_pane(EMPTY_PROMPT, false);
        let closer = Arc::clone(&pane.session);
        let outcome = pane
            .session
            .graceful_exit_driven(
                exit_timing(),
                |_tracked| std::future::ready(pane_view(&[CLAUDE_ID], &[])),
                move || async move {
                    closer.close_after_graceful_exit();
                    crate::terminal::graceful_exit::CloseTabResult::Closed
                },
                Some(crate::terminal::close_authority::CloseAuthority::for_test()),
            )
            .await;
        match &outcome {
            GracefulExitOutcome::Refused { reason, .. } => {
                assert!(reason.contains("did not echo"), "{reason}");
                assert!(reason.contains("LEFT AS IS"), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(pane.typed.lock().unwrap().as_slice(), b"/exit");
        assert_eq!(pane.io.kills(), 0);
        assert!(pane.session.is_alive());
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_exit_on_an_exited_pane_fails_the_write_and_closes_nothing() {
        use crate::terminal::graceful_exit::GracefulExitOutcome;

        let pane = prompt_pane(EMPTY_PROMPT, true);
        pane.session.is_alive.store(false, Ordering::Relaxed);
        let closer = Arc::clone(&pane.session);
        let outcome = pane
            .session
            .graceful_exit_driven(
                exit_timing(),
                |_tracked| std::future::ready(pane_view(&[CLAUDE_ID], &[])),
                move || async move {
                    closer.close_after_graceful_exit();
                    crate::terminal::graceful_exit::CloseTabResult::Closed
                },
                Some(crate::terminal::close_authority::CloseAuthority::for_test()),
            )
            .await;
        assert!(
            matches!(outcome, GracefulExitOutcome::WriteFailed { .. }),
            "{outcome:?}"
        );
        assert_eq!(pane.io.kills(), 0);
        assert!(pane.typed.lock().unwrap().is_empty());
    }

    #[test]
    fn observe_grid_idle_extends_only_while_the_grid_is_unchanged() {
        use qontinui_runner_lib::wind_down::GridIdle;

        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        {
            let grid = session.grid();
            let mut g = grid.lock().unwrap();
            let mut parser = vte::Parser::new();
            g.feed(&mut parser, EMPTY_PROMPT.as_bytes());
        }
        let GridIdle::Idle { since_ms: first } = session.observe_grid_idle() else {
            panic!("an idle prompt reads idle");
        };
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(
            session.observe_grid_idle(),
            GridIdle::Idle { since_ms: first }
        );
        // A grid mutation between observations restarts the window at the new
        // observation's own read time.
        session.grid_generation.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(5));
        let GridIdle::Idle {
            since_ms: restarted,
        } = session.observe_grid_idle()
        else {
            panic!("still idle");
        };
        assert!(restarted > first, "{restarted} > {first}");
    }

    /// The input floor: input written to the PTY is timestamped even when the
    /// screen ends up exactly as it was (a draft typed and deleted), while a
    /// terminal emulator's own control replies are not input.
    #[test]
    fn input_is_timestamped_but_control_responses_are_not() {
        let session = make_live_test_session(Arc::new(Mutex::new(Vec::new())));
        assert_eq!(session.last_input_at_ms(), None);
        session.write(b"\x1b[I", PtyWriteCaller::Test).unwrap();
        assert_eq!(
            session.last_input_at_ms(),
            None,
            "a focus report is not input"
        );
        let before = chrono::Utc::now().timestamp_millis();
        session.write(b"x\x7f", PtyWriteCaller::Test).unwrap();
        let at = session.last_input_at_ms().expect("a keystroke is input");
        assert!(at >= before, "{at} >= {before}");
    }

    /// The grace floor: the first observation by this process starts it, an
    /// unchanged screen keeps it, a typed character restarts it.
    #[test]
    fn observe_screen_quiet_floors_at_first_sight_and_restarts_on_change() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        let feed = |bytes: &str| {
            let grid = session.grid();
            let mut g = grid.lock().unwrap();
            g.feed(&mut vte::Parser::new(), bytes.as_bytes());
        };
        feed(EMPTY_PROMPT);
        let (_, first) = session.observe_screen_quiet();
        let first = first.expect("a healthy tracker answers");
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(session.observe_screen_quiet().1, Some(first));
        feed("x");
        std::thread::sleep(Duration::from_millis(5));
        let (_, after) = session.observe_screen_quiet();
        assert!(after.unwrap() > first);
    }

    /// A busy observation carries the clause that vetoed idle, and a
    /// completed-turn line above the prompt no longer does (plan
    /// `2026-10-23-wind-down-idle-check-mistakes-the-completed-turn-line-for-a-spinner`).
    #[test]
    fn observe_grid_idle_reports_the_busy_clause() {
        use qontinui_runner_lib::wind_down::{GridBusyEvidence, GridIdle};

        fn observe(frame: &str) -> GridIdle {
            let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
            {
                let grid = session.grid();
                let mut g = grid.lock().unwrap();
                let mut parser = vte::Parser::new();
                g.feed(&mut parser, frame.as_bytes());
            }
            session.observe_grid_idle()
        }

        assert_eq!(
            observe("\u{273b} Cooking\u{2026} (12s \u{b7} esc to interrupt)\r\n\u{276f} "),
            GridIdle::Busy {
                evidence: GridBusyEvidence::Screen(
                    qontinui_runner_lib::looping_agent::idle::IdleVeto::Indicator {
                        indicator: "esc to interrupt",
                        row: 0
                    }
                )
            }
        );
        assert_eq!(
            observe("\u{2736} Pondering\r\n\u{276f} "),
            GridIdle::Busy {
                evidence: GridBusyEvidence::Screen(
                    qontinui_runner_lib::looping_agent::idle::IdleVeto::Glyph {
                        glyph: '\u{2736}',
                        row: 0
                    }
                )
            }
        );
        assert_eq!(
            observe("just output"),
            GridIdle::Busy {
                evidence: GridBusyEvidence::Screen(
                    qontinui_runner_lib::looping_agent::idle::IdleVeto::NoPrompt
                )
            }
        );
        assert!(matches!(
            observe("\u{273b} Cooked for 5m 33s \u{b7} done 8:55 PM\r\n\u{276f} "),
            GridIdle::Idle { .. }
        ));
    }

    /// `idle_quiescence_probe` is the ONE debounce, and it hands back the
    /// SETTLED screen so a caller does not re-derive it.
    ///
    /// `None` is reserved for "the first read was not idle" — the arm where
    /// nothing is slept on and there is no second read. The looping-agent
    /// supervisor depends on that distinction: it computes `context_low` off
    /// the settled lines whenever the first read was idle, INCLUDING when the
    /// debounce then says the screen moved, and skips both signals otherwise.
    #[tokio::test]
    async fn idle_quiescence_probe_returns_the_settled_screen_or_none() {
        fn pane(screen: &str) -> TerminalSession {
            let mut s = make_test_session(Arc::new(Mutex::new(Vec::new())));
            s.grid = Arc::new(Mutex::new(Grid::new(200, 50)));
            let mut parser = vte::Parser::new();
            s.grid.lock().unwrap().feed(&mut parser, screen.as_bytes());
            s
        }

        let idle = pane(&format!("done\r\n{}\r\n\u{276f} ", "\u{2500}".repeat(190)));
        let probe = idle
            .idle_quiescence_probe(Duration::from_millis(1))
            .await
            .expect("an idle first read yields a probe");
        assert!(probe.idle, "a static idle screen settles idle");
        assert!(
            probe.lines.iter().any(|l| l.contains('\u{276f}')),
            "the settled screen is handed back, not discarded: {:?}",
            probe.lines
        );
        assert!(
            idle.looks_idle_quiescent(Duration::from_millis(1)).await,
            "the bool gate agrees with the probe it now delegates to"
        );

        // Mid-turn: the first read is not idle, so there is no second read.
        let busy = pane("\u{273b} Thinking… (esc to interrupt)\r\n\u{276f} ");
        assert!(
            busy.idle_quiescence_probe(Duration::from_millis(1))
                .await
                .is_none(),
            "a non-idle first read never sleeps and never returns a screen"
        );
        assert!(!busy.looks_idle_quiescent(Duration::from_millis(1)).await);
    }

    /// `/restart-readiness` observes every terminal-hosted pane per request and
    /// is polled under a 2 s client timeout, so the observation must add no
    /// sleep. Measures the per-request cost for a busy box's worth of panes,
    /// before (the debounced read Phase 1 first shipped: every pane
    /// concurrently through a 600 ms debounce) and after (one tracked snapshot
    /// per pane). One pass also counts any time a loaded host deschedules it, so
    /// the bound is on the fastest of several passes; a sleep in the observation
    /// slows every pass.
    #[tokio::test]
    async fn wind_down_grid_observation_adds_no_debounce_latency() {
        const PANES: usize = 32;
        let screen = format!(
            "{}\r\n{}\r\n\u{276f} ",
            "previous turn output ".repeat(8),
            "\u{2500}".repeat(190)
        );
        let sessions: Vec<TerminalSession> = (0..PANES)
            .map(|_| {
                let mut s = make_test_session(Arc::new(Mutex::new(Vec::new())));
                s.grid = Arc::new(Mutex::new(Grid::new(200, 50)));
                let mut parser = vte::Parser::new();
                s.grid.lock().unwrap().feed(&mut parser, screen.as_bytes());
                s
            })
            .collect();

        let before_started = Instant::now();
        let before = futures::future::join_all(
            sessions
                .iter()
                .map(|s| s.looks_idle_quiescent(Duration::from_millis(600))),
        )
        .await;
        let before_elapsed = before_started.elapsed();

        const BOUND: Duration = Duration::from_millis(50);
        let passes_started = Instant::now();
        let mut passes = 0;
        let mut after_elapsed = Duration::MAX;
        while passes < 20
            && after_elapsed >= BOUND
            && (passes == 0 || passes_started.elapsed() < Duration::from_secs(5))
        {
            // Every pass is a first observation, so a sleep taken only on a
            // first observation cannot hide behind a later pass.
            for s in &sessions {
                *s.grid_idle_tracker.lock().unwrap() =
                    qontinui_runner_lib::wind_down::GridIdleTracker::new();
            }
            let pass_started = Instant::now();
            let after: Vec<_> = sessions.iter().map(|s| s.observe_grid_idle()).collect();
            after_elapsed = after_elapsed.min(pass_started.elapsed());
            passes += 1;
            assert!(after
                .iter()
                .all(|g| matches!(g, qontinui_runner_lib::wind_down::GridIdle::Idle { .. })));
        }

        eprintln!(
            "wind-down grid observation for {PANES} panes (200x50): before {before_elapsed:?} (600 ms debounce), after {after_elapsed:?} (single tracked snapshot, fastest of {passes})"
        );
        assert!(before.iter().all(|&idle| idle));
        assert!(before_elapsed >= Duration::from_millis(600));
        assert!(
            after_elapsed < BOUND,
            "the fastest of {passes} observation passes took {after_elapsed:?}"
        );
    }

    /// Drive a `SyncFrameCoalescer` across a sequence of `(data, offset,
    /// in_sync)` reads and return the emitted `(payload, offset)` events.
    fn run_coalescer(reads: &[(&[u8], u64, bool)]) -> Vec<(Vec<u8>, u64)> {
        let mut c = SyncFrameCoalescer::new();
        let emitted = Arc::new(Mutex::new(Vec::<(Vec<u8>, u64)>::new()));
        for (data, offset, in_sync) in reads {
            let sink = emitted.clone();
            c.feed(data, *offset, *in_sync, move |p, o| {
                sink.lock().unwrap().push((p.to_vec(), o));
            });
        }
        let sink = emitted.clone();
        c.flush_remaining(move |p, o| sink.lock().unwrap().push((p.to_vec(), o)));
        Arc::try_unwrap(emitted).unwrap().into_inner().unwrap()
    }

    /// Plan `2026-09-20-terminal-output-transport-is-unmeasured-encoded-broadcast`
    /// Phase 8. A TUI that died between `?2026h` and `?2026l` must not leave every
    /// later chunk held until the next read (one read behind): once the block is older than
    /// `grid::SYNC_OUTPUT_TIMEOUT`, the next chunk is emitted in the read that
    /// carried it. Drives the same grid-advance → `sync_output()` → `feed`
    /// sequence the reader thread runs.
    #[test]
    fn never_closed_sync_block_stops_holding_output_after_timeout() {
        let grid = Arc::new(Mutex::new(Grid::new(80, 24)));
        let generation = Arc::new(AtomicU64::new(0));
        let mut parser = vte::Parser::new();
        let mut coalescer = SyncFrameCoalescer::new();
        let emitted = Arc::new(Mutex::new(Vec::<(Vec<u8>, u64)>::new()));
        let mut read = |data: &[u8], offset: u64, coalescer: &mut SyncFrameCoalescer| {
            advance_grid(&grid, &generation, &mut parser, data, offset);
            let in_sync = grid.lock().unwrap().sync_output();
            let sink = emitted.clone();
            coalescer.feed(data, offset, in_sync, move |p, o| {
                sink.lock().unwrap().push((p.to_vec(), o));
            });
        };

        // The TUI opens a frame and dies mid-frame: held, as designed.
        read(b"\x1b[?2026hHALF A FRAME", 0, &mut coalescer);
        assert!(emitted.lock().unwrap().is_empty(), "an open frame is held");
        // Ship the orphaned half frame. This stands in for the pre-read time
        // cap (`flush_if_timed_out`), which in the real loop can only fire once
        // another read returns — a held frame cannot flush while the read is
        // blocked. That gap is separate from the expiry pinned here.
        coalescer.flush_remaining(|p, o| emitted.lock().unwrap().push((p.to_vec(), o)));
        assert_eq!(emitted.lock().unwrap().len(), 1);

        // The block is now older than the sync timeout.
        grid.lock()
            .unwrap()
            .backdate_sync_output_open(super::super::grid::SYNC_OUTPUT_TIMEOUT);

        // A later chunk (a shell prompt after the TUI died) is emitted in the
        // same read — not held until the next read returns.
        read(b"$ ", 20, &mut coalescer);
        let events = emitted.lock().unwrap().clone();
        assert_eq!(events.len(), 2, "emitted immediately: {events:?}");
        assert_eq!(events[1], (b"$ ".to_vec(), 20));
        assert!(!grid.lock().unwrap().sync_output());
    }

    // ---- Phase 5: visibility-tiered webview admission ----

    /// `focused` is today's behavior, byte for byte: the flow-control gate is
    /// the only thing that can hold a chunk back.
    #[test]
    fn focused_tier_defers_entirely_to_the_flow_control_gate() {
        let mut gate = EmissionGate::new();
        assert_eq!(
            admit_to_webview(VisibilityTier::Focused, true, &mut gate, 0, false),
            WebviewAdmission::Now
        );
        // Cross the high watermark → the gate pauses, as before Phase 5.
        assert_eq!(
            admit_to_webview(
                VisibilityTier::Focused,
                true,
                &mut gate,
                FLOW_HIGH_WATERMARK + 1,
                false
            ),
            WebviewAdmission::Skip
        );
        // Hysteresis: still paused between LOW and HIGH.
        assert_eq!(
            admit_to_webview(
                VisibilityTier::Focused,
                true,
                &mut gate,
                FLOW_LOW_WATERMARK + 1,
                false
            ),
            WebviewAdmission::Skip
        );
        assert_eq!(
            admit_to_webview(
                VisibilityTier::Focused,
                true,
                &mut gate,
                FLOW_LOW_WATERMARK,
                false
            ),
            WebviewAdmission::Now
        );
    }

    /// `background` never consults the gate: nothing renders a hidden pane, so
    /// no render-ack can ever arrive and an ack-gated tier would wedge at the
    /// high watermark (the wedge the frontend proxy-ack existed to paper over).
    /// The configured flush-interval hold is the flow control instead.
    #[test]
    fn background_tier_holds_and_never_wedges_on_acks() {
        let mut gate = EmissionGate::new();
        for gap in [0, FLOW_LOW_WATERMARK, FLOW_HIGH_WATERMARK * 100] {
            assert_eq!(
                admit_to_webview(VisibilityTier::Background, true, &mut gate, gap, false),
                WebviewAdmission::Hold,
                "gap {gap} must not change the background decision"
            );
        }
        // The gate was never advanced, so a return to `focused` starts open.
        assert_eq!(
            admit_to_webview(VisibilityTier::Focused, true, &mut gate, 0, false),
            WebviewAdmission::Now
        );
    }

    /// The headline Phase 5 property: an `unwatched` session emits nothing to
    /// the webview no matter how far ahead or behind flow control is.
    #[test]
    fn unwatched_tier_never_emits_to_the_webview() {
        let mut gate = EmissionGate::new();
        for gap in [0, 1, FLOW_LOW_WATERMARK, FLOW_HIGH_WATERMARK * 100] {
            assert_eq!(
                admit_to_webview(VisibilityTier::Unwatched, true, &mut gate, gap, false),
                WebviewAdmission::Skip
            );
        }
    }

    /// The knob D3 wired through: a positive
    /// `unwatched_flush_interval_ms` turns the dark tier into a coalescing
    /// one. `Hold`, never `Now` — an unwatched pane render-acks nothing, so
    /// consulting the gate would wedge it exactly as it would for
    /// `background`.
    #[test]
    fn a_configured_unwatched_interval_holds_instead_of_skipping() {
        let mut gate = EmissionGate::new();
        for gap in [0, 1, FLOW_LOW_WATERMARK, FLOW_HIGH_WATERMARK * 100] {
            assert_eq!(
                admit_to_webview(VisibilityTier::Unwatched, true, &mut gate, gap, true),
                WebviewAdmission::Hold,
                "gap {gap} must not change the configured-unwatched decision"
            );
        }
        // The gate was never advanced, so a return to `focused` starts open —
        // the same property `background` has.
        assert_eq!(
            admit_to_webview(VisibilityTier::Focused, true, &mut gate, 0, false),
            WebviewAdmission::Now
        );
    }

    /// Which cadence a held window is measured against follows the CURRENT
    /// tier, because one hold buffer serves both tiers and the tier can change
    /// with bytes still in it. Stock config (`unwatched` = `None`) falls back
    /// to the background cadence.
    ///
    /// That fallback is REACHED, not merely defensive: the reader samples the
    /// tier before it takes the hold lock, so a `background` -> `unwatched`
    /// change landing in that window pushes an already-decided `Hold` into the
    /// hold of a now-`unwatched` session. Those bytes were produced while the
    /// webview was entitled to them, so flushing them late is correct — but it
    /// must flush at a real cadence, never a zero-length window.
    #[test]
    fn hold_interval_follows_the_tier() {
        let bg = Duration::from_millis(250);
        let unwatched = Duration::from_millis(4000);
        assert_eq!(
            hold_interval(VisibilityTier::Unwatched, bg, Some(unwatched)),
            unwatched
        );
        assert_eq!(
            hold_interval(VisibilityTier::Background, bg, Some(unwatched)),
            bg
        );
        assert_eq!(
            hold_interval(VisibilityTier::Focused, bg, Some(unwatched)),
            bg
        );
        assert_eq!(
            hold_interval(VisibilityTier::Unwatched, bg, None),
            bg,
            "stock config must not yield a zero window"
        );
    }

    /// The reader's exit flush is ungated on purpose: after the child exits no
    /// further chunk can reveal a gap, so the last frame must land in every
    /// tier — including `unwatched`, whose pane may mount moments later.
    #[test]
    fn the_exit_flush_ships_in_every_tier() {
        let mut gate = EmissionGate::new();
        for tier in [
            VisibilityTier::Focused,
            VisibilityTier::Background,
            VisibilityTier::Unwatched,
        ] {
            assert_eq!(
                admit_to_webview(tier, false, &mut gate, FLOW_HIGH_WATERMARK * 100, false),
                WebviewAdmission::Now,
                "{tier:?}"
            );
        }
    }

    /// Tier transitions in both directions, driven through the same state a
    /// live session uses. `focused` after `unwatched` must not inherit a paused
    /// gate — the `unwatched` stretch never touched it.
    #[test]
    fn tier_transitions_switch_the_admission_immediately() {
        let state = VisibilityState::new();
        let mut gate = EmissionGate::new();
        let decide = |state: &VisibilityState, gate: &mut EmissionGate| {
            admit_to_webview(state.tier(), true, gate, 0, false)
        };

        assert_eq!(decide(&state, &mut gate), WebviewAdmission::Now);
        state.report("main", VisibilityTier::Background);
        assert_eq!(decide(&state, &mut gate), WebviewAdmission::Hold);
        state.report("main", VisibilityTier::Unwatched);
        assert_eq!(decide(&state, &mut gate), WebviewAdmission::Skip);
        state.report("main", VisibilityTier::Focused);
        assert_eq!(decide(&state, &mut gate), WebviewAdmission::Now);
    }

    /// SSE, WS and the scrollback ring are served UPSTREAM of the tier
    /// decision, so no tier can cost an external consumer a byte. This asserts
    /// the ring half directly against the real teeing path; the SSE/WS half is
    /// structural (`admit_to_webview` returns a webview-only verdict and the
    /// reader serves both broadcasts before consulting it).
    #[test]
    fn every_tier_still_tees_every_byte_into_the_ring() {
        for tier in [
            VisibilityTier::Focused,
            VisibilityTier::Background,
            VisibilityTier::Unwatched,
        ] {
            let state = VisibilityState::new();
            state.report("main", tier);
            let ring = Arc::new(Mutex::new(VecDeque::new()));
            let produced = Arc::new(AtomicU64::new(0));
            let first = tee_into_scrollback(&ring, &produced, b"alpha", SCROLLBACK_CAPACITY);
            let second = tee_into_scrollback(&ring, &produced, b"beta", SCROLLBACK_CAPACITY);
            assert_eq!((first, second), (0, 5), "{tier:?}");
            assert_eq!(produced.load(Ordering::Relaxed), 9, "{tier:?}");
            let bytes: Vec<u8> = ring.lock().unwrap().iter().copied().collect();
            assert_eq!(bytes, b"alphabeta", "{tier:?}");
        }
    }

    #[test]
    fn whole_frame_in_one_read_emits_immediately() {
        // sync_output already false post-advance → no holding, one event.
        let events = run_coalescer(&[(b"\x1b[?2026hFRAME\x1b[?2026l", 0, false)]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, b"\x1b[?2026hFRAME\x1b[?2026l");
        assert_eq!(events[0].1, 0);
    }

    #[test]
    fn multi_read_sync_frame_coalesces_into_one_emit() {
        // A frame split across three reads: open (in_sync), middle (in_sync),
        // close (in_sync flips false in the read that carried `?2026l`).
        // Offsets are the absolute stream positions of each read.
        let events = run_coalescer(&[
            (b"\x1b[?2026hPART1", 10, true),
            (b"PART2", 23, true),
            (b"PART3\x1b[?2026l", 28, false),
        ]);
        assert_eq!(events.len(), 1, "the frame must coalesce into ONE event");
        assert_eq!(events[0].0, b"\x1b[?2026hPART1PART2PART3\x1b[?2026l");
        // Offset must be the FIRST held byte's offset (the replay boundary).
        assert_eq!(events[0].1, 10);
    }

    #[test]
    fn non_sync_chunks_each_emit_separately() {
        let events = run_coalescer(&[(b"alpha", 0, false), (b"beta", 5, false)]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], (b"alpha".to_vec(), 0));
        assert_eq!(events[1], (b"beta".to_vec(), 5));
    }

    #[test]
    fn byte_cap_flushes_a_never_closed_sync_block() {
        let mut c = SyncFrameCoalescer::new();
        let emitted = Arc::new(Mutex::new(Vec::<(Vec<u8>, u64)>::new()));
        // First read opens the block and is under the cap.
        let big = vec![b'x'; SYNC_FLUSH_BYTE_CAP];
        {
            let sink = emitted.clone();
            c.feed(b"\x1b[?2026h", 0, true, move |p, o| {
                sink.lock().unwrap().push((p.to_vec(), o));
            });
        }
        // Second read pushes the held buffer past the byte cap → forced flush
        // even though `?2026l` never arrived.
        {
            let sink = emitted.clone();
            c.feed(&big, 8, true, move |p, o| {
                sink.lock().unwrap().push((p.to_vec(), o));
            });
        }
        let events = emitted.lock().unwrap();
        assert_eq!(events.len(), 1, "byte cap must force a flush");
        assert_eq!(events[0].1, 0, "flush keeps the first held byte's offset");
        assert!(events[0].0.len() >= SYNC_FLUSH_BYTE_CAP);
    }

    #[test]
    fn flush_remaining_emits_a_held_unclosed_frame_on_exit() {
        // Reader exits (EOF) mid-frame — the held prefix must still be emitted.
        let events = run_coalescer(&[(b"\x1b[?2026hHALF", 100, true)]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, b"\x1b[?2026hHALF");
        assert_eq!(events[0].1, 100);
    }

    #[test]
    fn build_command_from_override_uses_program_and_args() {
        // Decision 3: an explicit override runs that program with its args as
        // the PTY child (argv[0]=program, argv[1..]=args).
        let cmd = TerminalSession::build_command_from(Some(vec![
            "claude".to_string(),
            "do the thing".to_string(),
        ]));
        let argv: Vec<String> = cmd
            .get_argv()
            .iter()
            .map(|s| s.to_string_lossy().to_string())
            .collect();
        assert_eq!(argv, vec!["claude".to_string(), "do the thing".to_string()]);
    }

    #[test]
    fn build_command_from_program_only_has_no_extra_args() {
        let cmd = TerminalSession::build_command_from(Some(vec!["claude".to_string()]));
        let argv: Vec<String> = cmd
            .get_argv()
            .iter()
            .map(|s| s.to_string_lossy().to_string())
            .collect();
        assert_eq!(argv, vec!["claude".to_string()]);
    }

    #[test]
    fn build_command_from_none_falls_back_to_shell() {
        // None → the interactive shell path (back-compat by construction). The
        // shell program is platform-specific, but it must NOT be `claude` and
        // must match what `build_shell_command` produces.
        let fallback = TerminalSession::build_command_from(None);
        let shell = TerminalSession::build_shell_command();
        assert_eq!(
            fallback.get_argv().first(),
            shell.get_argv().first(),
            "None override must fall back to the shell program"
        );
    }

    #[test]
    fn build_command_from_empty_vec_falls_back_to_shell() {
        // An empty override is meaningless (no program) → fall back to the
        // shell rather than spawning nothing.
        let fallback = TerminalSession::build_command_from(Some(vec![]));
        let shell = TerminalSession::build_shell_command();
        assert_eq!(fallback.get_argv().first(), shell.get_argv().first());
    }

    #[test]
    fn path_env_key_is_os_canonical_casing() {
        // Windows env is case-insensitive with undefined duplicate resolution,
        // so the child path key MUST be the OS-preferred casing (`Path`), not a
        // bare `PATH` that the inherited `Path` could shadow.
        #[cfg(windows)]
        assert_eq!(TerminalSession::PATH_ENV_KEY, "Path");
        #[cfg(not(windows))]
        assert_eq!(TerminalSession::PATH_ENV_KEY, "PATH");
    }

    #[test]
    fn compose_child_path_strips_foreign_shim_dirs_and_keeps_both_seams() {
        // Plan 2026-11-04-identity-shim-foreign-shim-ping-pong-… Phase 2: an
        // inherited foreign identity dir and a foreign install dir never reach
        // the child; both of THIS runner's seams' dirs lead, identity first;
        // everything else keeps its order and spelling, empty entries too.
        let tmp = tempfile::tempdir().unwrap();
        let sep = if cfg!(windows) { ";" } else { ":" };
        let p = |name: &str| tmp.path().join(name).to_string_lossy().into_owned();
        let identity = tmp.path().join("qontinui-identity-ownbuild");
        let install = tmp.path().join("qontinui-shim-term-1");
        // A foreign identity dir named otherwise but sealed by the marker.
        let marked = tmp.path().join("renamed-identity");
        std::fs::create_dir_all(&marked).unwrap();
        std::fs::write(marked.join(".qontinui-identity-build"), b"tag").unwrap();

        let runner_path = [
            p("cargo-bin"),
            p("qontinui-identity-abc"),
            String::new(),
            p("qontinui-shim-xyz"),
            p("node-bin"),
            format!("{}/", identity.display()), // our own, already inherited
            marked.to_string_lossy().into_owned(),
            p("usr-bin"),
            // A toolchain dir `child_base_path` appended after the runner's own
            // entries (plan 2026-11-12-runner-hosted-linux-session-has-no-cargo-on-path):
            // it must survive both seams and the fail-open composition, last.
            p("toolchain-appended"),
        ]
        .join(sep);

        let got = compose_child_path(Some(&runner_path), &[&identity, &install]);
        let want = [
            identity.to_string_lossy().into_owned(),
            install.to_string_lossy().into_owned(),
            p("cargo-bin"),
            String::new(),
            p("node-bin"),
            p("usr-bin"),
            p("toolchain-appended"),
        ]
        .join(sep);
        assert_eq!(got, want);

        // The identity seam alone, and a runner with no PATH at all.
        let only_identity = compose_child_path(Some(&runner_path), &[&identity]);
        assert!(only_identity.starts_with(&*identity.to_string_lossy()));
        assert!(only_identity.ends_with(&p("toolchain-appended")));
        assert!(!only_identity.contains("qontinui-shim-xyz"));
        assert!(!only_identity.contains("qontinui-identity-abc"));
        assert_eq!(
            compose_child_path(None, &[&identity]),
            identity.to_string_lossy()
        );
        assert_eq!(
            compose_child_path(Some(""), &[&identity]),
            identity.to_string_lossy()
        );

        // No own dir (the identity seam failed open): the foreign dirs are
        // still stripped and nothing is prepended.
        let bare = compose_child_path(Some(&runner_path), &[]);
        let want_bare = [
            p("cargo-bin"),
            String::new(),
            p("node-bin"),
            p("usr-bin"),
            p("toolchain-appended"),
        ]
        .join(sep);
        assert_eq!(bare, want_bare);
    }

    /// The child PATH a `CommandBuilder` carries, split on the platform's
    /// separator.
    fn child_path_entries(cmd: &CommandBuilder) -> Vec<String> {
        let sep = if cfg!(windows) { ';' } else { ':' };
        cmd.get_env(TerminalSession::PATH_ENV_KEY)
            .map(|v| v.to_string_lossy().split(sep).map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// The fixture every toolchain-PATH test runs under: the env-isolation
    /// guard, the login-shell read OFF, `CARGO_HOME` unset and `HOME` at the
    /// fixture dir, whose `.cargo/bin` exists. Returns the fixture, the env
    /// restore guard and that dir. The restore guard is declared after the
    /// fixture so it drops first, while the env lock is still held.
    fn toolchain_fixture(
        extra_keys: &[&'static str],
    ) -> (
        crate::test_env::IsolatedAmbient,
        crate::test_env::EnvVarRestore,
        String,
    ) {
        let amb = crate::test_env::isolated_ambient();
        let mut keys = vec!["CARGO_HOME", "QONTINUI_CHILD_PATH_SHELL_READ"];
        keys.extend_from_slice(extra_keys);
        let restore = crate::test_env::EnvVarRestore::capture(&keys);
        std::env::set_var("QONTINUI_CHILD_PATH_SHELL_READ", "0");
        std::env::remove_var("CARGO_HOME");
        let cargo_bin = amb.dir().join(".cargo").join("bin");
        std::fs::create_dir_all(&cargo_bin).unwrap();
        let cargo_bin = cargo_bin.to_string_lossy().into_owned();
        (amb, restore, cargo_bin)
    }

    /// The Phase 1 arming test (plan
    /// `2026-11-12-runner-hosted-linux-session-has-no-cargo-on-path`): a hosted
    /// child's PATH — direct-exec terminal pane and headless spawn alike —
    /// carries `$HOME/.cargo/bin` after the runner's own entries. Enters ONLY
    /// through the two production seams, so deleting the wiring at either one
    /// reddens it.
    #[test]
    fn hosted_child_path_carries_the_user_toolchain_after_the_runner_entries() {
        let (amb, _restore, cargo_bin) = toolchain_fixture(&[]);
        let runner_path = std::env::var("PATH").expect("the test process has a PATH");
        let sep = if cfg!(windows) { ';' } else { ':' };
        // The runner's own entries a child keeps (foreign shim dirs are
        // stripped by design, and a test hosted by a runner inherits one).
        let kept: Vec<String> = runner_path
            .split(sep)
            .filter(|e| {
                e.is_empty()
                    || !crate::install_effects_producer::intercept::shim_materializer::is_qontinui_shim_dir(
                        std::path::Path::new(e),
                    )
            })
            .map(str::to_string)
            .collect();

        // PTY plane: the identity seam. Its dir stays first.
        let identity = amb.dir().join("qontinui-identity-armtest");
        let mut cmd = CommandBuilder::new("dummy");
        TerminalSession::apply_identity_path_shim(&mut cmd, &identity);
        let pty = child_path_entries(&cmd);
        assert_eq!(
            pty.first().map(String::as_str),
            Some(&*identity.to_string_lossy())
        );
        assert_eq!(
            &pty[1..pty.len() - 1],
            kept.as_slice(),
            "runner entries keep their order"
        );
        assert_eq!(
            pty.last(),
            Some(&cargo_bin),
            "toolchain dir appended last: {pty:?}"
        );

        // Headless plane.
        let mut headless = tokio::process::Command::new("dummy");
        crate::agent_runtime::finalize_headless_child_env(
            &mut headless,
            crate::coord_mcp::CoordMcpDelivery::Unprovisioned,
            &crate::served_corpus::ServedCorpus::unknown("test"),
        );
        let path = headless
            .as_std()
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
            .expect("the headless seam sets PATH");
        let entries: Vec<String> = path.split(sep).map(str::to_string).collect();
        assert_eq!(&entries[..entries.len() - 1], kept.as_slice());
        assert_eq!(entries.last(), Some(&cargo_bin), "{entries:?}");
    }

    #[test]
    fn install_intercept_seam_keeps_the_appended_toolchain_dirs() {
        use crate::install_effects_producer::intercept::shim_materializer::ENABLE_FLAG;
        let (amb, _restore, cargo_bin) = toolchain_fixture(&[ENABLE_FLAG]);
        std::env::set_var(ENABLE_FLAG, "1");
        // The shim materializer writes — and sweeps — in the fixture, never in
        // the box's shared temp dir.
        let shim_base = amb.dir().join("tmp");
        std::fs::create_dir_all(&shim_base).unwrap();

        let identity = amb.dir().join("qontinui-identity-armtest");
        let mut cmd = CommandBuilder::new("dummy");
        TerminalSession::apply_install_intercept_env(
            &mut cmd,
            "term-toolchain",
            Some(&identity),
            &shim_base,
        );
        let got = child_path_entries(&cmd);
        assert_eq!(
            got.first().map(String::as_str),
            Some(&*identity.to_string_lossy()),
            "{got:?}"
        );
        assert!(
            got.get(1)
                .is_some_and(|d| d.contains("qontinui-shim-term-toolchain")),
            "the install shim dir is second: {got:?}"
        );
        assert_eq!(got.last(), Some(&cargo_bin), "{got:?}");
    }

    #[test]
    fn identity_fail_open_branch_keeps_the_appended_toolchain_dirs() {
        let (_amb, _restore, cargo_bin) = toolchain_fixture(&[]);
        let mut cmd = CommandBuilder::new("dummy");
        // The `None` arm's own helper, not `apply_fail_open_child_path`
        // alone: a helper that went back to reading the raw runner PATH
        // would drop the appended toolchain dirs and red this test.
        TerminalSession::start_without_identity_shim(&mut cmd, "term-failopen", "pane", "");
        let got = child_path_entries(&cmd);
        assert!(
            !got.is_empty(),
            "the fail-open branch still composes a PATH"
        );
        assert!(
            !got.iter().any(|d| d.contains("qontinui-identity-armtest")),
            "no own dir is prepended"
        );
        assert_eq!(got.last(), Some(&cargo_bin), "{got:?}");
    }

    #[test]
    fn set_child_path_leaves_exactly_one_shim_first_path_key() {
        // The env-injection invariant (plan Phase 1): after set_child_path the
        // child has EXACTLY ONE path key (any casing) and it carries the shim
        // dir as its FIRST segment. Seed a pre-existing case-variant to prove
        // the removal defeats the Windows `Path`-shadows-`PATH` collision.
        let mut cmd = CommandBuilder::new("dummy");
        cmd.env("Path", "C:\\real\\bin;C:\\windows");
        cmd.env("PATH", "/usr/bin:/bin");

        let sep = if cfg!(windows) { ';' } else { ':' };
        let shim_dir = "SHIM_DIR_MARKER";
        let existing = if cfg!(windows) {
            "C:\\real\\bin;C:\\windows"
        } else {
            "/usr/bin:/bin"
        };
        let new_path = format!("{shim_dir}{sep}{existing}");
        TerminalSession::set_child_path(&mut cmd, &new_path);

        // Exactly one path key survives (case-folded), and it is shim-first.
        let path_keys: Vec<(String, String)> = cmd
            .iter_full_env_as_str()
            .filter(|(k, _)| k.eq_ignore_ascii_case("path"))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(
            path_keys.len(),
            1,
            "expected exactly one path key, got {path_keys:?}"
        );
        let (key, value) = &path_keys[0];
        assert_eq!(key, TerminalSession::PATH_ENV_KEY, "canonical casing");
        assert!(
            value.starts_with(shim_dir),
            "shim dir must be the FIRST path segment; got {value:?}"
        );
        // The readback via the canonical key must also find the shim-first value
        // (guards against a stray un-removed variant winning).
        let read = cmd
            .get_env(TerminalSession::PATH_ENV_KEY)
            .map(|v| v.to_string_lossy().to_string());
        assert_eq!(read.as_deref(), Some(new_path.as_str()));
    }

    #[test]
    fn explicit_session_id_from_space_separated() {
        // The runner-launched direct-command path builds
        // `[claude, --session-id, <id>, …]`; the seam must adopt <id> as its
        // authoritative pin so recorded id == the id claude runs under.
        let cmd = TerminalSession::build_command_from(Some(vec![
            "claude".to_string(),
            "--dangerously-skip-permissions".to_string(),
            "--session-id".to_string(),
            "abc-123".to_string(),
            "--".to_string(),
            "do the thing".to_string(),
        ]));
        assert_eq!(
            TerminalSession::explicit_session_id_from(&cmd),
            Some("abc-123".to_string())
        );
    }

    #[test]
    fn explicit_session_id_from_attached_form() {
        let cmd = TerminalSession::build_command_from(Some(vec![
            "claude".to_string(),
            "--session-id=xyz-789".to_string(),
        ]));
        assert_eq!(
            TerminalSession::explicit_session_id_from(&cmd),
            Some("xyz-789".to_string())
        );
    }

    #[test]
    fn explicit_session_id_from_none_for_interactive_shell() {
        // The interactive-shell path carries no --session-id → the seam mints a
        // fresh id (unit-tested here only that it returns None so the caller
        // falls back to Uuid::new_v4).
        let cmd = TerminalSession::build_command_from(None);
        assert_eq!(TerminalSession::explicit_session_id_from(&cmd), None);
    }

    /// Build a claude argv for the explicit-id tests.
    fn claude_argv(args: &[&str]) -> CommandBuilder {
        let mut parts = vec!["claude".to_string()];
        parts.extend(args.iter().map(|a| a.to_string()));
        TerminalSession::build_command_from(Some(parts))
    }

    #[test]
    fn explicit_session_id_from_resume_space_separated() {
        // The account-migration respawn path renders `--resume <id>` and drops
        // `--session-id` entirely (launch_spec::render_argv step 3). Before this
        // was recognized the seam minted a phantom uuid no process ever ran under.
        let cmd = claude_argv(&[
            "--permission-mode",
            "bypassPermissions",
            "--resume",
            "abc-123",
        ]);
        assert_eq!(
            TerminalSession::explicit_session_id_from(&cmd),
            Some("abc-123".to_string())
        );
    }

    /// Review r12 A1: a pane whose spawn argv NAMES its session id (`--resume
    /// <id>`, `--session-id <id>`) was spawned for that session, so the seam
    /// marks the session the pane's donor after its pinned open — the id may
    /// be an EXISTING session's re-opened record, which the open alone leaves
    /// unmarked. A minted pin is not marked here (its brand-new record already
    /// is), and nothing in the seam marks an id typed later into the pane's
    /// shell. The store half is
    /// `account_migration::tests::a_pane_spawned_for_an_existing_session_makes_it_the_panes_donor`.
    ///
    /// Mutation checks: dropping the mark, or marking before the open, or
    /// deciding `pinned_from_argv` after the pin (which always names an id)
    /// fails it.
    #[test]
    fn the_seam_marks_an_argv_named_session_its_panes_donor() {
        const SRC: &str = include_str!("session.rs");
        let (_, body) = SRC
            .split_once("\n    fn apply_identity_seam(")
            .expect("the seam");
        let (body, _) = body
            .split_once("\n    fn pin_child_session_identity(")
            .expect("end marker");
        let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));
        let decided = at("let pinned_from_argv = Self::explicit_session_id_from(cmd).is_some();");
        let pinned = at("let pinned = Self::pin_child_session_identity(cmd, terminal_id);");
        let opened = at("crate::commands::terminal::record_pinned_session_open(");
        let gated = at("if pinned_from_argv {");
        let marked = at("crate::commands::terminal::mark_spawned_pane_native(");
        assert!(decided < pinned, "decided from the argv, before the pin");
        assert!(opened < gated && gated < marked, "marked after the open");
    }

    #[test]
    fn explicit_session_id_from_resume_attached_form() {
        let cmd = claude_argv(&["--resume=xyz-789"]);
        assert_eq!(
            TerminalSession::explicit_session_id_from(&cmd),
            Some("xyz-789".to_string())
        );
    }

    #[test]
    fn explicit_session_id_from_short_r_flag() {
        let cmd = claude_argv(&["-r", "abc-123"]);
        assert_eq!(
            TerminalSession::explicit_session_id_from(&cmd),
            Some("abc-123".to_string())
        );
    }

    #[test]
    fn explicit_session_id_from_short_r_ignored_for_non_claude_head() {
        // `-r` is a common unrelated short flag; only a claude child may claim it
        // (mirrors the shim's detect_identity_tool head gate).
        let cmd = TerminalSession::build_command_from(Some(vec![
            "cp".to_string(),
            "-r".to_string(),
            "src".to_string(),
            "dst".to_string(),
        ]));
        assert_eq!(TerminalSession::explicit_session_id_from(&cmd), None);
    }

    #[test]
    fn explicit_session_id_from_none_for_continue_flags_that_name_no_id() {
        // `--continue` / `-c` name NO id — the seam must fall back to minting one
        // rather than invent an id the process will not run under.
        let cmd = claude_argv(&["--continue"]);
        assert_eq!(TerminalSession::explicit_session_id_from(&cmd), None);
        let cmd = claude_argv(&["-c"]);
        assert_eq!(TerminalSession::explicit_session_id_from(&cmd), None);
    }

    #[test]
    fn explicit_session_id_from_never_captures_a_following_flag() {
        let cmd = claude_argv(&["--resume", "--verbose"]);
        assert_eq!(TerminalSession::explicit_session_id_from(&cmd), None);
        // …and the rejected lookahead is still scanned as a flag in its own right.
        let cmd = claude_argv(&["--resume", "--session-id", "abc-123"]);
        assert_eq!(
            TerminalSession::explicit_session_id_from(&cmd),
            Some("abc-123".to_string())
        );
    }

    #[test]
    fn explicit_session_id_from_none_when_resume_is_the_final_arg() {
        let cmd = claude_argv(&["--resume"]);
        assert_eq!(TerminalSession::explicit_session_id_from(&cmd), None);
        let cmd = claude_argv(&["-r"]);
        assert_eq!(TerminalSession::explicit_session_id_from(&cmd), None);
    }

    #[test]
    fn explicit_session_id_from_prefers_resume_over_session_id_when_both_present() {
        // launch_spec::render_argv step 3: "resume takes precedence over
        // session-id" — so the resume id is the one claude actually runs under.
        let cmd = claude_argv(&["--session-id", "aaa-111", "--resume", "bbb-222"]);
        assert_eq!(
            TerminalSession::explicit_session_id_from(&cmd),
            Some("bbb-222".to_string())
        );
        // Argv order must not change the answer.
        let cmd = claude_argv(&["--resume", "bbb-222", "--session-id", "aaa-111"]);
        assert_eq!(
            TerminalSession::explicit_session_id_from(&cmd),
            Some("bbb-222".to_string())
        );
    }

    #[test]
    fn explicit_session_id_from_ignores_glued_false_prefixes() {
        let cmd = claude_argv(&["--session-idX", "abc-123"]);
        assert_eq!(TerminalSession::explicit_session_id_from(&cmd), None);
        let cmd = claude_argv(&["--resumeX", "abc-123"]);
        assert_eq!(TerminalSession::explicit_session_id_from(&cmd), None);
    }

    /// Plan `2026-11-21-a-live-claude-session-loses-its-sessions-pid-json-record`
    /// Phase 2, route (c) — regression test only (measured 0 on nilan and
    /// spaceship, coord finding `69c07716-f7f2-41ec-8f25-3c5e4c47c607`):
    /// with no identity shim the pane still spawns, and the seam warns exactly
    /// for the panes that would have taken their `--session-id` from the shim.
    #[test]
    fn pane_loses_shim_pin_only_for_a_claude_that_makes_no_session_choice() {
        let loses = |cmd: &CommandBuilder| TerminalSession::pane_loses_shim_pin(cmd);

        assert!(loses(&claude_argv(&[
            "--permission-mode",
            "bypassPermissions"
        ])));
        assert!(loses(&claude_argv(&[])));
        // A bare `claude.exe` still resolves through PATH, where the shim sits.
        assert!(loses(&TerminalSession::build_command_from(Some(vec![
            "claude.exe".to_string(),
            "--verbose".to_string(),
        ]))));
        // A session flag after `--` is positional; it chooses nothing.
        assert!(loses(&claude_argv(&["--", "--continue"])));
        // A bare `resume` is a prompt word: Claude Code registers no `resume`
        // command, so it chooses nothing either.
        assert!(loses(&claude_argv(&["resume"])));

        // A claude named by a path never goes through the PATH shim, so a
        // missing shim changes nothing for it (route (d), not (c)).
        for path in [
            "/home/u/.nvm/versions/node/v24.19.0/bin/claude",
            "C:\\Users\\u\\.local\\bin\\claude.exe",
            "./claude",
        ] {
            assert!(
                !loses(&TerminalSession::build_command_from(Some(vec![
                    path.to_string(),
                    "--verbose".to_string(),
                ]))),
                "{path} is not resolved through the shim"
            );
        }

        for chosen in [
            vec!["--session-id", "7b97f1e8-35c0-4bec-992d-63e5a3dc55d7"],
            vec!["--session-id=7b97f1e8-35c0-4bec-992d-63e5a3dc55d7"],
            vec!["--resume", "52e88829-c137-421d-893a-b45feac50a00"],
            vec!["-r", "52e88829-c137-421d-893a-b45feac50a00"],
            vec!["--continue"],
            vec!["-c"],
            vec!["--from-pr", "12"],
        ] {
            assert!(!loses(&claude_argv(&chosen)), "{chosen:?} chose a session");
        }
        // Claude Code has no `resume` subcommand, so a bare `resume` is a
        // prompt; in `-w resume` it is `-w`'s optional worktree name. Neither
        // chooses a session, so the pane loses its pin.
        assert!(loses(&claude_argv(&["resume"])));
        assert!(loses(&claude_argv(&["-w", "resume"])));
        assert!(!loses(&TerminalSession::build_command_from(None)));
        assert!(!loses(&TerminalSession::build_command_from(Some(vec![
            "bash".to_string(),
            "-l".to_string(),
        ]))));
    }

    /// Route (c), what the seam DOES with no identity shim: the pane starts,
    /// and exactly one `warn!` names a claude pane that loses its argv session
    /// id — by terminal id and pinned id. A pane that loses nothing is silent.
    #[test]
    fn start_without_identity_shim_warns_once_for_a_pane_that_loses_its_pin() {
        const PIN: &str = "7b97f1e8-35c0-4bec-992d-63e5a3dc55d7";
        // Spelled out here, not read from the implementation, so a reworded or
        // deleted warning reds this test.
        const WARNING: &str = "identity shim could not be materialized";

        let mut cmd = claude_argv(&["--permission-mode", "bypassPermissions"]);
        let ((), logs) = crate::resource_guard::capture_logs(|| {
            TerminalSession::start_without_identity_shim(&mut cmd, "term-noshim", "pane", PIN)
        });
        assert_eq!(logs.matches(WARNING).count(), 1, "logs: {logs}");
        assert!(logs.contains("term-noshim"), "logs: {logs}");
        assert!(logs.contains(PIN), "logs: {logs}");

        for mut quiet in [
            TerminalSession::build_command_from(None),
            claude_argv(&["--session-id", PIN]),
            claude_argv(&["--continue"]),
            TerminalSession::build_command_from(Some(
                vec!["/home/u/.local/bin/claude".to_string()],
            )),
        ] {
            let ((), logs) = crate::resource_guard::capture_logs(|| {
                TerminalSession::start_without_identity_shim(&mut quiet, "term-quiet", "pane", PIN)
            });
            assert!(!logs.contains(WARNING), "logs: {logs}");
        }
    }

    /// The seam's no-shim arm is exactly the one call above, and nothing else.
    /// That function returns `()`, so this is what keeps the arm from refusing
    /// the pane: an added `return Err(..)`, an `Err::<_, _>(..)?`, or a dropped
    /// call all change this line.
    #[test]
    fn the_no_shim_arm_is_only_the_fail_open_call() {
        let src = include_str!("session.rs");
        let seam_start = src
            .find(&["fn apply_identity", "_seam("].concat())
            .expect("the identity seam exists");
        let seam = src
            .get(seam_start..)
            .expect("`find` returns a char boundary");
        let match_at = seam
            .find(&["match &", "identity {"].concat())
            .expect("the seam matches on the materialized shim dir");
        let after_match = seam
            .get(match_at..)
            .expect("`find` returns a char boundary");
        let none_line = after_match
            .lines()
            .find(|l| l.trim_start().starts_with("None =>"))
            .expect("the no-shim arm exists");
        assert_eq!(
            none_line.trim(),
            [
                "None => Self::start_without_identity_",
                "shim(cmd, terminal_id, title, &pinned),"
            ]
            .concat(),
            "the no-shim arm must be the single fail-open call"
        );
        // And the match closes right after it: no further arm or statement.
        let mut rest = after_match
            .lines()
            .skip_while(|l| !l.trim_start().starts_with("None =>"))
            .skip(1)
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("//"));
        assert_eq!(
            rest.next(),
            Some("}"),
            "the match must end after the no-shim arm"
        );
    }

    /// The seam's predicate and the identity shim read ONE session-choice token
    /// set (`claude_env::claude_argv_chooses_session`): a token the shim treats
    /// as the user's choice is one the seam does not warn about, and vice versa.
    #[test]
    fn pane_loses_shim_pin_agrees_with_the_shared_session_choice_set() {
        for tokens in [
            vec![],
            vec!["--verbose"],
            vec!["--session-id", "x"],
            vec!["--session-id=x"],
            vec!["--resume", "x"],
            vec!["--resume=x"],
            vec!["-r", "x"],
            vec!["resume"],
            vec!["--continue"],
            vec!["-c"],
            vec!["--CONTINUE"],
            vec!["--continued"],
            vec!["--session-id-ish"],
            vec!["--", "--continue"],
            vec!["-p", "resume the work"],
        ] {
            let chose = qontinui_runner_lib::claude_env::claude_argv_chooses_session(&tokens);
            assert_eq!(
                TerminalSession::pane_loses_shim_pin(&claude_argv(&tokens)),
                !chose,
                "{tokens:?}"
            );
        }
    }

    /// The id the seam hands back to the spawn — and so the id the coord row
    /// is registered under — is byte-identical to what the child sees as
    /// `QONTINUI_PINNED_SESSION_ID`: adopted from argv when argv names one,
    /// minted otherwise. This is the runner-side half of the
    /// `session_not_owned_by_caller` fix: the row's `claude_code_session_id`
    /// must be the id the session actually runs under, never the runner's own.
    #[test]
    fn pin_child_session_identity_returns_the_id_it_injected() {
        use crate::install_effects_producer::intercept::shim_materializer::{
            PINNED_SESSION_ID_ENV, TERMINAL_ID_ENV,
        };
        let env_of = |cmd: &CommandBuilder, key: &str| -> Option<String> {
            cmd.get_env(key).map(|v| v.to_string_lossy().to_string())
        };

        // Argv names the id → adopted, and it is what the env carries.
        let mut cmd = claude_argv(&["--session-id", "abc-123"]);
        let pinned = TerminalSession::pin_child_session_identity(&mut cmd, "term-1");
        assert_eq!(pinned, "abc-123");
        assert_eq!(
            env_of(&cmd, PINNED_SESSION_ID_ENV).as_deref(),
            Some("abc-123")
        );
        assert_eq!(env_of(&cmd, TERMINAL_ID_ENV).as_deref(), Some("term-1"));

        // Plain shell (no argv id) → minted, and STILL the value the env carries.
        let mut shell = TerminalSession::build_command_from(None);
        let minted = TerminalSession::pin_child_session_identity(&mut shell, "term-2");
        assert!(
            uuid::Uuid::parse_str(&minted).is_ok(),
            "a minted pin is a uuid, got {minted:?}"
        );
        assert_eq!(
            env_of(&shell, PINNED_SESSION_ID_ENV).as_deref(),
            Some(minted.as_str())
        );
    }

    /// The accessor the interactive spawn path reads for the coord
    /// registration reports the pinned id the session was built with.
    /// A `PaneIo` that records every `set_paused` it receives (Phase 5).
    struct PauseRecorder(Mutex<Vec<bool>>);

    impl PaneIo for PauseRecorder {
        fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
            Ok(Box::new(std::io::empty()))
        }
        fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
            Ok(Box::new(std::io::sink()))
        }
        fn resize(&self, _cols: u16, _rows: u16) -> Result<(), String> {
            Ok(())
        }
        fn wait(&self) -> Result<i32, String> {
            Ok(0)
        }
        fn kill(&self, _budget: Duration) -> Result<(), String> {
            Ok(())
        }
        fn set_paused(&self, paused: bool) -> Result<(), String> {
            self.0.lock().unwrap().push(paused);
            Ok(())
        }
        fn pid(&self) -> Option<u32> {
            None
        }
        fn credential_scrub(&self) -> crate::terminal::pane_io::CredentialScrub {
            crate::terminal::pane_io::CredentialScrub::NoChildEnv
        }
        fn release(&self, _budget: Duration) -> Result<(), String> {
            Ok(())
        }
    }

    /// Phase 5: the wire carries the OR of the gate and the hidden tier, and
    /// only its edges — repeated inputs and a resume masked by the other input
    /// send nothing.
    #[test]
    fn wire_flow_sends_only_edges_of_the_combined_state() {
        let rec = Arc::new(PauseRecorder(Mutex::new(Vec::new())));
        let io: Arc<dyn PaneIo> = rec.clone();
        let wf = WireFlow::new(io);
        assert!(!wf.wire_paused());
        wf.set_gate_paused(false); // already open: nothing sent
        wf.set_gate_paused(true);
        wf.set_gate_paused(true); // same state twice: one frame
        wf.set_hidden(true); // already paused: no second frame
        wf.set_gate_paused(false); // still hidden: stays paused, no frame
        assert!(wf.wire_paused());
        wf.set_hidden(false); // last input clears: resume
        assert!(!wf.wire_paused());
        assert_eq!(*rec.0.lock().unwrap(), vec![true, false]);
    }

    /// Phase 2 (A5): the debug `held` input is a third OR-term through the
    /// same `sync`, so it sends only edges and neither masks nor is masked
    /// out of the recorded wire state.
    #[test]
    fn wire_flow_held_is_a_third_input_through_the_same_edges() {
        let rec = Arc::new(PauseRecorder(Mutex::new(Vec::new())));
        let io: Arc<dyn PaneIo> = rec.clone();
        let wf = WireFlow::new(io);
        wf.set_held(false); // already open: nothing sent
        wf.set_held(true);
        assert!(wf.wire_paused());
        wf.set_held(true); // same state twice: one frame
        wf.set_gate_paused(true); // already paused by the hold: no frame
        wf.set_hidden(true);
        wf.set_gate_paused(false);
        wf.set_hidden(false); // still held: stays paused, no frame
        assert!(wf.wire_paused());
        wf.set_hidden(true);
        wf.set_held(false); // still hidden: releasing the hold sends nothing
        assert!(wf.wire_paused());
        wf.set_hidden(false); // last input clears: resume
        assert!(!wf.wire_paused());
        assert_eq!(*rec.0.lock().unwrap(), vec![true, false]);
    }

    /// F1: the wire's last-applied state must match the true combined state
    /// even when the two inputs are driven from different threads.
    ///
    /// `set_gate_paused` runs on the READER thread (per chunk);
    /// `set_hidden` / the resume path run on the command/sweeper thread. The
    /// defect was that the edge DECISION and the SEND were separate steps, so
    /// two threads could win their respective edges in one order and reach
    /// `set_paused` in the other. The target then held `paused = true` while
    /// this side believed the wire was open, and because every later `sync`
    /// saw no edge, the resume was never sent — the tab stayed silent until a
    /// relay reconnect re-presented the grant.
    ///
    /// The window is microseconds wide in real code, so this widens it: the
    /// sink blocks inside `set_paused`, which is exactly when the racy version
    /// let the second thread overtake the first. Against the fixed
    /// implementation the lock serialises decision-and-send, so the thread
    /// that computes last also sends last.
    #[test]
    fn wire_flow_last_frame_matches_the_final_state_under_concurrency() {
        struct SlowSink(Mutex<Vec<bool>>, std::sync::mpsc::Sender<()>);
        impl PaneIo for SlowSink {
            fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
                Ok(Box::new(std::io::empty()))
            }
            fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
                Ok(Box::new(std::io::sink()))
            }
            fn resize(&self, _c: u16, _r: u16) -> Result<(), String> {
                Ok(())
            }
            fn wait(&self) -> Result<i32, String> {
                Ok(0)
            }
            fn kill(&self, _b: Duration) -> Result<(), String> {
                Ok(())
            }
            fn set_paused(&self, paused: bool) -> Result<(), String> {
                if paused {
                    // Announce that we are INSIDE the send, then hold. The
                    // announcement is what the other thread waits on, so the
                    // interleaving is established by a happens-before edge
                    // rather than by a sleep that a loaded box can reorder.
                    let _ = self.1.send(());
                    // ASYMMETRIC hold: the pause takes far longer to reach the
                    // wire than the resume. That asymmetry is what lets the
                    // resume overtake the pause when the decision and the send
                    // are not serialised — the inversion this test exists to
                    // catch. A symmetric delay cannot produce it, because the
                    // thread that starts first also finishes first.
                    std::thread::sleep(Duration::from_millis(50));
                }
                self.0.lock().unwrap().push(paused);
                Ok(())
            }
            fn pid(&self) -> Option<u32> {
                None
            }
            fn credential_scrub(&self) -> crate::terminal::pane_io::CredentialScrub {
                crate::terminal::pane_io::CredentialScrub::NoChildEnv
            }
            fn release(&self, _b: Duration) -> Result<(), String> {
                Ok(())
            }
        }

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let sink = Arc::new(SlowSink(Mutex::new(Vec::new()), entered_tx));
        let io: Arc<dyn PaneIo> = sink.clone();
        let wf = Arc::new(WireFlow::new(io));

        // Reader thread: trips the gate and blocks inside the sink's send.
        let reader = {
            let wf = wf.clone();
            std::thread::spawn(move || wf.set_gate_paused(true))
        };
        // Block until the reader is provably inside `set_paused(true)`. This
        // is the ordering the test depends on; a sleep here would let a loaded
        // box run this thread first, where `gate_paused.swap(false)` is a
        // no-op, `sync` is never called, and the test would fail for a reason
        // that is not the bug.
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("reader never entered set_paused");
        // The gate clears while the pause is still in flight.
        wf.set_gate_paused(false);
        reader.join().unwrap();

        let frames = sink.0.lock().unwrap().clone();
        assert!(
            !wf.wire_paused(),
            "wire_paused disagrees with the final combined state (both inputs clear)"
        );
        assert_eq!(
            frames.last(),
            Some(&false),
            "the last frame on the wire was `pause` while both inputs are clear — the \
             target would withhold output forever and no later edge would ever resume \
             it: {frames:?}"
        );
    }

    /// F2: a `set_paused` the sink refused was being recorded as delivered, so
    /// a dropped RESUME left the target withholding while this side saw no
    /// further edge. It must be retried on the next edge instead.
    #[test]
    fn a_refused_set_paused_is_not_recorded_as_sent() {
        struct FailingSink {
            fail: StdAtomicBool2,
            sent: Mutex<Vec<bool>>,
        }
        type StdAtomicBool2 = std::sync::atomic::AtomicBool;
        impl PaneIo for FailingSink {
            fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
                Ok(Box::new(std::io::empty()))
            }
            fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
                Ok(Box::new(std::io::sink()))
            }
            fn resize(&self, _c: u16, _r: u16) -> Result<(), String> {
                Ok(())
            }
            fn wait(&self) -> Result<i32, String> {
                Ok(0)
            }
            fn kill(&self, _budget: Duration) -> Result<(), String> {
                Ok(())
            }
            fn set_paused(&self, paused: bool) -> Result<(), String> {
                if self.fail.load(Ordering::Acquire) {
                    return Err("queue full".into());
                }
                self.sent.lock().unwrap().push(paused);
                Ok(())
            }
            fn pid(&self) -> Option<u32> {
                None
            }
            fn credential_scrub(&self) -> crate::terminal::pane_io::CredentialScrub {
                crate::terminal::pane_io::CredentialScrub::NoChildEnv
            }
            fn release(&self, _b: Duration) -> Result<(), String> {
                Ok(())
            }
        }

        let sink = Arc::new(FailingSink {
            fail: std::sync::atomic::AtomicBool::new(false),
            sent: Mutex::new(Vec::new()),
        });
        let io: Arc<dyn PaneIo> = sink.clone();
        let wf = WireFlow::new(io);

        wf.set_gate_paused(true); // delivered
        assert!(wf.wire_paused());

        // The resume is refused: it must NOT be recorded as sent.
        sink.fail.store(true, Ordering::Release);
        wf.set_gate_paused(false);
        assert!(
            wf.wire_paused(),
            "a refused resume must leave the recorded state paused, so it can be retried"
        );

        // The next edge re-sends it rather than early-returning on "no edge".
        sink.fail.store(false, Ordering::Release);
        wf.set_hidden(true);
        wf.set_hidden(false);
        assert!(!wf.wire_paused());
        assert_eq!(
            *sink.sent.lock().unwrap(),
            vec![true, false],
            "the resume reached the wire on the next edge"
        );
    }

    /// The resume edge is driven from the session: an ack that brings the gap
    /// under the low watermark, a flow-control reset, and leaving `focused`
    /// each lift a gate pause; going `unwatched` pauses the wire and coming
    /// back to `focused` resumes it.
    #[test]
    fn session_drives_the_wire_from_ack_reset_and_tier() {
        let rec = Arc::new(PauseRecorder(Mutex::new(Vec::new())));
        let io: Arc<dyn PaneIo> = rec.clone();
        // Field assignment, not `TerminalSession { .., ..session }`: a
        // functional update MOVES out of the base, which `TerminalSession`
        // forbids because it implements `Drop`. Assigning the field drops the
        // old `WireFlow` in place and leaves the rest of the session intact.
        let mut session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.wire_flow = Arc::new(WireFlow::new(io));
        let session = session;
        let frames = || rec.0.lock().unwrap().clone();

        // Gate pause (as the reader thread would set it), then an ack that
        // leaves the gap ABOVE the low watermark changes nothing…
        session.wire_flow.set_gate_paused(true);
        session
            .bytes_sent
            .store(FLOW_HIGH_WATERMARK + 10, Ordering::Relaxed);
        session.ack(10);
        assert_eq!(frames(), vec![true]);
        // …and one that brings it under the low watermark resumes the wire.
        session.ack(FLOW_HIGH_WATERMARK - FLOW_LOW_WATERMARK);
        assert_eq!(frames(), vec![true, false]);

        // A flow-control reset also resumes.
        session.wire_flow.set_gate_paused(true);
        session.reset_flow_control();
        assert_eq!(frames(), vec![true, false, true, false]);

        // Tiering: unwatched pauses; focused resumes.
        session.set_visibility("main", VisibilityTier::Unwatched);
        assert!(session.wire_flow.wire_paused());
        session.set_visibility("main", VisibilityTier::Background);
        assert!(
            !session.wire_flow.wire_paused(),
            "background keeps the wire open — the page tap still tracks state from it"
        );
        session.set_visibility("main", VisibilityTier::Focused);
        assert_eq!(frames(), vec![true, false, true, false, true, false]);

        // Leaving focused drops a gate pause that nothing would ack away.
        session.wire_flow.set_gate_paused(true);
        session.set_visibility("main", VisibilityTier::Background);
        assert!(!session.wire_flow.wire_paused());
    }

    /// Phase 2 (A5): the session's debug hold drives the wire through
    /// `WireFlow`, reports the state last sent, and survives the paths that
    /// lift a GATE pause (ack / reset / tier) — only releasing the hold lifts
    /// it.
    #[test]
    fn session_wire_hold_pauses_until_released() {
        let rec = Arc::new(PauseRecorder(Mutex::new(Vec::new())));
        let io: Arc<dyn PaneIo> = rec.clone();
        let mut session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.wire_flow = Arc::new(WireFlow::new(io));
        let session = session;

        assert!(session.set_wire_held(true));
        session.reset_flow_control();
        session.set_visibility("main", VisibilityTier::Focused);
        assert!(
            session.wire_flow.wire_paused(),
            "a reset must not lift the hold"
        );
        assert!(!session.set_wire_held(false));
        assert_eq!(*rec.0.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn pinned_session_id_accessor_reports_the_spawn_time_pin() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        assert_eq!(session.pinned_session_id(), "test-pinned-session");
    }

    /// The spawn-time record is stamped with the launched CLI's provider only
    /// when that CLI takes the pinned id; a read-back CLI records nothing.
    #[test]
    fn spawn_record_provider_follows_the_launched_profile_identity() {
        use qontinui_runner_lib::cli_profile::{claude, codex, profile_for_program};
        assert_eq!(
            TerminalSession::spawn_record_provider(None),
            Some(claude::ID)
        );
        assert_eq!(
            TerminalSession::spawn_record_provider(profile_for_program("claude")),
            Some(claude::ID)
        );
        assert_eq!(
            TerminalSession::spawn_record_provider(profile_for_program("/usr/bin/codex")),
            None,
            "codex mints its own id; the pin is never its session id"
        );
        assert!(profile_for_program("codex").is_some_and(|p| p.id == codex::ID));
    }

    #[test]
    fn apply_identity_seam_helpers_never_mutate_argv() {
        // The seam is env-only by contract: adopting an id must never inject or
        // rewrite argv. Guard the read path used by the seam.
        let before = claude_argv(&["--resume", "abc-123"]);
        let argv_before: Vec<String> = before
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        let _ = TerminalSession::explicit_session_id_from(&before);
        let argv_after: Vec<String> = before
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(argv_before, argv_after);
    }

    #[test]
    fn build_submit_payload_emits_paste_markers_and_bare_cr() {
        let payload = build_submit_payload("hello");
        assert_eq!(payload, b"\x1b[200~hello\x1b[201~\r");
    }

    #[test]
    fn build_submit_payload_handles_empty_message() {
        let payload = build_submit_payload("");
        assert_eq!(payload, b"\x1b[200~\x1b[201~\r");
    }

    // ---- Inbound prompt sanitization (2026-08-20 ci-nudge-dedup Phase 1) ----
    //
    // Every literal below is spelled out as raw bytes on purpose. Asserting
    // against `BRACKETED_PASTE_END` would re-derive the expectation from the
    // same constant the implementation uses and pin nothing.

    /// NEGATIVE CONTROL. An over-broad stripper (e.g. the outbound
    /// `terminal::strip_ansi`) fails this: colour codes and diffs are exactly
    /// what agents legitimately paste, and must survive byte-for-byte.
    #[test]
    fn sanitize_submit_body_leaves_sgr_and_unicode_untouched() {
        assert_eq!(
            sanitize_submit_body("\x1b[31mred\x1b[0m"),
            "\x1b[31mred\x1b[0m"
        );
        // A coloured diff with tabs, newlines and non-ASCII text.
        let diff = "\x1b[32m+\tnéw ✓\x1b[0m\n\x1b[31m-\told\x1b[0m\n";
        assert_eq!(sanitize_submit_body(diff), diff);
    }

    #[test]
    fn sanitize_submit_body_strips_control_bytes_but_keeps_whitespace() {
        // \x00 NUL, \x07 BEL, a bare ESC (not introducing a sequence), and
        // \u{85} (C1 NEL) are removed; \t \n \r survive.
        assert_eq!(
            sanitize_submit_body("a\u{0}b\u{7}c\u{1b}d\u{85}e\tf\ng\rh"),
            "abcde\tf\ng\rh"
        );
        // A dangling ESC at end-of-string has no successor at all.
        assert_eq!(sanitize_submit_body("tail\u{1b}"), "tail");
        // DEL is a control byte too.
        assert_eq!(sanitize_submit_body("x\u{7f}y"), "xy");
    }

    #[test]
    fn sanitize_submit_body_neutralizes_embedded_paste_end() {
        assert_eq!(sanitize_submit_body("a\x1b[201~b"), "a[201~b");
    }

    /// Stripping a control byte must not be able to *create* the end marker.
    /// `\x1b[2<NUL>01~` becomes `\x1b[201~` under a naive strip-then-scan
    /// implementation; the output invariant catches it.
    #[test]
    fn sanitize_submit_body_cannot_be_reconstituted_by_control_byte_removal() {
        assert_eq!(sanitize_submit_body("\x1b[2\u{0}01~"), "[201~");
    }

    // =======================================================================
    // PTY LIVENESS GATE -- the dead-write refusal (manual-test-loop iter 16)
    //
    // The defect these pin: `write` had NO liveness check, so a write to an
    // exited PTY succeeded at the OS layer and every surface above it reported
    // success -- HTTP `200 {"written":7}`, `terminal_write` `success:true` --
    // on a terminal whose own `/terminals` row said `isAlive:false`. That made
    // the entire `TERMINAL_EXITED` chain unreachable through those paths.
    //
    // `make_test_session` builds a fixture with `is_alive: false`, which is
    // exactly the dead-PTY condition; the live case flips the flag for the
    // duration of the write and restores it so `Drop` still skips `close()`.
    // =======================================================================

    /// `submit_prompt` writes to `self.writer` DIRECTLY rather than routing
    /// through `write`, so it does not inherit that gate and needs its own.
    /// Without it `POST /terminals/{id}/submit-prompt` and
    /// `send_message_to_worker` still answered green for a paste that reached
    /// no process -- the same defect, one function over.
    #[test]
    fn submit_prompt_to_an_exited_pty_is_refused_and_drops_the_bytes() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = make_test_session(buf.clone());
        assert!(!session.is_alive(), "fixture precondition: pty is dead");

        let err = session
            .submit_prompt("rm -rf /", PtyWriteCaller::Test)
            .expect_err("submit_prompt to an exited pty must be refused");

        assert!(err.starts_with(TERMINAL_EXITED), "got {err:?}");
        assert!(
            buf.lock().unwrap().is_empty(),
            "a refused submit must not put the paste block on the wire"
        );
    }

    /// NEGATIVE case. Two independent assertions, because a gate that returned
    /// the right error while still writing the bytes would be worse than none.
    #[test]
    fn write_to_an_exited_pty_is_refused_and_drops_the_bytes() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let session = make_test_session(buf.clone());
        assert!(!session.is_alive(), "fixture precondition: pty is dead");

        let err = session
            .write(b"rm -rf /\r", PtyWriteCaller::Test)
            .expect_err("a write to an exited pty must be refused, not silently accepted");

        assert!(
            err.starts_with(TERMINAL_EXITED),
            "the refusal must carry the typed code so `buildWriteFailure` can \
             classify it; got {err:?}"
        );
        assert!(
            err.contains("test"),
            "the refusal must name the terminal; got {err:?}"
        );
        assert!(
            buf.lock().unwrap().is_empty(),
            "a refused write must not reach the pty writer at all"
        );
    }

    /// POSITIVE case -- the gate must not break a live pane. Without this the
    /// negative test above is satisfied by a `write` that refuses everything.
    #[test]
    fn write_to_a_live_pty_still_reaches_the_writer() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let session = LiveTestSession::new(buf.clone());

        session
            .write(b"echo hi\r", PtyWriteCaller::Test)
            .expect("a write to a live pty must still succeed");

        assert_eq!(
            buf.lock().unwrap().as_slice(),
            b"echo hi\r",
            "the live write must land on the pty byte-for-byte"
        );
    }

    /// The write probe (plan `2026-09-20-remote-session-interactivity-…`, A1
    /// acceptance 2): against a LIVE session it answers `Ok`, puts no byte on
    /// the PTY, and leaves `last_input()` byte-identical — the phantom-turn
    /// guard. A zero-byte `write` fails the last two (it records a 0-byte
    /// `last_write` observation), which is why the probe is its own method.
    #[test]
    fn probe_writable_on_a_live_pty_writes_nothing_and_records_nothing() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let session = LiveTestSession::new(buf.clone());
        session
            .write(b"x", PtyWriteCaller::Test)
            .expect("seed one real write so last_input is non-empty");
        let before = format!("{:?}", session.last_input());
        let bytes_before = buf.lock().unwrap().len();

        session
            .probe_writable()
            .expect("a live pty must probe writable");

        assert_eq!(
            format!("{:?}", session.last_input()),
            before,
            "the probe must not touch last_input"
        );
        assert_eq!(buf.lock().unwrap().len(), bytes_before, "0 bytes written");

        // The falsifier: the rejected design (a zero-byte write) DOES move it.
        session
            .write(&[], PtyWriteCaller::Test)
            .expect("zero-byte write succeeds");
        assert_ne!(
            format!("{:?}", session.last_input()),
            before,
            "control: a zero-byte write records an observation — the probe must not be one"
        );
    }

    /// And against an exited session the probe refuses with the SAME typed
    /// code `write` does, recording nothing.
    #[test]
    fn probe_writable_on_an_exited_pty_is_terminal_exited() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let session = make_test_session(buf.clone());
        let before = format!("{:?}", session.last_input());
        let err = session
            .probe_writable()
            .expect_err("an exited pty must not probe writable");
        assert!(err.starts_with(TERMINAL_EXITED), "got {err:?}");
        assert_eq!(format!("{:?}", session.last_input()), before);
        assert!(buf.lock().unwrap().is_empty());
    }

    /// The exit code the waiter recorded must travel in the refusal, so a
    /// caller can tell a clean exit from a crash without a second round trip.
    #[test]
    fn the_refusal_reports_the_recorded_exit_code() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let session = make_test_session(buf);
        *session.exit_code.lock().unwrap() = Some(137);

        let err = session
            .write(b"x", PtyWriteCaller::Test)
            .expect_err("dead pty must refuse");

        assert!(
            err.contains("137"),
            "the refusal must report the recorded exit code; got {err:?}"
        );
    }

    /// The falsifiable core: assert what `submit_prompt` ACTUALLY writes to
    /// the PTY, not what the test-only `build_submit_payload` returns.
    #[test]
    fn submit_prompt_neutralizes_embedded_paste_end_marker() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        session
            .submit_prompt("before\x1b[201~after", PtyWriteCaller::Test)
            .expect("submit_prompt failed");
        let written = buf.lock().unwrap().clone();

        assert_eq!(written, b"\x1b[200~before[201~after\x1b[201~\r");

        // Count + position, stated independently of the equality above.
        let end_marker: &[u8] = b"\x1b[201~";
        let occurrences: Vec<usize> = written
            .windows(end_marker.len())
            .enumerate()
            .filter(|(_, w)| *w == end_marker)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            occurrences.len(),
            1,
            "exactly one paste-end marker expected, got {:?} in {:?}",
            occurrences,
            String::from_utf8_lossy(&written)
        );
        assert_eq!(
            occurrences[0],
            written.len() - end_marker.len() - 1,
            "the only paste-end marker must be the trailing terminator, \
             immediately before the bare CR"
        );
        assert!(written.starts_with(b"\x1b[200~"));
        assert!(written.ends_with(b"\r"));
    }

    #[test]
    fn submit_prompt_strips_control_bytes_from_the_body() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        session
            .submit_prompt("ok\u{0}\u{7}\u{1b}zdone", PtyWriteCaller::Test)
            .expect("submit_prompt failed");
        let written = buf.lock().unwrap().clone();
        // 'z' is not an escape introducer, so the ESC is a stray control byte.
        assert_eq!(written, b"\x1b[200~okzdone\x1b[201~\r");
    }

    /// `build_submit_payload` must go through the same choke point, or the
    /// test-only shape drifts from production again.
    #[test]
    fn build_submit_payload_shares_the_sanitizer_with_submit_prompt() {
        assert_eq!(
            build_submit_payload("x\x1b[201~y"),
            b"\x1b[200~x[201~y\x1b[201~\r"
        );

        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        session
            .submit_prompt("x\x1b[201~y", PtyWriteCaller::Test)
            .expect("submit_prompt failed");
        assert_eq!(
            buf.lock().unwrap().clone(),
            build_submit_payload("x\x1b[201~y")
        );
    }

    // ---- String-sequence terminators, the paste BEGIN marker, and an
    // honest wire-length report (post-merge follow-up to the sanitizer).

    /// NEGATIVE CONTROL, second form. The first one pins SGR (a `CSI`
    /// sequence, self-terminating). A **string** sequence is only well
    /// formed once terminated, and both of its terminators — `ST` and, for
    /// `OSC`, `BEL` — are bytes the control-character rule would otherwise
    /// remove. Dropping either leaves an unterminated sequence that eats
    /// whatever the terminal sees next.
    #[test]
    fn sanitize_submit_body_preserves_string_sequence_terminators() {
        // OSC 0 (window title) terminated by ST.
        let osc_st = "\x1b]0;build ok\x1b\\";
        assert_eq!(sanitize_submit_body(osc_st), osc_st);
        // The same sequence terminated by BEL, the xterm-legacy form.
        let osc_bel = "\x1b]0;build ok\x07";
        assert_eq!(sanitize_submit_body(osc_bel), osc_bel);
        // OSC 8 hyperlinks — what a modern build log actually carries.
        let link = "\x1b]8;;https://example.test\x1b\\click\x1b]8;;\x1b\\";
        assert_eq!(sanitize_submit_body(link), link);
        // DCS is a string sequence too.
        let dcs = "\x1bPq#0;2;0;0;0\x1b\\";
        assert_eq!(sanitize_submit_body(dcs), dcs);
    }

    /// BEL is load-bearing only *inside* a string sequence; on its own it is
    /// still a control byte, and the existing strip test stays true.
    #[test]
    fn sanitize_submit_body_still_strips_bel_outside_a_string_sequence() {
        assert_eq!(sanitize_submit_body("a\x07b"), "ab");
        // Terminated OSC, then a stray BEL: the first survives, the second
        // does not.
        assert_eq!(sanitize_submit_body("\x1b]0;t\x07x\x07y"), "\x1b]0;t\x07xy");
    }

    /// A string sequence the caller never closes would consume the paste END
    /// marker `paste_block` appends. It is closed with an `ST`.
    #[test]
    fn sanitize_submit_body_closes_a_dangling_string_sequence() {
        assert_eq!(
            sanitize_submit_body("\x1b]0;no terminator"),
            "\x1b]0;no terminator\x1b\\"
        );
        // Nothing is appended when the sequence is already closed...
        assert_eq!(sanitize_submit_body("\x1b]0;t\x1b\\"), "\x1b]0;t\x1b\\");
        // ...nor when a later escape sequence aborts it, as a real parser
        // treats an ESC arriving mid-string.
        assert_eq!(sanitize_submit_body("\x1b]0;t\x1b[0m"), "\x1b]0;t\x1b[0m");
    }

    /// Neutralizing a marker removes the `ESC` that introduced its `CSI` —
    /// and a `CSI` mid-string is what ends an open string sequence. Without
    /// undoing that transition, `ESC ] 0 ; ESC [ 2 0 1 ~` leaves the `OSC`
    /// open and it swallows the paste END marker `paste_block` appends.
    #[test]
    fn sanitize_submit_body_reopens_a_string_sequence_when_it_strips_the_csi() {
        assert_eq!(
            sanitize_submit_body("\x1b]0;\x1b[201~tail"),
            "\x1b]0;[201~tail\x1b\\"
        );
        // The same undo must not fire when no string sequence was open.
        assert_eq!(sanitize_submit_body("a\x1b[201~b"), "a[201~b");
    }

    /// An embedded BEGIN marker re-opens the paste block, so `paste_block`'s
    /// own END closes the INNER one and the terminal stays in paste mode for
    /// whatever the operator types next. Neutralized the same way as END.
    #[test]
    fn sanitize_submit_body_neutralizes_embedded_paste_begin() {
        assert_eq!(sanitize_submit_body("a\x1b[200~b"), "a[200~b");
        // And it cannot be reconstituted by control-byte removal either.
        assert_eq!(sanitize_submit_body("\x1b[2\u{0}00~"), "[200~");
    }

    /// The falsifiable core for the BEGIN rule: what `submit_prompt` writes.
    #[test]
    fn submit_prompt_neutralizes_embedded_paste_begin_marker() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        session
            .submit_prompt("before\x1b[200~after", PtyWriteCaller::Test)
            .expect("submit_prompt failed");
        let written = buf.lock().unwrap().clone();

        assert_eq!(written, b"\x1b[200~before[200~after\x1b[201~\r");

        let begin_marker: &[u8] = b"\x1b[200~";
        let occurrences: Vec<usize> = written
            .windows(begin_marker.len())
            .enumerate()
            .filter(|(_, w)| *w == begin_marker)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            occurrences,
            vec![0],
            "the only paste-begin marker must be the leading one, got {:?}",
            String::from_utf8_lossy(&written)
        );
    }

    /// An unterminated string sequence in the body must not be able to
    /// swallow the trailing paste END marker.
    #[test]
    fn submit_prompt_closes_a_dangling_string_sequence_before_the_end_marker() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        session
            .submit_prompt("\x1b]0;title", PtyWriteCaller::Test)
            .expect("submit_prompt failed");
        assert_eq!(
            buf.lock().unwrap().clone(),
            b"\x1b[200~\x1b]0;title\x1b\\\x1b[201~\r"
        );
    }

    /// Submit `message` through the production path and return both what
    /// `submit_prompt` REPORTED and what it actually put on the wire, so a
    /// test can assert the two against each other.
    fn submit_and_report(message: &str) -> (SubmitPayload, Vec<u8>) {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        let payload = session
            .submit_prompt(message, PtyWriteCaller::Test)
            .expect("submit_prompt failed");
        let written = buf.lock().unwrap().clone();
        (payload, written)
    }

    /// `bytes` is what the route reports to its caller. It must equal what
    /// `submit_prompt` really wrote — not `message.len() + framing`, which
    /// the sanitizer made wrong. The report now comes back FROM the write
    /// rather than from a parallel prediction of it, so this pins the number
    /// the route actually serves.
    #[test]
    fn submit_prompt_reports_the_bytes_actually_written() {
        for message in [
            "hello",
            "",
            "before\x1b[201~after",
            "ok\u{0}\u{7}\u{1b}zdone",
            "\x1b]0;title",
            "\x1b[31mred\x1b[0m",
        ] {
            let (info, written) = submit_and_report(message);
            assert_eq!(
                info.bytes,
                written.len(),
                "reported byte count disagrees with the PTY write for {:?}",
                message
            );
            assert_eq!(
                info.bytes,
                build_submit_payload(message).len(),
                "reported byte count disagrees with build_submit_payload for {:?}",
                message
            );
        }

        // The pre-sanitizer formula is genuinely wrong now, so the equality
        // above is not a tautology: the neutralizer drops the embedded
        // marker's ESC, one byte the old `message.len() + 13` still counted.
        assert_eq!(submit_and_report("before\x1b[201~after").0.bytes, 29);
        assert_eq!("before\x1b[201~after".len() + 13, 30);
    }

    /// A caller whose message was altered is told so.
    #[test]
    fn submit_prompt_flags_only_an_altered_body() {
        assert!(!submit_and_report("plain text").0.sanitized);
        assert!(!submit_and_report("\x1b[31mred\x1b[0m").0.sanitized);
        assert!(!submit_and_report("").0.sanitized);
        assert!(submit_and_report("a\x1b[201~b").0.sanitized);
        assert!(submit_and_report("a\x1b[200~b").0.sanitized);
        assert!(submit_and_report("nul\u{0}here").0.sanitized);
        // Same length in and out — the dangling OSC gains a two-byte ST
        // while two NULs are dropped — so only comparing content catches it.
        let (info, _) = submit_and_report("\x1b]a\u{0}\u{0}");
        assert_eq!(info.bytes, 18);
        assert!(info.sanitized);
    }

    // ---- Post-merge follow-up: `BEL` closes an `OSC` and nothing else, and
    // a rewrite of the body is reported to every producer, not just the one
    // that asks.

    /// `BEL` is `OSC`'s terminator — and `OSC`'s alone. `DCS` / `SOS` / `PM`
    /// / `APC` end at `ST`, so treating a `BEL` inside one of them as a
    /// terminator skips the closing `ST` and hands the terminal an
    /// unterminated sequence that swallows the paste END marker: exactly the
    /// failure the terminator rule was added to prevent, reintroduced by the
    /// fix for it. Asserted as literal bytes, and the `ST` is appended
    /// *after* the preserved `BEL`, so the payload is never truncated.
    #[test]
    fn sanitize_submit_body_bel_terminates_osc_only() {
        // DCS. `\x1bP` opens, `\x07` is payload, so an `ST` must close it.
        assert_eq!(sanitize_submit_body("\x1bPdata\x07"), "\x1bPdata\x07\x1b\\");
        // SOS, PM, APC — same rule.
        assert_eq!(sanitize_submit_body("\x1bXs\x07"), "\x1bXs\x07\x1b\\");
        assert_eq!(sanitize_submit_body("\x1b^p\x07"), "\x1b^p\x07\x1b\\");
        assert_eq!(sanitize_submit_body("\x1b_a\x07"), "\x1b_a\x07\x1b\\");
        // OSC is the one that really is closed by BEL, so it gains nothing.
        assert_eq!(sanitize_submit_body("\x1b]0;t\x07"), "\x1b]0;t\x07");
        // A BEL inside a DCS does not end it, so a LATER BEL is still inside
        // the sequence and is still preserved rather than stripped.
        assert_eq!(
            sanitize_submit_body("\x1bPa\x07b\x07"),
            "\x1bPa\x07b\x07\x1b\\"
        );
        // ...whereas after an OSC's BEL the sequence is closed, so the next
        // BEL is an ordinary control byte again.
        assert_eq!(sanitize_submit_body("\x1b]a\x07b\x07"), "\x1b]a\x07b");
    }

    /// The falsifiable core for the rule above: what `submit_prompt` writes.
    /// A `DCS` closed only by a `BEL` must still not eat the END marker.
    #[test]
    fn submit_prompt_closes_a_bel_terminated_dcs_before_the_end_marker() {
        let (_, written) = submit_and_report("\x1bPq#0\x07");
        assert_eq!(written, b"\x1b[200~\x1bPq#0\x07\x1b\\\x1b[201~\r");
    }

    /// `changed` is defined by comparison, the counters by the rules that
    /// fire. Nothing forces them to agree — a rule that rewrites without
    /// counting itself would make the log say "nothing happened" while the
    /// route says otherwise — so pin them together over the whole corpus of
    /// shapes the other tests use.
    #[test]
    fn report_counters_agree_with_the_changed_flag() {
        for message in [
            "",
            "plain text",
            "\x1b[31mred\x1b[0m",
            "\x1b]0;t\x1b\\",
            "\x1b]0;t\x07",
            "\x1bPq#0;2;0;0;0\x1b\\",
            "a\x1b[201~b",
            "a\x1b[200~b",
            "\x1b[2\u{0}01~",
            "nul\u{0}here",
            "tail\x1b",
            "\x1b]0;no terminator",
            "\x1b]0;\x1b[201~tail",
            "\x1bPdata\x07",
            "\x1b]a\u{0}\u{0}",
            "x\u{7f}y\u{85}z",
        ] {
            let report = sanitize_submit_body_reporting(message);
            let counted = report.paste_markers_neutralized > 0
                || report.control_bytes_removed > 0
                || report.dangling_sequence_closed;
            assert_eq!(
                report.changed,
                counted,
                "changed={} but counters say {} for {:?} (markers {}, controls {}, dangling {})",
                report.changed,
                counted,
                message,
                report.paste_markers_neutralized,
                report.control_bytes_removed,
                report.dangling_sequence_closed,
            );
        }
    }

    /// The counters are what the operator reads in the log, so they have to
    /// be right, not merely non-zero.
    #[test]
    fn report_counts_what_each_rule_removed() {
        let end = sanitize_submit_body_reporting("a\x1b[201~b\x1b[200~c");
        assert_eq!(end.paste_markers_neutralized, 2);
        assert_eq!(end.control_bytes_removed, 0);
        assert!(!end.dangling_sequence_closed);
        assert_eq!(end.body, "a[201~b[200~c");

        // Three dropped control bytes: NUL, DEL, and the bare ESC — `z` is
        // not an introducer, so that ESC is a stray control byte and the
        // `z` itself survives as ordinary text.
        let controls = sanitize_submit_body_reporting("a\u{0}b\u{7f}c\x1bzd");
        assert_eq!(controls.control_bytes_removed, 3);
        assert_eq!(controls.paste_markers_neutralized, 0);
        assert_eq!(controls.body, "abczd");

        let dangling = sanitize_submit_body_reporting("\x1b]0;t");
        assert!(dangling.dangling_sequence_closed);
        assert_eq!(dangling.control_bytes_removed, 0);
        assert_eq!(dangling.body, "\x1b]0;t\x1b\\");

        let clean = sanitize_submit_body_reporting("\x1b[31mred\x1b[0m");
        assert!(!clean.changed);
        assert_eq!(clean.paste_markers_neutralized, 0);
        assert_eq!(clean.control_bytes_removed, 0);
        assert!(!clean.dangling_sequence_closed);
    }

    /// `submit_prompt` now frames an already-sanitized body rather than
    /// handing the raw message to `paste_block`, so `paste_block_from_body`
    /// is on the production write path and its framing has to be pinned in
    /// its own right.
    ///
    /// Asserted as LITERAL bytes. Asserting it against `paste_block` instead
    /// would restate that function's definition — `paste_block` *is*
    /// `paste_block_from_body(&sanitize_submit_body(m))` — and could not
    /// fail for any input or any future edit to either half.
    #[test]
    fn paste_block_from_body_frames_a_body_verbatim() {
        assert_eq!(paste_block_from_body(""), b"\x1b[200~\x1b[201~");
        assert_eq!(paste_block_from_body("hello"), b"\x1b[200~hello\x1b[201~");
        // It neutralizes nothing of its own — the body arrives sanitized, so
        // what it is handed is what it wraps.
        assert_eq!(
            paste_block_from_body("x[201~y"),
            b"\x1b[200~x[201~y\x1b[201~"
        );
        assert_eq!(
            paste_block_from_body("\x1bPq#0\x07\x1b\\"),
            b"\x1b[200~\x1bPq#0\x07\x1b\\\x1b[201~"
        );
    }

    /// And the production write really does go through that half: what
    /// `submit_prompt` puts on the wire still equals `build_submit_payload`,
    /// which reaches the same framing via `paste_block`.
    #[test]
    fn submit_prompt_write_still_matches_build_submit_payload() {
        for message in [
            "hello",
            "",
            "before\x1b[201~after",
            "\x1b]0;title",
            "\x1bPdata\x07",
            "ok\u{0}\u{7}\x1bzdone",
        ] {
            let (_, written) = submit_and_report(message);
            assert_eq!(
                written,
                build_submit_payload(message),
                "PTY write disagrees with build_submit_payload for {:?}",
                message
            );
        }
    }

    /// Writes its first `ok_writes` calls, then fails every write.
    struct FailingAfter {
        buf: Arc<Mutex<Vec<u8>>>,
        ok_writes: usize,
        partial_first: bool,
    }

    impl Write for FailingAfter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if self.ok_writes == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "pty gone",
                ));
            }
            self.ok_writes -= 1;
            // Optionally accept only part of the first buffer, so the next
            // call (which fails) leaves a fragment behind.
            let n = if self.partial_first {
                data.len().min(3)
            } else {
                data.len()
            };
            self.partial_first = false;
            self.buf.lock().unwrap().extend_from_slice(&data[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn session_failing_after(
        ok_writes: usize,
        partial_first: bool,
    ) -> (LiveTestSession, Arc<Mutex<Vec<u8>>>) {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        *session.writer.lock().unwrap() = Box::new(FailingAfter {
            buf: buf.clone(),
            ok_writes,
            partial_first,
        });
        (session, buf)
    }

    /// The review send's "the text may already be in the input box": a CR
    /// that fails after the paste landed, or a paste that broke part-way, is
    /// tagged [`PROMPT_PARTIALLY_WRITTEN`]; a paste that wrote nothing is not.
    #[test]
    fn submit_prompt_tags_a_failure_after_bytes_reached_the_pty() {
        let (paste_only, buf) = session_failing_after(1, false);
        let err = paste_only
            .submit_prompt("hello", PtyWriteCaller::Test)
            .expect_err("the CR fails");
        assert!(err.starts_with(PROMPT_PARTIALLY_WRITTEN), "got {err:?}");
        assert_eq!(buf.lock().unwrap().as_slice(), b"\x1b[200~hello\x1b[201~");

        let (fragment, buf) = session_failing_after(1, true);
        let err = fragment
            .submit_prompt("hello", PtyWriteCaller::Test)
            .expect_err("the paste breaks part-way");
        assert!(err.starts_with(PROMPT_PARTIALLY_WRITTEN), "got {err:?}");
        assert_eq!(buf.lock().unwrap().len(), 3);

        let (nothing, buf) = session_failing_after(0, false);
        let err = nothing
            .submit_prompt("hello", PtyWriteCaller::Test)
            .expect_err("the paste fails at once");
        assert!(!err.starts_with(PROMPT_PARTIALLY_WRITTEN), "got {err:?}");
        assert!(buf.lock().unwrap().is_empty());
    }

    #[test]
    fn submit_prompt_writes_bracketed_paste_then_bare_cr() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        session
            .submit_prompt("hello", PtyWriteCaller::Test)
            .expect("submit_prompt failed");
        let written = buf.lock().unwrap().clone();
        assert_eq!(written, b"\x1b[200~hello\x1b[201~\r");
    }

    /// The review send bar's "insert without sending": the same neutralized
    /// paste block `submit_prompt` writes, and NO submitting CR — the text is a
    /// draft in the TUI's input box, not a turn.
    #[test]
    fn insert_prompt_writes_the_neutralized_paste_block_and_no_cr() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        let payload = session
            .insert_prompt("a\x1b[201~b", PtyWriteCaller::ReviewNotes)
            .expect("insert_prompt failed");
        let written = buf.lock().unwrap().clone();
        assert_eq!(written, b"\x1b[200~a[201~b\x1b[201~");
        assert_eq!(payload.bytes, written.len());
        assert!(payload.sanitized, "the embedded paste END was neutralized");
    }

    /// Phase 80 of plan `2026-10-28-one-session-lifecycle-authority` (its
    /// Gate): a runner-inserted draft reads `Draft` through the session's own
    /// funnel — the review notes' insert (`mcp/session_review.rs`,
    /// `ReviewNotes`) is the caller — and lands in its own slot, not in
    /// `last_submit` as an unsubmitted turn did before. A submit then clears it.
    #[test]
    fn a_runner_inserted_draft_reads_draft_through_the_funnel() {
        use super::super::input_funnel::{DraftSource, PaneDraftState};
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf);
        session
            .insert_prompt("review note", PtyWriteCaller::ReviewNotes)
            .expect("insert_prompt failed");
        match session.draft_state() {
            PaneDraftState::Draft { source, caller, .. } => {
                assert_eq!(source, DraftSource::Inserted);
                assert_eq!(caller, PtyWriteCaller::ReviewNotes);
            }
            other => panic!("a runner-inserted draft must read Draft, got {other:?}"),
        }
        let slots = session.last_input();
        assert!(slots.last_submit.is_none(), "an insert is not a submit");
        assert_eq!(
            slots.last_insert.as_ref().map(|o| o.caller.clone()),
            Some(PtyWriteCaller::ReviewNotes)
        );
        assert_eq!(
            slots.latest().map(|o| o.caller.clone()),
            Some(PtyWriteCaller::ReviewNotes),
            "an insert is still input to the phantom-turn detector"
        );

        session
            .submit_prompt("go", PtyWriteCaller::WorkerSession)
            .expect("submit_prompt failed");
        assert_eq!(session.draft_state(), PaneDraftState::NoDraft);
        let history: Vec<_> = session
            .input_funnel()
            .history()
            .map(|r| r.caller.clone())
            .collect();
        // The submit is two events: its paste (folded as an insert) and its
        // CR (folded as the submit, once written).
        assert_eq!(
            history,
            vec![
                PtyWriteCaller::ReviewNotes,
                PtyWriteCaller::WorkerSession,
                PtyWriteCaller::WorkerSession
            ]
        );
    }

    /// Only the local spawn path marks a pane's funnel observed-from-spawn.
    /// `spawn_with_io` — the path an adopted PTY-holder pane and a remote
    /// mirror take alone — must not, or those panes would read "nobody
    /// wrote" over input this process never saw. A full spawn needs an
    /// `AppHandle`, so this pins the call sites in the source instead.
    #[test]
    fn only_the_local_spawn_path_marks_the_funnel() {
        let src = include_str!("session.rs");
        let call = concat!("session.mark_input_funnel_", "observed_from_spawn();");
        // `spawn(` and `spawn_with_io(` cannot prefix-match each other.
        let spawn_at = src.find("    pub fn spawn(").expect("spawn");
        let with_io_at = src
            .find("    pub fn spawn_with_io(")
            .expect("spawn_with_io");
        assert!(
            spawn_at < with_io_at,
            "spawn is defined before spawn_with_io"
        );
        // Production code only: fixtures below call the mark by hand.
        let tests_at = src.find("pub(crate) mod tests {").expect("tests module");
        let hits: Vec<usize> = src
            .match_indices(call)
            .map(|(i, _)| i)
            .filter(|&i| i < tests_at)
            .collect();
        assert_eq!(hits.len(), 1, "exactly one production mark call");
        assert!(
            hits[0] > spawn_at && hits[0] < with_io_at,
            "the mark is in `spawn`, not `spawn_with_io`"
        );
    }

    /// A pane this process did not observe from its spawn (the fixture, like
    /// an adopted holder pane, skips the spawn path's mark) answers UNKNOWN
    /// for its writers, never "nobody wrote"; the local spawn path's mark
    /// makes it answerable.
    #[test]
    fn the_funnel_is_unknown_until_the_spawn_path_marks_it() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        assert_eq!(session.input_funnel().written_only_by_creator(), None);

        let session = LiveTestSession::new(buf);
        session.mark_input_funnel_observed_from_spawn();
        session
            .write(b"claude\r", PtyWriteCaller::HttpCreateInitialCommand)
            .expect("write failed");
        session
            .write(b"\x1b[I", PtyWriteCaller::TauriTerminalWrite)
            .expect("write failed");
        assert_eq!(session.input_funnel().written_only_by_creator(), Some(true));
        session
            .write(b"x", PtyWriteCaller::TauriTerminalWrite)
            .expect("write failed");
        assert_eq!(
            session.input_funnel().written_only_by_creator(),
            Some(false)
        );
    }

    /// The insert shares submit's liveness gate: nothing reaches a dead PTY.
    #[test]
    fn insert_prompt_to_an_exited_pty_is_refused_and_drops_the_bytes() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = make_test_session(buf.clone());
        let err = session
            .insert_prompt("draft", PtyWriteCaller::ReviewNotes)
            .expect_err("insert_prompt to an exited pty must be refused");
        assert!(err.starts_with(TERMINAL_EXITED), "got {err:?}");
        assert!(buf.lock().unwrap().is_empty());
    }

    #[test]
    fn submit_prompt_does_not_emit_lf() {
        // Regression guard: the Phase 6 §6 bug was that send_user_message
        // sent CR-LF, and Claude Code's bracketed-paste handler ate the
        // LF as the paste-block terminator instead of submitting. The
        // submit byte must be a bare CR; no LF anywhere in the output.
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        session
            .submit_prompt("line1 line2", PtyWriteCaller::Test)
            .expect("submit_prompt failed");
        let written = buf.lock().unwrap().clone();
        assert!(
            !written.contains(&b'\n'),
            "submit_prompt must not emit LF bytes; got {:?}",
            written
        );
    }

    // ---- PTY-write attribution (plan
    // `2026-09-15-runner-policy-injection-off-sessionstart-hook-channel`
    // Phase 2) ----------------------------------------------------------------

    /// Run `f` under a scoped fmt subscriber at `level` and return everything
    /// it logged. Scoped (`with_default`), not global: the harness runs tests
    /// in parallel and a global subscriber can be installed once per process.
    ///
    /// Two guards against tracing's PROCESS-GLOBAL callsite caches, which a
    /// scoped subscriber does not escape: a callsite's `Interest` and the
    /// global max level are recomputed whenever any dispatcher registers, and
    /// capture tests at different levels racing each other measurably lost a
    /// whole log (an empty capture) under a parallel run. So the captures
    /// here run one at a time, and each rebuilds the interest cache once its
    /// own subscriber is the thread default, before `f` logs anything.
    ///
    /// Those two guards narrow the race but cannot close it: any OTHER test in
    /// the binary that logs or builds a dispatcher still touches the same
    /// caches, and a whole capture was observed lost once again in a wide
    /// parallel run. So a capture that came back COMPLETELY empty is re-run (up to
    /// `CAPTURE_ATTEMPTS` times) — a subscriber that received not one byte
    /// is the race's signature, never a meaningful result for a caller that
    /// expects output. A caller asserting ABSENCE is unaffected: an empty
    /// capture stays empty on every attempt.
    fn capture_logs(level: tracing::Level, f: impl Fn()) -> String {
        const CAPTURE_ATTEMPTS: usize = 5;
        let mut logs = String::new();
        for _ in 0..CAPTURE_ATTEMPTS {
            logs = capture_logs_once(level, &f);
            if !logs.is_empty() {
                break;
            }
        }
        logs
    }

    /// One attempt of [`capture_logs`].
    fn capture_logs_once(level: tracing::Level, f: &impl Fn()) -> String {
        static CAPTURE_SERIAL: Mutex<()> = Mutex::new(());
        let _serial = CAPTURE_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);
        impl Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
            type Writer = Captured;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }
        let sink = Captured::default();
        let buf = sink.0.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink)
            .with_ansi(false)
            .with_max_level(level)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            f()
        });
        let bytes = buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Every production producer, so the per-producer tests below cannot
    /// silently skip a variant added later without touching this list.
    fn every_production_caller() -> Vec<PtyWriteCaller> {
        vec![
            PtyWriteCaller::HttpSubmitPrompt,
            PtyWriteCaller::LoopingAgentNudge,
            PtyWriteCaller::AccountMigration,
            PtyWriteCaller::SessionMessagePoller,
            PtyWriteCaller::AutoResponse {
                rule_id: "rule-7".to_string(),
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
            PtyWriteCaller::RemoteTerminalInput(Default::default()),
            PtyWriteCaller::HttpWrite,
            PtyWriteCaller::WebSocketInput,
            PtyWriteCaller::PtyTransport,
            PtyWriteCaller::ClaudeCliTransport,
            PtyWriteCaller::LaunchInitialCommand,
            PtyWriteCaller::HttpCreateInitialCommand,
            PtyWriteCaller::StewardLaunchCommand,
            PtyWriteCaller::GracefulExit,
            PtyWriteCaller::FinishTakenBack,
        ]
    }

    /// Tags are spelled out literally: deriving them from `tag()` would
    /// restate the implementation. Also pins that they are pairwise distinct —
    /// two producers sharing a tag is the attribution failure itself.
    #[test]
    fn every_producer_has_a_distinct_literal_tag() {
        let tags: Vec<String> = every_production_caller()
            .iter()
            .map(|c| c.tag().into_owned())
            .collect();
        assert_eq!(
            tags,
            vec![
                "http_submit_prompt",
                "looping_agent_nudge",
                "account_migration",
                "session_message_poller",
                "auto_response:rule-7",
                "worker_session",
                "review_notes",
                "tauri_terminal_write",
                "tauri_operator_action",
                "tauri_auto_approve",
                "tauri_launch",
                "tauri_ui_bridge_action",
                "tauri_terminal_write_unspecified",
                "tauri_invoke_proxy",
                "remote_terminal_input",
                "http_write",
                "websocket_input",
                "pty_transport",
                "claude_cli_transport",
                "launch_initial_command",
                "http_create_initial_command",
                "steward_launch_command",
                "graceful_exit",
                "finish_taken_back",
            ]
        );
        let distinct: BTreeSet<&String> = tags.iter().collect();
        assert_eq!(distinct.len(), tags.len(), "duplicate tag in {tags:?}");
    }

    /// The unconditional `info!` inside `submit_prompt`: for EVERY producer,
    /// the tag, byte count and keyed hash reach the line — for an unaltered body,
    /// which the older rewrite-only warn never logged at all.
    #[test]
    fn submit_prompt_logs_every_callers_tag_with_length_and_hash() {
        for caller in every_production_caller() {
            let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
            let session = LiveTestSession::new(buf);
            let tag = caller.tag().into_owned();
            let logs = capture_logs(tracing::Level::INFO, || {
                session
                    .submit_prompt("hello", caller.clone())
                    .expect("submit_prompt failed");
            });
            let line = logs
                .lines()
                .find(|l| l.contains("terminal submit_prompt"))
                .unwrap_or_else(|| panic!("no submit_prompt line for {tag}; logs: {logs:?}"));
            assert!(line.contains(&format!("caller={tag}")), "{line:?}");
            assert!(line.contains("body_bytes=5"), "{line:?}");
            assert!(
                line.contains(&format!("body_hmac_8={}", short_body_hash("hello"))),
                "{line:?}"
            );
        }
    }

    /// The body hash is 8 lower-hex chars, stable for one body within the
    /// process, distinct across bodies, and KEYED: it is not the plain sha256
    /// prefix a dictionary over short bodies could reverse.
    #[test]
    fn short_body_hash_is_a_keyed_eight_hex_prefix() {
        let h = short_body_hash("yes");
        assert_eq!(h.len(), 8);
        assert!(h
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(h, short_body_hash("yes"), "stable within the process");
        assert_ne!(h, short_body_hash("no"));
        use sha2::{Digest, Sha256};
        let unkeyed = hex::encode(&Sha256::digest(b"yes")[..4]);
        assert_ne!(h, unkeyed, "must not be the unkeyed sha256 prefix");
    }

    /// The redaction half: the body itself must never reach the log.
    #[test]
    fn submit_prompt_log_never_carries_the_body() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf);
        let logs = capture_logs(tracing::Level::TRACE, || {
            session
                .submit_prompt("hunter2-secret-body", PtyWriteCaller::HttpSubmitPrompt)
                .expect("submit_prompt failed");
        });
        assert!(logs.contains("caller=http_submit_prompt"), "{logs:?}");
        assert!(
            !logs.contains("hunter2"),
            "body leaked into the log: {logs:?}"
        );
    }

    /// `write` logs the tag at DEBUG, for every producer — and at INFO emits
    /// nothing, because an info line per keystroke would flood the log.
    #[test]
    fn write_logs_every_callers_tag_at_debug_only() {
        for caller in every_production_caller() {
            let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
            let session = LiveTestSession::new(buf);
            let tag = caller.tag().into_owned();
            let at_debug = capture_logs(tracing::Level::DEBUG, || {
                session.write(b"k", caller.clone()).expect("write failed");
            });
            assert!(
                at_debug
                    .lines()
                    .any(|l| l.contains("terminal pty write")
                        && l.contains(&format!("caller={tag}"))),
                "no debug write line for {tag}; logs: {at_debug:?}"
            );
            let at_info = capture_logs(tracing::Level::INFO, || {
                session.write(b"k", caller.clone()).expect("write failed");
            });
            assert!(
                !at_info.contains("terminal pty write"),
                "write must not log at info; got {at_info:?}"
            );
        }
    }

    /// The slots Phase 3 reads: each choke point fills its own, and `latest`
    /// picks whichever happened last.
    #[test]
    fn write_and_submit_update_their_own_last_input_slots() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf);
        assert!(
            session.last_input().latest().is_none(),
            "fresh session has no input"
        );

        let before = Instant::now();
        session
            .write(b"abc", PtyWriteCaller::TauriTerminalWrite)
            .expect("write failed");
        let slots = session.last_input();
        let w = slots.last_write.as_ref().expect("write slot must be set");
        assert_eq!(w.caller, PtyWriteCaller::TauriTerminalWrite);
        assert_eq!(w.bytes, 3);
        assert!(w.at >= before);
        assert!(slots.last_submit.is_none());
        assert_eq!(
            slots.latest().map(|o| o.caller.clone()),
            Some(PtyWriteCaller::TauriTerminalWrite)
        );

        session
            .submit_prompt("hi", PtyWriteCaller::WorkerSession)
            .expect("submit_prompt failed");
        let slots = session.last_input();
        let s = slots.last_submit.as_ref().expect("submit slot must be set");
        assert_eq!(s.caller, PtyWriteCaller::WorkerSession);
        // The paste block: begin marker + body + end marker.
        assert_eq!(s.bytes, b"\x1b[200~hi\x1b[201~".len());
        assert_eq!(
            slots.last_write.as_ref().map(|o| o.caller.clone()),
            Some(PtyWriteCaller::TauriTerminalWrite),
            "a submit must not overwrite the write slot"
        );
        assert_eq!(
            slots.latest().map(|o| o.caller.clone()),
            Some(PtyWriteCaller::WorkerSession)
        );
    }

    /// Emulator replies are classified as NOT input, whole chunks only.
    #[test]
    fn terminal_control_responses_are_classified_as_non_input() {
        for reply in [
            &b"\x1b[I"[..],
            b"\x1b[O",
            b"\x1b[?1;2c",
            b"\x1b[>0;276;0c",
            b"\x1b[=0c",
            b"\x1b[0n",
            b"\x1b[24;80R",
            b"\x1b[?24;80;1R",
            b"\x1b[?2004;1$y",
            b"\x1b[12;2$y",
            b"\x1b[8;50;200t",
            b"\x1b[?1u",
            // The pointer passes by, once with Ctrl held.
            b"\x1b[<35;10;5M",
            b"\x1b[<51;10;5M\x1b[<35;11;5M",
            b"\x1b]11;rgb:0000/0000/0000\x07",
            b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\",
            b"\x1bP1$r0m\x1b\\",
            b"\x1bP1+r544e=787465726d\x1b\\",
            // A startup burst: several replies in one chunk.
            b"\x1b[?1;2c\x1b[I\x1b[24;80R\x1b]11;rgb:1/2/3\x07",
        ] {
            assert!(
                is_terminal_control_response(reply),
                "{:?} should be a reply",
                String::from_utf8_lossy(reply)
            );
        }
        for input in [
            &b""[..],
            b"is",
            b"\r",
            b"\x1b",
            b"\x1b[A",
            b"\x1b[1;5C",
            b"\x1b[15~",
            b"\x1b[H",
            b"\x1b[Z",
            b"\x1b[200~is\x1b[201~",
            b"\x1b[<0;10;5M",
            b"\x1b[<0;10;5m",
            b"\x1b[<32;10;5M",
            b"\x1b[<64;10;5M",
            b"\x1b[<35;10;5M\x1b[<0;10;5M",
            b"\x1b[35;10;5M",
            b"\x1b[5R",
            b"\x1b[97;5u",
            b"\x1b[2004y",
            b"\x1bOP",
            b"\x1b[I is",
            b"\x1b[Iis",
            b"\x1b[?1;2",
            b"\x1b]11;rgb:0/0/0",
        ] {
            assert!(
                !is_terminal_control_response(input),
                "{:?} should be input",
                String::from_utf8_lossy(input)
            );
        }
    }

    /// A reply chunk lands in `last_control_response` and never in
    /// `last_write`, so `latest()` — what the phantom-turn detector reads —
    /// does not see it; a real keystroke still does.
    #[test]
    fn emulator_replies_do_not_update_the_input_slots() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        session
            .write(b"\x1b[?1;2c\x1b[I", PtyWriteCaller::TauriTerminalWrite)
            .expect("write failed");
        let slots = session.last_input();
        assert!(slots.last_write.is_none());
        assert!(slots.latest().is_none(), "a reply is not input");
        let r = slots
            .last_control_response
            .as_ref()
            .expect("the reply is still recorded");
        assert_eq!(r.bytes, b"\x1b[?1;2c\x1b[I".len());
        // The bytes still reached the PTY unchanged.
        assert_eq!(buf.lock().unwrap().as_slice(), b"\x1b[?1;2c\x1b[I");

        session
            .write(b"x", PtyWriteCaller::TauriTerminalWrite)
            .expect("write failed");
        assert_eq!(session.last_input().latest().map(|o| o.bytes), Some(1));
    }

    /// A REFUSED write put nothing on the wire, so it must not read as input —
    /// otherwise a dead pane's rejected keystroke would mask a phantom turn.
    #[test]
    fn a_refused_write_leaves_the_last_input_slots_empty() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = make_test_session(buf);
        let _ = session.write(b"x", PtyWriteCaller::HttpWrite);
        let _ = session.submit_prompt("x", PtyWriteCaller::HttpSubmitPrompt);
        let slots = session.last_input();
        assert!(slots.last_write.is_none() && slots.last_submit.is_none());
    }

    /// D3: the activity title is held apart from the display title, so OSC
    /// churn never rewrites the name `info()` (and `GET /terminals` `title`)
    /// reports.
    #[test]
    fn set_activity_title_leaves_the_display_title_alone() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = make_test_session(buf);
        assert_eq!(session.activity_title(), None);
        session.set_activity_title(Some("Fix Phase 5b round 11".to_string()));
        assert_eq!(
            session.activity_title().as_deref(),
            Some("Fix Phase 5b round 11")
        );
        assert_eq!(
            session.info().title,
            "test",
            "the display title is untouched"
        );
        session.set_activity_title(Some("   ".to_string()));
        assert_eq!(session.activity_title(), None, "a blank title clears it");
    }

    // --- typed-input observer: line assembly + the write() funnel ----------

    #[test]
    fn consume_input_bytes_assembles_edits_and_caps_lines() {
        let mut buf = String::new();
        // Partial chunk — no completed line, buffer accumulates across calls.
        assert!(consume_input_bytes(&mut buf, b"claude --re").is_empty());
        assert_eq!(buf, "claude --re");
        let done = consume_input_bytes(&mut buf, b"sume abc\r");
        assert_eq!(done, vec!["claude --resume abc".to_string()]);
        assert!(buf.is_empty());
        // LF completes too; blank lines are not emitted.
        assert!(consume_input_bytes(&mut buf, b"   \n").is_empty());
        // 0x08 backspace and 0x7F DEL both pop the last char.
        let done = consume_input_bytes(&mut buf, b"claude -x\x08-resume\r");
        assert_eq!(done, vec!["claude --resume".to_string()]);
        let done = consume_input_bytes(&mut buf, b"git statuz\x7Fs\r");
        assert_eq!(done, vec!["git status".to_string()]);
        // Escape sequences / non-ASCII bytes are dropped, printables kept.
        let done = consume_input_bytes(&mut buf, b"ls\x1b\x01\xc3\xa9 -la\r");
        assert_eq!(done, vec!["ls -la".to_string()]);
        // > 4 KiB with no newline — buffer cleared, not unbounded growth.
        assert!(consume_input_bytes(&mut buf, &vec![b'a'; 5000]).is_empty());
        assert!(buf.is_empty(), "over-cap buffer must be cleared");
        // Still usable afterwards.
        let done = consume_input_bytes(&mut buf, b"echo hi\r");
        assert_eq!(done, vec!["echo hi".to_string()]);
    }

    #[test]
    fn write_funnels_input_into_the_observer() {
        // The observation funnel lives in `TerminalSession::write` itself —
        // ANY caller of write() feeds the input-line buffer, with no
        // per-caller observe call (the fixture has no app_handle, so effect
        // dispatch is skipped but line assembly still runs).
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let session = LiveTestSession::new(buf.clone());
        session
            .write(b"claude --re", PtyWriteCaller::Test)
            .expect("write failed");
        assert_eq!(
            session.input_line_buf.lock().unwrap().as_str(),
            "claude --re",
            "write() must feed the typed-input observer"
        );
        // Completing the line drains the buffer (the line was dispatched)...
        session
            .write(b"sume\r", PtyWriteCaller::Test)
            .expect("write failed");
        assert!(session.input_line_buf.lock().unwrap().is_empty());
        // ...and the PTY itself still received every byte, unchanged.
        assert_eq!(buf.lock().unwrap().as_slice(), b"claude --resume\r");
    }

    /// Spawn a real `portable-pty` child that prints `marker`, drive a
    /// reader loop that tees its output into `session`'s OWN scrollback +
    /// byte-counter Arcs via the production [`tee_into_scrollback`] path,
    /// and stop once the child has exited and its output is drained.
    ///
    /// This is the exact teeing the reader thread in
    /// [`TerminalSession::spawn`] performs per read — only the Tauri event
    /// emission (irrelevant to buffer state) is omitted, which is why the
    /// test can run without an `AppHandle`.
    fn drive_real_pty_into(session: &TerminalSession, marker: &str) {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        // Cross-platform single-shot echo: `cmd /C echo MARKER` on Windows,
        // `sh -c "echo MARKER"` elsewhere. Both exit immediately after
        // printing, so the reader loop terminates on EOF.
        let mut cmd = if cfg!(windows) {
            let mut c = CommandBuilder::new("cmd");
            c.arg("/C");
            c.arg(format!("echo {}", marker));
            c
        } else {
            let mut c = CommandBuilder::new("sh");
            c.arg("-c");
            c.arg(format!("echo {}", marker));
            c
        };
        cmd.env("TERM", "xterm-256color");
        // An explicit cwd (coord finding d61a9247): without one portable-pty
        // starts the child in the `USERPROFILE`/`$HOME` the builder captured,
        // which a concurrent `IsolatedAmbient` points at a temp dir it deletes
        // on drop, so the spawn fails or the shell refuses to run.
        cmd.cwd(std::env::temp_dir());

        let mut child = pair.slave.spawn_command(cmd).expect("spawn echo child");
        let mut reader = pair.master.try_clone_reader().expect("clone reader");
        // Drop the slave handle so the master sees EOF after the child exits.
        drop(pair.slave);

        let scrollback = session.scrollback_buffer.clone();
        let total = session.total_bytes_produced.clone();

        // Reader thread: tee everything into the session's own Arcs via the
        // production path until the PTY closes. This MUST be its own thread
        // (exactly like the production reader thread): on Windows/ConPTY,
        // `reader.read()` keeps blocking after the child exits — only
        // closing the MASTER unblocks it — so an inline read loop with a
        // between-reads deadline check hangs (it wedged the windows-latest
        // CI job for the full 90-minute timeout).
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        tee_into_scrollback(&scrollback, &total, &buf[..n], SCROLLBACK_CAPACITY);
                    }
                }
            }
        });

        // The echo child exits immediately after printing.
        let _ = child.wait();

        // Bounded poll until the marker lands in the session's scrollback
        // (the reader thread races the child's output in). On timeout we
        // fall through — the caller's assertions then fail with the actual
        // buffer content rather than hanging the test harness.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let (sb, _) = session.get_scrollback_buffer();
            if String::from_utf8_lossy(&sb).contains(marker) || std::time::Instant::now() > deadline
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        // Closing the master tears down the PTY (ClosePseudoConsole on
        // Windows), which unblocks the reader thread's pending `read()`.
        drop(pair.master);
        let _ = reader_thread.join();
    }

    /// REGRESSION (plan
    /// `2026-06-06-gate-continuation-terminal-visibility-and-execution`):
    /// a live observation showed `GET /terminals/{id}/buffer` returning
    /// byte-identical stale content for two DIFFERENT terminals. The read
    /// path proved sound and the defect did not reproduce, but no buffer
    /// or route-handler test existed. This locks in the core invariant the
    /// handler relies on: each session owns an independent scrollback
    /// buffer, so two sessions running distinct commands read back distinct
    /// content — never each other's, never byte-identical.
    ///
    /// Uses TWO real `portable-pty` children (cross-platform echo) feeding
    /// the production [`tee_into_scrollback`] path into each session's own
    /// Arcs, then asserts isolation through the real
    /// [`TerminalSession::get_scrollback_buffer`].
    /// Phase 2 step 5: the two internal locks in `close_with_deadline` are
    /// BOUNDED, and the interactive path is not squeezed by the shutdown
    /// ceiling.
    ///
    /// The shutdown path must never spend more than its slice waiting on a
    /// lock (a writer held by a thread blocked on a full PTY parks the worker
    /// past its budget, and `TerminalManager::close_all` only checks the clock
    /// BETWEEN sessions, so it cannot see that happen). The interactive
    /// single-pane close has no budget to protect and must not inherit that
    /// cliff — skipping the stdin EOF flush there would be a regression.
    #[test]
    fn lock_acquire_budgets_differ_between_shutdown_and_interactive_close() {
        // Interactive: generous, but still a ceiling rather than `lock()`.
        assert_eq!(lock_acquire_budget(None), INTERACTIVE_LOCK_ACQUIRE_TIMEOUT);
        assert!(INTERACTIVE_LOCK_ACQUIRE_TIMEOUT > LOCK_ACQUIRE_TIMEOUT);

        // Shutdown, plenty of budget left: capped at the shutdown ceiling.
        let far = std::time::Instant::now() + std::time::Duration::from_secs(60);
        assert_eq!(lock_acquire_budget(Some(far)), LOCK_ACQUIRE_TIMEOUT);

        // Shutdown, budget spent: zero. `lock_with_deadline` still makes one
        // `try_lock` attempt, so an uncontended lock is never skipped.
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        assert!(lock_acquire_budget(Some(past)).is_zero());

        // The shutdown ceiling must stay well under the per-thread join, or
        // two lock waits could consume a whole terminal's slice on their own.
        assert!(LOCK_ACQUIRE_TIMEOUT * 2 < JOIN_TIMEOUT);
    }

    #[test]
    fn scrollback_buffers_are_per_session_distinct() {
        const MARKER_A: &str = "QONTINUI_DISTINCT_MARKER_AAAAA";
        const MARKER_B: &str = "QONTINUI_DISTINCT_MARKER_BBBBB";

        let session_a = make_test_session(Arc::new(Mutex::new(Vec::new())));
        let session_b = make_test_session(Arc::new(Mutex::new(Vec::new())));

        // Confirm the two sessions hold DISTINCT buffer Arcs (the precise
        // aliasing the live defect would represent). If these ever pointed
        // at the same allocation, the assertions below would also fail —
        // this is the cheap, direct guard.
        assert!(
            !Arc::ptr_eq(&session_a.scrollback_buffer, &session_b.scrollback_buffer),
            "sessions must not share a scrollback buffer Arc"
        );

        drive_real_pty_into(&session_a, MARKER_A);
        drive_real_pty_into(&session_b, MARKER_B);

        let (buf_a, _) = session_a.get_scrollback_buffer();
        let (buf_b, _) = session_b.get_scrollback_buffer();
        let text_a = String::from_utf8_lossy(&buf_a);
        let text_b = String::from_utf8_lossy(&buf_b);

        // (a) A has its own marker and NOT B's.
        assert!(
            text_a.contains(MARKER_A),
            "session A buffer missing MARKER_A; got {:?}",
            text_a
        );
        assert!(
            !text_a.contains(MARKER_B),
            "session A buffer leaked MARKER_B; got {:?}",
            text_a
        );

        // (b) B has its own marker and NOT A's.
        assert!(
            text_b.contains(MARKER_B),
            "session B buffer missing MARKER_B; got {:?}",
            text_b
        );
        assert!(
            !text_b.contains(MARKER_A),
            "session B buffer leaked MARKER_A; got {:?}",
            text_b
        );

        // (c) The two buffers are not byte-identical — the exact stale-read
        // symptom from the live observation.
        assert_ne!(
            buf_a, buf_b,
            "two terminals returned byte-identical scrollback buffers"
        );
    }

    // ── Configurable scrollback ring (many-sessions plan Phase 8) ────────

    /// The stock capacity is the historical 1 MiB: with no `performance`
    /// key in settings.json, the ring behaves exactly as it always did.
    #[test]
    fn default_scrollback_capacity_is_the_historical_1mib() {
        assert_eq!(
            crate::settings::PerformanceSettings::default().effective_scrollback_capacity(),
            SCROLLBACK_CAPACITY
        );
    }

    /// The value a spawn will actually allocate follows the setting, with the
    /// floor applied. Without this, `spawn` could be reverted to the bare
    /// constant and the rest of the ring tests would stay green.
    #[test]
    fn resolved_capacity_follows_the_setting() {
        let _guard = crate::settings::perf_test_lock();
        crate::settings::set_performance_cache(crate::settings::PerformanceSettings::default());
        assert_eq!(resolved_scrollback_capacity(), SCROLLBACK_CAPACITY);

        crate::settings::set_performance_cache(crate::settings::PerformanceSettings {
            scrollback_capacity_bytes: 4 * 1024 * 1024,
            ..crate::settings::PerformanceSettings::default()
        });
        assert_eq!(resolved_scrollback_capacity(), 4 * 1024 * 1024);

        // Under the floor the SPAWN value is clamped, not the stored one.
        crate::settings::set_performance_cache(crate::settings::PerformanceSettings {
            scrollback_capacity_bytes: 1,
            ..crate::settings::PerformanceSettings::default()
        });
        assert_eq!(
            resolved_scrollback_capacity(),
            crate::settings::MIN_SCROLLBACK_CAPACITY
        );

        crate::settings::set_performance_cache(crate::settings::PerformanceSettings::default());
    }

    /// The two cadences a spawn will actually give a session follow the
    /// settings, through the same process-cached snapshot the ring size reads.
    ///
    /// This is the layer D3's defect lived one step below: the accessors on
    /// `PerformanceSettings` were already tested, and the emission path is
    /// tested against an injected interval — but nothing pinned that `spawn`
    /// resolves the setting rather than the constant, which is exactly the
    /// shape of "the field exists, is served, and nothing reads it".
    #[test]
    fn resolved_flush_intervals_follow_the_settings() {
        let _guard = crate::settings::perf_test_lock();
        crate::settings::set_performance_cache(crate::settings::PerformanceSettings::default());
        assert_eq!(
            resolved_flush_intervals(),
            (crate::terminal::visibility::BACKGROUND_FLUSH_INTERVAL, None),
            "stock: the historical background spacing, and a dark unwatched tier"
        );

        crate::settings::set_performance_cache(crate::settings::PerformanceSettings {
            background_flush_interval_ms: 1000,
            unwatched_flush_interval_ms: 4000,
            ..crate::settings::PerformanceSettings::default()
        });
        assert_eq!(
            resolved_flush_intervals(),
            (
                Duration::from_millis(1000),
                Some(Duration::from_millis(4000))
            )
        );

        // `0` is the unwatched tier's OFF switch, not a zero-length window —
        // collapsing the two would make every stock install's silent tier an
        // uncoalesced firehose.
        crate::settings::set_performance_cache(crate::settings::PerformanceSettings {
            background_flush_interval_ms: 0,
            unwatched_flush_interval_ms: 0,
            ..crate::settings::PerformanceSettings::default()
        });
        assert_eq!(resolved_flush_intervals(), (Duration::ZERO, None));

        crate::settings::set_performance_cache(crate::settings::PerformanceSettings::default());
    }

    /// The digest's two conditions are orthogonal: the session's frozen CONFIG
    /// and its live TIER. Pinned as a predicate because the emitter needs a
    /// Tauri handle and returns before either is observable, so a regression
    /// in this decision would be invisible to every other test.
    #[test]
    fn digest_is_owed_only_by_a_dark_unwatched_session() {
        // Stock config: owed while unwatched, never in a tier that already
        // delivers `terminal-output` (the page tap feeds tracking there, and a
        // digest on top would double-count the sparkline).
        assert!(digest_is_owed(VisibilityTier::Unwatched, None));
        assert!(!digest_is_owed(VisibilityTier::Background, None));
        assert!(!digest_is_owed(VisibilityTier::Focused, None));

        // Configured cadence: the tier emits, so the digest stands down for
        // the session's whole life — in every tier, including `unwatched`.
        let configured = Some(Duration::from_millis(4000));
        assert!(!digest_is_owed(VisibilityTier::Unwatched, configured));
        assert!(!digest_is_owed(VisibilityTier::Background, configured));
        assert!(!digest_is_owed(VisibilityTier::Focused, configured));
    }

    /// The ring honors the capacity it was given: it keeps the newest
    /// `capacity` bytes and drops the oldest, while the monotonic byte
    /// counter still reports everything that was produced. (The counter is
    /// the offset the frontend dedups a replay against, so a smaller ring
    /// must NOT make it lie.)
    #[test]
    fn tee_honors_a_configured_capacity() {
        let ring = Arc::new(Mutex::new(VecDeque::<u8>::new()));
        let total = Arc::new(AtomicU64::new(0));

        // 100 bytes into a 16-byte ring.
        let data: Vec<u8> = (0u8..100).collect();
        let start = tee_into_scrollback(&ring, &total, &data, 16);

        assert_eq!(start, 0, "first chunk starts at offset 0");
        assert_eq!(
            total.load(Ordering::Relaxed),
            100,
            "the counter counts produced bytes, not retained ones"
        );
        let retained: Vec<u8> = ring.lock().unwrap().iter().copied().collect();
        assert_eq!(retained.len(), 16, "ring is bounded by the given capacity");
        assert_eq!(
            retained,
            (84u8..100).collect::<Vec<u8>>(),
            "the ring keeps the NEWEST bytes"
        );
    }

    /// A larger configured capacity retains more — the knob moves in both
    /// directions, and under the cap nothing is dropped at all.
    #[test]
    fn tee_retains_everything_under_the_configured_capacity() {
        let ring = Arc::new(Mutex::new(VecDeque::<u8>::new()));
        let total = Arc::new(AtomicU64::new(0));
        let data: Vec<u8> = (0u8..100).collect();

        tee_into_scrollback(&ring, &total, &data, 4096);

        let retained: Vec<u8> = ring.lock().unwrap().iter().copied().collect();
        assert_eq!(retained, data, "nothing evicted below the capacity");
    }

    /// Successive chunks return their absolute start offsets regardless of
    /// ring size — the replay-dedup contract survives a small ring.
    #[test]
    fn tee_start_offsets_are_absolute_under_a_small_ring() {
        let ring = Arc::new(Mutex::new(VecDeque::<u8>::new()));
        let total = Arc::new(AtomicU64::new(0));

        assert_eq!(tee_into_scrollback(&ring, &total, &[1, 2, 3, 4], 4), 0);
        assert_eq!(tee_into_scrollback(&ring, &total, &[5, 6], 4), 4);
        assert_eq!(tee_into_scrollback(&ring, &total, &[7], 4), 6);
        assert_eq!(total.load(Ordering::Relaxed), 7);
    }

    // ── EmissionGate hysteresis (webview emission backpressure) ──────────
    //
    // Regression guard for the deselected-page hard-freeze: flow control
    // must gate webview EMISSION only, via this hysteresis policy — the
    // reader loop itself contains no pause path anymore. These tests pin
    // the policy's exact transition points.

    #[test]
    fn emission_gate_emits_below_high_watermark() {
        let mut gate = EmissionGate::new();
        assert!(gate.should_emit(0));
        assert!(gate.should_emit(FLOW_LOW_WATERMARK));
        assert!(gate.should_emit(FLOW_HIGH_WATERMARK)); // exactly High: still emits
    }

    #[test]
    fn emission_gate_pauses_above_high_and_holds_until_low() {
        let mut gate = EmissionGate::new();
        assert!(!gate.should_emit(FLOW_HIGH_WATERMARK + 1)); // crosses High: pause
                                                             // Anywhere above Low stays paused — including values far below High.
        assert!(!gate.should_emit(FLOW_HIGH_WATERMARK));
        assert!(!gate.should_emit(FLOW_LOW_WATERMARK + 1));
        // At (or below) Low the gate reopens on the same call.
        assert!(gate.should_emit(FLOW_LOW_WATERMARK));
    }

    #[test]
    fn emission_gate_reset_to_zero_reopens_immediately() {
        // reset_flow_control() sets acked = sent, i.e. gap == 0: the next
        // chunk must emit — this is the "pane mounted / buffer fetched"
        // recovery path.
        let mut gate = EmissionGate::new();
        assert!(!gate.should_emit(FLOW_HIGH_WATERMARK * 3));
        assert!(gate.should_emit(0));
        // And it stays open afterwards until High is crossed again.
        assert!(gate.should_emit(FLOW_HIGH_WATERMARK));
        assert!(!gate.should_emit(FLOW_HIGH_WATERMARK + 1));
    }

    /// Pins the ack clamp documented on [`TerminalSession::reset_flow_control`]:
    ///
    /// - excess acks arriving after a reset leave acked == sent, never more;
    /// - an ack for a byte sent after the reset still counts, in full, and one
    ///   ack can never be split so part of it is lost;
    /// - across many burst / reset / excess-ack cycles, with the coalescer's
    ///   largest frame (`SYNC_FLUSH_BYTE_CAP - 1 + PTY_READ_BYTES`) as the
    ///   chunk, the gate pauses at High plus one chunk every cycle (a surplus
    ///   would let a burst run further each time) and reopens once the pane
    ///   acks down to Low.
    #[test]
    fn flow_reset_and_ack_clamp_keep_acked_at_or_under_sent() {
        // The largest frame the coalescer can emit from PTY reads: a held frame
        // one byte under the cap, tipped over by one full read.
        let mut coalescer = SyncFrameCoalescer::new();
        let mut frames: Vec<usize> = Vec::new();
        coalescer.feed(&vec![b'x'; PTY_READ_BYTES - 1], 0, true, |p, _| {
            frames.push(p.len())
        });
        for _ in 0..SYNC_FLUSH_BYTE_CAP / PTY_READ_BYTES {
            if !frames.is_empty() {
                break;
            }
            coalescer.feed(&vec![b'x'; PTY_READ_BYTES], 0, true, |p, _| {
                frames.push(p.len())
            });
        }
        let max_frame = (SYNC_FLUSH_BYTE_CAP - 1 + PTY_READ_BYTES) as u64;
        assert_eq!(frames, vec![max_frame as usize]);

        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        let sent = |s: &TerminalSession| s.bytes_sent.load(Ordering::Relaxed);
        let acked = |s: &TerminalSession| s.bytes_acked.load(Ordering::Relaxed);
        let gap = |s: &TerminalSession| sent(s).saturating_sub(acked(s));
        let send = |s: &TerminalSession, n: u64| {
            s.bytes_sent.fetch_add(n, Ordering::Relaxed);
        };

        // Excess acks after a reset are discarded, not banked.
        send(&session, 50_000);
        session.reset_flow_control();
        session.ack(50_000); // a write in flight at the reset renders now
        assert_eq!(
            acked(&session),
            sent(&session),
            "excess ack must clamp at sent"
        );

        // A post-reset ack still counts, in full.
        send(&session, 30_000);
        session.ack(10_000);
        assert_eq!(gap(&session), 20_000, "a post-reset ack must count");
        session.ack(20_000);
        assert_eq!(gap(&session), 0);
        // An ack that is partly excess keeps its in-range part.
        send(&session, 7_000);
        session.ack(9_000);
        assert_eq!(acked(&session), sent(&session));

        // Many cycles. Each: the pane renders nothing until the gate pauses; a
        // ring read resets; the pane then acks the whole pre-reset backlog plus
        // an uncounted background window, all of it excess.
        let mut gate = EmissionGate::new();
        for cycle in 0..20 {
            let mut admitted = 0u64;
            for _ in 0..1_000 {
                if !gate.should_emit(gap(&session)) {
                    break;
                }
                send(&session, max_frame);
                admitted += max_frame;
            }
            assert!(gate.is_paused(), "cycle {cycle}: backpressure must engage");
            assert!(
                admitted > FLOW_HIGH_WATERMARK && admitted <= FLOW_HIGH_WATERMARK + max_frame,
                "cycle {cycle}: the burst admitted {admitted}, not High plus one frame"
            );
            let backlog = gap(&session);
            session.reset_flow_control();
            session.ack(backlog);
            session.ack(256 * 1024); // an uncounted background window
            assert_eq!(acked(&session), sent(&session), "cycle {cycle}: no surplus");

            // The gate reopens only once the gap is back at or under Low.
            send(&session, 40_000);
            assert!(
                !gate.should_emit(gap(&session)),
                "cycle {cycle}: still paused"
            );
            session.ack(40_000 - FLOW_LOW_WATERMARK);
            assert!(
                gate.should_emit(gap(&session)),
                "cycle {cycle}: must reopen at Low"
            );
            session.ack(FLOW_LOW_WATERMARK);
            assert_eq!(gap(&session), 0);
        }

        // The pause threshold is High plus ONE chunk whatever the chunk size, not
        // just for a max frame (which alone overshoots High by enough to hide a
        // gate that pauses late).
        for chunk in [PTY_READ_BYTES as u64, 40_000, max_frame] {
            let mut gate = EmissionGate::new();
            let mut sent = 0u64;
            for _ in 0..1_000 {
                if !gate.should_emit(sent) {
                    break;
                }
                sent += chunk;
            }
            assert!(gate.is_paused(), "chunk {chunk}: the gate must pause");
            assert!(
                sent > FLOW_HIGH_WATERMARK && sent <= FLOW_HIGH_WATERMARK + chunk,
                "chunk {chunk}: pre-reset gap {sent} exceeds High plus one chunk"
            );
        }
    }

    /// A reset raises acked to the `sent` it read; it must not store over an
    /// ack that landed in between (for bytes counted after that read), or the
    /// pane's acks for those bytes are lost: an under-ack.
    #[test]
    fn reset_flow_control_never_erases_a_concurrent_ack() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.bytes_sent.fetch_add(50_000, Ordering::Relaxed);
        session.reset_flow_control_around(|| {
            // After the reset read `sent`: one more frame is counted, and the
            // pane acks everything it has received, that frame included.
            session.bytes_sent.fetch_add(8_192, Ordering::Relaxed);
            session.ack(50_000 + 8_192);
        });
        assert_eq!(
            session.bytes_acked.load(Ordering::Relaxed),
            session.bytes_sent.load(Ordering::Relaxed),
            "the reset erased an ack that landed while it ran"
        );
    }

    /// A reset that reads `sent` before a failed emit's un-count and raises
    /// acked after it must not leave acked above sent: that is a surplus, the
    /// thing the ack clamp exists to rule out.
    #[test]
    fn reset_flow_control_straddling_an_uncount_leaves_no_surplus() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.bytes_sent.fetch_add(50_000, Ordering::Relaxed);
        session.ack(50_000);
        // The reader counts a frame; its emit fails.
        session.bytes_sent.fetch_add(8_192, Ordering::Relaxed);
        // A reset reads sent (58 192), then the un-count lands, then the reset
        // raises acked.
        session.reset_flow_control_around(|| {
            uncount(&session.bytes_sent, &session.bytes_acked, 8_192);
        });
        assert_eq!(session.bytes_sent.load(Ordering::Relaxed), 50_000);
        assert_eq!(
            session.bytes_acked.load(Ordering::Relaxed),
            50_000,
            "the reset left a surplus over the un-counted bytes"
        );
    }

    /// An ack whose clamp read `sent` before a failed emit's un-count, and
    /// whose CAS landed after it, must not leave acked above sent.
    #[test]
    fn ack_straddling_an_uncount_leaves_no_surplus() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.bytes_sent.fetch_add(50_000, Ordering::Relaxed);
        session.ack(40_000);
        // The reader counts a frame; its emit fails.
        session.bytes_sent.fetch_add(8_192, Ordering::Relaxed);
        // The pane acks the rest of what it had (and some excess): the clamp
        // reads sent = 58 192, then the un-count lands, then the CAS.
        session.ack_around(18_192, || {
            uncount(&session.bytes_sent, &session.bytes_acked, 8_192);
        });
        assert_eq!(session.bytes_sent.load(Ordering::Relaxed), 50_000);
        assert_eq!(
            session.bytes_acked.load(Ordering::Relaxed),
            50_000,
            "the ack left a surplus over the un-counted bytes"
        );
    }

    /// `count_then_emit` counts before it emits (an ack can follow the emit at
    /// once, and `ack` clamps at sent), and un-counts an emit that failed.
    #[test]
    fn count_then_emit_counts_first_and_uncounts_a_failed_emit() {
        let sent = AtomicU64::new(100);
        let acked = AtomicU64::new(100);
        count_then_emit(&sent, &acked, 40, || {
            assert_eq!(
                sent.load(Ordering::Relaxed),
                140,
                "emitted before it was counted"
            );
            true
        });
        assert_eq!(sent.load(Ordering::Relaxed), 140);

        // A failed emit, while a reset ran (acked = sent, these bytes included):
        // nothing was delivered, so nothing is left counted, and no surplus.
        count_then_emit(&sent, &acked, 60, || {
            acked.store(sent.load(Ordering::Relaxed), Ordering::Relaxed);
            false
        });
        assert_eq!(sent.load(Ordering::Relaxed), 140);
        assert_eq!(acked.load(Ordering::Relaxed), 140);
    }

    /// The reconnect path's reset happens at the grid snapshot, after its
    /// handler exists: a frame counted after the ring read's reset and emitted
    /// to no handler is covered here, or nothing would ever ack it.
    #[test]
    fn grid_snapshot_resets_flow_control_only_when_asked() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        let gap = |s: &TerminalSession| {
            s.bytes_sent
                .load(Ordering::Relaxed)
                .saturating_sub(s.bytes_acked.load(Ordering::Relaxed))
        };
        session.reset_flow_control(); // the mount ring read
        session.bytes_sent.fetch_add(60_000, Ordering::Relaxed); // a held frame, emitted to nobody
        session.emission_skipped.store(true, Ordering::Relaxed);

        session.grid_snapshot(false).unwrap();
        assert_eq!(gap(&session), 60_000, "a plain snapshot must not reset");

        session.grid_snapshot(true).unwrap();
        assert_eq!(gap(&session), 0, "the reconnect snapshot must reset");
        assert!(!session.emission_skipped.load(Ordering::Relaxed));
    }

    /// REGRESSION (scan-gate watermark, PR #961 review F1).
    ///
    /// Replays the exact reader-loop interleaving that permanently wedged the
    /// grid scanners: the reader tees a chunk into the scrollback ring — which
    /// bumps `total_bytes_produced` — and is preempted BEFORE it takes the grid
    /// lock. A scanner tick lands in that window, then the reader completes the
    /// parser advance, and the terminal blocks on input so no further byte ever
    /// arrives.
    ///
    /// With the byte counter as the gate, the mid-window tick records a
    /// watermark covering bytes the grid has not drawn, renders the pre-advance
    /// screen, and every later tick compares equal and skips — the prompt is
    /// never seen. With `grid_generation`, the mid-window tick correctly sees
    /// no change, and the post-advance tick MUST scan.
    #[test]
    fn counted_but_unparsed_chunk_does_not_let_the_gate_skip_the_next_scan() {
        use super::super::scan_gate::ScanGate;

        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        let mut parser = vte::Parser::new();

        // Two independent gates driven from the same session, so the test
        // compares the OLD signal against the NEW one on identical history.
        let mut byte_gate = ScanGate::new();
        let mut gen_gate = ScanGate::new();

        // Tick 0: first sighting — always scans, and primes both watermarks.
        assert!(byte_gate.should_scan("t", session.total_bytes_produced()));
        assert!(gen_gate.should_scan("t", session.grid_generation()));
        // Tick 1: genuinely idle — both correctly skip.
        assert!(!byte_gate.should_scan("t", session.total_bytes_produced()));
        assert!(!gen_gate.should_scan("t", session.grid_generation()));

        // Reader step 1: the chunk that paints the auto-response prompt is teed
        // into the ring + byte counter. The grid has NOT absorbed it yet.
        let prompt = b"Do you want to proceed? (y/n)";
        tee_into_scrollback(
            &session.scrollback_buffer,
            &session.total_bytes_produced,
            prompt,
            SCROLLBACK_CAPACITY,
        );
        assert!(
            {
                let g = session.grid.lock().unwrap();
                !g.text_snapshot().text.contains("proceed")
            },
            "precondition: the grid must not yet show the prompt"
        );

        // A scanner tick lands in the preemption window.
        let byte_scanned_midwindow = byte_gate.should_scan("t", session.total_bytes_produced());
        let gen_scanned_midwindow = gen_gate.should_scan("t", session.grid_generation());
        assert!(
            byte_scanned_midwindow,
            "the byte counter moved, so the old gate scanned here — and \
             recorded a watermark for bytes the grid had not drawn"
        );
        assert!(
            !gen_scanned_midwindow,
            "the grid did not move, so the generation gate skips — nothing to see yet"
        );

        // Reader step 2: the preempted advance completes.
        advance_grid(
            &session.grid,
            &session.grid_generation,
            &mut parser,
            prompt,
            0,
        );
        assert!(
            {
                let g = session.grid.lock().unwrap();
                g.text_snapshot().text.contains("proceed")
            },
            "the grid now shows the prompt"
        );

        // The terminal is now blocked on input: no further bytes will arrive,
        // so `total_bytes_produced` is frozen at the mid-window value.
        assert!(
            !byte_gate.should_scan("t", session.total_bytes_produced()),
            "THE BUG: the byte-counter gate skips the tick that would have \
             seen the prompt, and keeps skipping forever"
        );
        assert!(
            gen_gate.should_scan("t", session.grid_generation()),
            "THE FIX: the generation counter moved after the advance, so the \
             prompt is scanned"
        );
        // ...and once scanned, the session settles back to skipping.
        assert!(!gen_gate.should_scan("t", session.grid_generation()));
    }

    // =======================================================================
    // Tear-down exit notice (plan
    // 2026-09-11-headless-runner-parity-from-a-headed-runner, Phase 1).
    //
    // An out-of-band close — the HTTP/MCP `terminal_close` door, the only
    // close door a headless runner has — removes the session from
    // `TerminalManager` and then runs `close_with_deadline`. Before this, the
    // ONLY `terminal-exit` emitter was the waiter thread, which for a pane
    // whose child had already exited was long dead, so that removal notified
    // nothing and the webview kept rendering a tab for a session that no
    // longer existed.
    //
    // These assert the SOURCE-side effect only. In particular they do NOT
    // assert anything about a remote pane's TARGET: a local kill detaches, it
    // never terminates the remote process (`remote_pane_io::kill`).
    // =======================================================================

    /// The tear-down path announces the pane's exit, carrying the terminal id
    /// and whatever exit code the session recorded.
    #[test]
    fn teardown_announces_the_exit() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        *session.exit_code.lock().unwrap() = Some(7);
        session.print_for_test(b"bye\r\n");

        let sink = crate::terminal::exit_notice::RecordingExitSink::default();
        assert!(session.notify_exit_on_teardown(Some(&sink)));

        assert_eq!(sink.notices(), vec![("test".to_string(), Some(7), 5)]);
    }

    /// THE BUG, stated as a test: a pane whose child exited long ago has no
    /// waiter thread left to speak for it, so the tear-down notice is the only
    /// one the webview will ever get. It must be sent regardless of what the
    /// waiter did or did not do earlier — the `terminal-exit` the waiter sent
    /// at exit time fired while `terminal_list` still listed this terminal,
    /// so the re-sync it triggered had no reason to drop the tab.
    #[test]
    fn teardown_announces_even_after_the_waiter_already_exited() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        // The fixture is already in the post-exit shape a closed-out-of-band
        // pane has: dead, no waiter join handle left to wait on.
        assert!(!session.is_alive.load(Ordering::Relaxed));
        assert!(session.waiter_join.lock().unwrap().is_none());

        let sink = crate::terminal::exit_notice::RecordingExitSink::default();
        // Stand in for the waiter's own earlier announcement.
        sink.emit_exit(&session.id, Some(0), 0);

        assert!(session.notify_exit_on_teardown(Some(&sink)));
        assert_eq!(
            sink.notices().len(),
            2,
            "the tear-down notice must not be suppressed by the waiter's"
        );
    }

    /// No app handle (unit fixtures, and any session built without one) means
    /// nowhere to announce it — reported honestly rather than pretended.
    #[test]
    fn teardown_without_an_app_handle_announces_nothing() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        assert!(session.app_handle.is_none());
        assert!(!session.notify_exit_on_teardown(
            Option::<&crate::terminal::exit_notice::RecordingExitSink>::None
        ));
    }

    /// `close_with_deadline` must RELEASE the pane as well as announce it —
    /// for a remote pane that release is the detach frame the target needs.
    #[test]
    fn close_releases_the_pane() {
        use crate::terminal::pane_io::{CredentialScrub, PaneIo};

        #[derive(Default)]
        struct CountingPane {
            released: AtomicU64,
            killed: AtomicU64,
        }
        impl PaneIo for CountingPane {
            fn reader(&self) -> Result<Box<dyn std::io::Read + Send>, String> {
                Ok(Box::new(std::io::empty()))
            }
            fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
                Ok(Box::new(std::io::sink()))
            }
            fn resize(&self, _cols: u16, _rows: u16) -> Result<(), String> {
                Ok(())
            }
            fn wait(&self) -> Result<i32, String> {
                Ok(0)
            }
            fn kill(&self, _budget: std::time::Duration) -> Result<(), String> {
                self.killed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn set_paused(&self, _paused: bool) -> Result<(), String> {
                Ok(())
            }
            fn pid(&self) -> Option<u32> {
                None
            }
            fn credential_scrub(&self) -> CredentialScrub {
                CredentialScrub::NoChildEnv
            }
            fn release(&self, _budget: std::time::Duration) -> Result<(), String> {
                self.released.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let pane = Arc::new(CountingPane::default());
        let mut session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.io = pane.clone();
        session.wire_flow = Arc::new(WireFlow::new(pane.clone()));

        session.close();

        assert_eq!(pane.killed.load(Ordering::SeqCst), 1, "the pane is killed");
        assert_eq!(
            pane.released.load(Ordering::SeqCst),
            1,
            "and its handles released — the remote detach frame rides on this"
        );
    }

    /// A resize rewrites rendered text without any byte reaching the parser, so
    /// the byte counter cannot see it. The generation counter must.
    #[test]
    fn resize_bumps_the_grid_generation() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        let before = session.grid_generation();
        session.resize(100, 40).expect("noop master resize");
        assert!(
            session.grid_generation() > before,
            "resize must rearm the scan gate"
        );
        assert_eq!(
            session.total_bytes_produced(),
            0,
            "no byte reached the parser — the old gate signal is blind to this"
        );
    }

    // =======================================================================
    // Handoff close (plan
    // 2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them,
    // Phase 1): D2's close body and D3's waiter guard.
    // =======================================================================

    /// A holder-backed pane double: records `kill` / `release`, answers
    /// `holder_handoff` like `DaemonPaneIo` (Some while live; the detach is
    /// confirmed once released without a kill), and settles `wait` the way the
    /// holder does — `Ok(0)` on a detach, `Ok(1)` on a kill.
    pub(crate) struct FakeHolderIo {
        pub(crate) holder: bool,
        pub(crate) take_detach: bool,
        /// The holder is gone by the end of the release.
        pub(crate) vanish_on_release: bool,
        /// The holder was lost under the pane.
        pub(crate) lost: bool,
        /// Runs inside `kill`, before the pane settles.
        pub(crate) on_kill: Option<Box<dyn Fn() + Send + Sync>>,
        pub(crate) kills: std::sync::atomic::AtomicUsize,
        pub(crate) releases: std::sync::atomic::AtomicUsize,
        settled: (Mutex<Option<i32>>, std::sync::Condvar),
    }

    impl FakeHolderIo {
        pub(crate) fn holder() -> Self {
            Self::new(true)
        }
        pub(crate) fn in_process() -> Self {
            Self::new(false)
        }
        fn new(holder: bool) -> Self {
            FakeHolderIo {
                holder,
                take_detach: true,
                vanish_on_release: false,
                lost: false,
                on_kill: None,
                kills: Default::default(),
                releases: Default::default(),
                settled: (Mutex::new(None), std::sync::Condvar::new()),
            }
        }
        fn settle(&self, code: i32) {
            let mut slot = self.settled.0.lock().unwrap();
            if slot.is_none() {
                *slot = Some(code);
            }
            self.settled.1.notify_all();
        }
        pub(crate) fn kill_count(&self) -> usize {
            self.kills.load(Ordering::SeqCst)
        }
        pub(crate) fn release_count(&self) -> usize {
            self.releases.load(Ordering::SeqCst)
        }
    }

    impl crate::terminal::pane_io::PaneIo for FakeHolderIo {
        fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
            Ok(Box::new(std::io::empty()))
        }
        fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
            Ok(Box::new(std::io::sink()))
        }
        fn resize(&self, _cols: u16, _rows: u16) -> Result<(), String> {
            Ok(())
        }
        fn wait(&self) -> Result<i32, String> {
            let mut slot = self.settled.0.lock().unwrap();
            while slot.is_none() {
                slot = self.settled.1.wait(slot).unwrap();
            }
            Ok(slot.unwrap())
        }
        fn kill(&self, _budget: Duration) -> Result<(), String> {
            self.kills.fetch_add(1, Ordering::SeqCst);
            if let Some(on_kill) = &self.on_kill {
                on_kill();
            }
            self.settle(1);
            Ok(())
        }
        fn set_paused(&self, _paused: bool) -> Result<(), String> {
            Ok(())
        }
        fn pid(&self) -> Option<u32> {
            Some(4243)
        }
        fn credential_scrub(&self) -> crate::terminal::pane_io::CredentialScrub {
            crate::terminal::pane_io::CredentialScrub::NoChildEnv
        }
        fn holder_loss(&self) -> Option<crate::terminal::pane_io::HolderLoss> {
            self.lost
                .then_some(crate::terminal::pane_io::HolderLoss::Ended)
        }
        fn holder_handoff(&self) -> Option<crate::terminal::pane_io::HolderHandoff> {
            if !self.holder
                || self.kill_count() > 0
                || (self.vanish_on_release && self.release_count() > 0)
            {
                return None;
            }
            Some(crate::terminal::pane_io::HolderHandoff {
                holder_pid: 4242,
                child_pid: 4243,
                detach_confirmed: self.take_detach && self.release_count() > 0,
            })
        }
        fn release(&self, _budget: Duration) -> Result<(), String> {
            self.releases.fetch_add(1, Ordering::SeqCst);
            // A release with no prior kill is the detach.
            self.settle(0);
            Ok(())
        }
    }

    /// Records every waiter effect.
    #[derive(Default)]
    pub(crate) struct RecordingWaiterEffects {
        pub(crate) calls: Mutex<Vec<&'static str>>,
        /// Where the exit event said that the output ended.
        pub(crate) ended_at: Mutex<Option<u64>>,
        /// The screen that the failure report was given.
        screen: Mutex<String>,
    }

    impl WaiterEffects for RecordingWaiterEffects {
        fn report_failure(
            &self,
            _terminal_id: &str,
            _runner_initiated: bool,
            exit: &crate::session::failure_recovery::PtyExit<'_>,
        ) {
            *self.screen.lock().unwrap() = exit.screen.to_string();
            self.calls.lock().unwrap().push("failure_report");
        }
        fn emit_exit(&self, _terminal_id: &str, _code: Option<i32>, end_offset: u64) {
            *self.ended_at.lock().unwrap() = Some(end_offset);
            self.calls.lock().unwrap().push("exit_event");
        }
        fn settle_review_notes(&self, _terminal_id: &str) {
            self.calls.lock().unwrap().push("review_notes");
        }
        fn push_mobile_exited(&self, _terminal_id: &str, _title: &str, _code: Option<i32>) {
            self.calls.lock().unwrap().push("mobile_push");
        }
        fn close_pop_out_if_empty(&self, _terminal_id: &str, _code: Option<i32>) {
            self.calls.lock().unwrap().push("pop_out_close");
        }
        fn relaunch_after_holder_loss(
            &self,
            _terminal_id: &str,
            _reported: Option<crate::terminal::session_start_sideband::SessionStartReport>,
            _loss: crate::terminal::pane_io::HolderLoss,
        ) -> Option<crate::terminal::holder_relaunch::StartDecision> {
            self.calls.lock().unwrap().push("holder_relaunch");
            None
        }
    }

    /// A fixture session on `io`, under a unique id, with a coord id and a
    /// hook that counts its calls.
    fn handoff_fixture(
        io: Arc<FakeHolderIo>,
        tag: &str,
    ) -> (TerminalSession, Arc<std::sync::atomic::AtomicUsize>) {
        let mut session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.set_id_for_test(&format!("handoff-{tag}-{}", uuid::Uuid::new_v4()));
        session.set_io_for_test(io);
        session.set_coord_session_id(uuid::Uuid::new_v4());
        let closes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = closes.clone();
        session.set_on_exit(Box::new(move |_, _| {
            c.fetch_add(1, Ordering::SeqCst);
        }));
        (session, closes)
    }

    fn shim_dir_for(id: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "{}{id}",
            crate::install_effects_producer::intercept::shim_materializer::SHIM_DIR_PREFIX
        ))
    }

    /// D2: a handed-off holder pane gets `release` and never `kill`; its
    /// isolated edit context (and the coord claims it holds) is kept; its
    /// install-intercept shim dir survives; and it announces a handoff, not an
    /// exit. The SAME fixture closed with `Kill` does all four the other way —
    /// the non-vacuous baseline.
    #[test]
    fn a_handoff_close_detaches_a_holder_pane_and_keeps_what_its_process_owns() {
        for handoff in [true, false] {
            let io = Arc::new(FakeHolderIo::holder());
            let (session, _) = handoff_fixture(io.clone(), "close");
            session.set_isolated_edit_ctx(
                crate::agent_worktree::isolated_edit::IsolatedEditContext::for_test(
                    Vec::new(),
                    Vec::new(),
                ),
            );
            let shim = shim_dir_for(session.id());
            std::fs::create_dir_all(&shim).unwrap();
            let sink = crate::terminal::exit_notice::RecordingExitSink::default();

            let outcome = if handoff {
                session.close_for_handoff_with(None, Some(&sink))
            } else {
                session.close_inner_with(None, CloseKind::Kill, Some(&sink))
            };

            if handoff {
                assert_eq!(outcome, HandoffOutcome::Detached { holder_pid: 4242 });
                assert_eq!(io.kill_count(), 0, "a handoff never kills");
                assert_eq!(io.release_count(), 1, "the release IS the detach");
                assert!(
                    session.isolated_edit_ctx.lock().unwrap().is_some(),
                    "the live process keeps its claims"
                );
                assert!(
                    shim.exists(),
                    "the live child's PATH still points at the shim dir"
                );
                assert!(
                    sink.notices().is_empty(),
                    "no exit notice: the session did not end"
                );
                assert_eq!(sink.handed_off(), vec![(session.id().to_string(), 4242)]);
                assert_eq!(
                    CloseIntent::load(&session.close_intent),
                    CloseIntent::Handoff
                );
                let _ = std::fs::remove_dir_all(&shim);
            } else {
                assert_eq!(io.kill_count(), 1, "Kill kills");
                assert!(session.isolated_edit_ctx.lock().unwrap().is_none());
                assert!(!shim.exists(), "Kill reaps the shim dir");
                assert_eq!(sink.notices().len(), 1, "Kill announces the exit");
                assert!(sink.handed_off().is_empty());
                assert_eq!(
                    CloseIntent::load(&session.close_intent),
                    CloseIntent::RunnerKill
                );
            }
        }
    }

    /// D2, last line: a pane with no holder (a `LocalPty`) given
    /// `close_for_handoff` is killed exactly as by a normal close.
    #[test]
    fn a_handoff_close_kills_an_in_process_pane_as_today() {
        let io = Arc::new(FakeHolderIo::in_process());
        let (session, _) = handoff_fixture(io.clone(), "local");
        let sink = crate::terminal::exit_notice::RecordingExitSink::default();
        let outcome = session.close_for_handoff_with(None, Some(&sink));
        assert_eq!(outcome, HandoffOutcome::KilledInProcess);
        assert_eq!(io.kill_count(), 1);
        assert_eq!(io.release_count(), 1);
        assert_eq!(sink.notices().len(), 1, "the exit notice, as for any kill");
        assert!(sink.handed_off().is_empty());
        assert_eq!(
            CloseIntent::load(&session.close_intent),
            CloseIntent::RunnerKill
        );
    }

    /// D4 (review round 1: observed from the live holder, not remembered from
    /// its spawn): a holder in the runner's unit cgroup is still detached (no
    /// kill) but reported KILLED with `unprotected_cgroup`; an unobservable
    /// protection is UNCONFIRMED, never survivable; and a holder that did not
    /// take the detach is UNCONFIRMED.
    #[test]
    fn a_handoff_reports_an_unprotected_holder_killed_and_an_untaken_detach_unconfirmed() {
        use crate::session::tracking_health::HolderProtection;
        let none = Option::<&crate::terminal::exit_notice::RecordingExitSink>::None;

        let io = Arc::new(FakeHolderIo::holder());
        let (mut session, _) = handoff_fixture(io.clone(), "cgroup");
        session.set_protection_probe_for_test(|_| HolderProtection::UnprotectedCgroup);
        assert_eq!(
            session.close_for_handoff_with(None, none),
            HandoffOutcome::KilledUnprotected {
                holder_pid: 4242,
                reason: HandoffOutcome::UNPROTECTED_CGROUP.to_string()
            }
        );
        assert_eq!(io.kill_count(), 0, "still detached, never killed");

        let io = Arc::new(FakeHolderIo::holder());
        let (mut session, _) = handoff_fixture(io.clone(), "unknown");
        session.set_protection_probe_for_test(|_| HolderProtection::Unknown);
        assert!(matches!(
            session.close_for_handoff_with(None, none),
            HandoffOutcome::Unconfirmed {
                holder_pid: 4242,
                ..
            }
        ));
        assert_eq!(io.kill_count(), 0);

        let mut untaken = FakeHolderIo::holder();
        untaken.take_detach = false;
        let untaken = Arc::new(untaken);
        let (session, _) = handoff_fixture(untaken.clone(), "untaken");
        assert!(matches!(
            session.close_for_handoff_with(None, none),
            HandoffOutcome::Unconfirmed {
                holder_pid: 4242,
                ..
            }
        ));
        assert_eq!(untaken.kill_count(), 0);
    }

    /// Review round 2: a handoff whose holder is GONE by the end of the
    /// release handed nothing off — the pane really ended, so it sends the
    /// EXIT notice (the webview drops the tab), not the handed-off one.
    #[test]
    fn a_handoff_whose_holder_vanished_sends_the_exit_notice() {
        let mut io = FakeHolderIo::holder();
        io.vanish_on_release = true;
        let (session, _) = handoff_fixture(Arc::new(io), "vanished");
        let sink = crate::terminal::exit_notice::RecordingExitSink::default();
        assert!(matches!(
            session.close_for_handoff_with(None, Some(&sink)),
            HandoffOutcome::Unconfirmed { .. }
        ));
        assert_eq!(sink.notices().len(), 1, "the exit notice");
        assert!(sink.handed_off().is_empty(), "never the handed-off notice");
    }

    /// Review round 1, item 3: a Handoff intent whose pane reports NO live
    /// holder when `wait` settles (the holder died, the child exited under the
    /// handoff) is a real exit — every effect runs, as a runner-initiated one.
    #[test]
    fn a_handoff_settle_with_no_live_holder_is_a_runner_initiated_exit() {
        let io = Arc::new(FakeHolderIo::in_process());
        let (session, closes) = handoff_fixture(io, "noholder");
        let facts: Arc<Mutex<Option<PaneExitFacts>>> = Arc::new(Mutex::new(None));
        {
            let (closes, facts) = (closes.clone(), facts.clone());
            session.set_on_exit(Box::new(move |_, exit| {
                closes.fetch_add(1, Ordering::SeqCst);
                *facts.lock().unwrap() = Some(exit);
            }));
        }
        CloseIntent::Handoff.store(&session.close_intent);
        let effects = RecordingWaiterEffects::default();

        assert!(!session.settle_waiter_for_test(Ok(1), &effects));
        assert_eq!(
            effects.calls.lock().unwrap().len(),
            5,
            "every exit effect runs"
        );
        assert_eq!(closes.load(Ordering::SeqCst), 1, "the coord row is closed");
        assert!(facts.lock().unwrap().unwrap().close_requested);
        assert_eq!(session.exit_code(), Some(1));
    }

    /// A handoff detach clears `is_alive` while the process lives on, so it
    /// is not a real exit; an ordinary cleared flag and a holder that died
    /// under a handoff (snapshot recorded) are.
    #[test]
    fn a_handoff_detach_is_not_a_real_exit() {
        let io = Arc::new(FakeHolderIo::holder());
        let (session, _) = handoff_fixture(io, "really-exited");
        session.set_alive_for_test(true);
        assert!(!session.has_really_exited(), "a live pane has not exited");
        session.set_alive_for_test(false);
        assert!(
            session.has_really_exited(),
            "a cleared flag with no handoff is an exit"
        );
        CloseIntent::Handoff.store(&session.close_intent);
        assert!(
            !session.has_really_exited(),
            "a handoff detach is not an exit"
        );
        *session.exit_snapshot.lock().unwrap() = Some((
            PaneExitFacts {
                code: Some(1),
                close_requested: true,
            },
            std::time::Instant::now(),
        ));
        assert!(
            session.has_really_exited(),
            "a recorded exit under a handoff is an exit"
        );
    }

    /// Review round 1, item 5: a pane the handoff budget never reached is
    /// abandoned untouched — no release, no kill — and reported unconfirmed.
    #[test]
    fn abandoning_a_handoff_touches_nothing_and_reports_unconfirmed() {
        let io = Arc::new(FakeHolderIo::holder());
        let (session, _) = handoff_fixture(io.clone(), "abandon");
        assert!(matches!(
            session.abandon_for_handoff(),
            HandoffOutcome::Unconfirmed {
                holder_pid: 4242,
                ..
            }
        ));
        assert_eq!((io.kill_count(), io.release_count()), (0, 0));
        assert_eq!(
            CloseIntent::load(&session.close_intent),
            CloseIntent::Handoff
        );
        assert!(!session.is_alive(), "a later drop must not close (kill) it");
    }

    /// D3: the waiter's settle after a HANDOFF runs none of the exit-time side
    /// effects — no coord close, review-note settle, mobile push, pop-out close
    /// or exit event — and records no exit; after a natural exit and after a
    /// runner kill, all of them run (the kill's code is withheld from the
    /// hook). Non-vacuous: the same fixture, the same settle, three intents.
    #[test]
    fn the_waiter_skips_every_exit_effect_on_a_handoff_and_runs_them_otherwise() {
        // The failure report precedes the exit event: the webview closes the
        // session's lifecycle row on that event, and the recovery reads it.
        let all = vec![
            "failure_report",
            "exit_event",
            "review_notes",
            "mobile_push",
            "pop_out_close",
        ];
        for intent in [
            CloseIntent::Handoff,
            CloseIntent::None,
            CloseIntent::RunnerKill,
        ] {
            let io = Arc::new(FakeHolderIo::holder());
            let (session, closes) = handoff_fixture(io, "waiter");
            let facts: Arc<Mutex<Option<PaneExitFacts>>> = Arc::new(Mutex::new(None));
            {
                let (closes, facts) = (closes.clone(), facts.clone());
                session.set_on_exit(Box::new(move |_, exit| {
                    closes.fetch_add(1, Ordering::SeqCst);
                    *facts.lock().unwrap() = Some(exit);
                }));
            }
            intent.store(&session.close_intent);
            let effects = RecordingWaiterEffects::default();

            let handed_off = session.settle_waiter_for_test(Ok(0), &effects);

            let calls = effects.calls.lock().unwrap().clone();
            if intent == CloseIntent::Handoff {
                assert!(handed_off);
                assert!(calls.is_empty(), "no exit effect on a handoff: {calls:?}");
                assert_eq!(
                    closes.load(Ordering::SeqCst),
                    0,
                    "the coord row stays active"
                );
                assert_eq!(session.exit_code(), None, "there was no exit to record");
                assert!(session.exit_snapshot().is_none());
            } else {
                assert!(!handed_off);
                assert_eq!(calls, all, "every exit effect, intent {intent:?}");
                assert_eq!(closes.load(Ordering::SeqCst), 1);
                assert_eq!(session.exit_code(), Some(0));
                assert_eq!(
                    facts.lock().unwrap().unwrap().close_requested,
                    intent == CloseIntent::RunnerKill
                );
            }
        }
    }

    /// A lost holder's pane is held while it still reads alive, so no
    /// `terminal_list` sees it dead and unheld (a restore would close it), and
    /// its decision starts only once it reads dead. One the runner closed is
    /// not held at all.
    #[test]
    fn a_lost_pane_is_held_before_it_reads_dead_and_decided_after() {
        type Seen = Arc<Mutex<Vec<(&'static str, bool)>>>;
        struct Order {
            alive: Arc<AtomicBool>,
            seen: Seen,
        }
        impl WaiterEffects for Order {
            fn emit_exit(&self, _: &str, _: Option<i32>, _: u64) {}
            fn settle_review_notes(&self, _: &str) {}
            fn push_mobile_exited(&self, _: &str, _: &str, _: Option<i32>) {}
            fn close_pop_out_if_empty(&self, _: &str, _: Option<i32>) {}
            fn relaunch_after_holder_loss(
                &self,
                _: &str,
                _: Option<crate::terminal::session_start_sideband::SessionStartReport>,
                _: crate::terminal::pane_io::HolderLoss,
            ) -> Option<crate::terminal::holder_relaunch::StartDecision> {
                let note = |step, alive: &AtomicBool, seen: &Seen| {
                    seen.lock()
                        .unwrap()
                        .push((step, alive.load(Ordering::SeqCst)))
                };
                note("held", &self.alive, &self.seen);
                let (alive, seen) = (self.alive.clone(), self.seen.clone());
                Some(Box::new(move || note("decided", &alive, &seen)))
            }
            fn report_failure(
                &self,
                _: &str,
                _: bool,
                _: &crate::session::failure_recovery::PtyExit<'_>,
            ) {
            }
        }

        for (intent, expected) in [
            (CloseIntent::None, vec![("held", true), ("decided", false)]),
            (CloseIntent::RunnerKill, vec![]),
        ] {
            let mut io = FakeHolderIo::holder();
            io.lost = true;
            let (session, _closes) = handoff_fixture(Arc::new(io), "lost");
            intent.store(&session.close_intent);
            let seen = Seen::default();
            let effects = Order {
                alive: session.is_alive.clone(),
                seen: seen.clone(),
            };

            session.settle_waiter_for_test(Err("holder gone".into()), &effects);

            assert_eq!(*seen.lock().unwrap(), expected, "intent {intent:?}");
        }
    }

    /// The exit event tells where the output ended, so it waits until the reader
    /// has read the rest, and until then the terminal counts as alive: a reader
    /// stops once it does not. A program in the background can keep the terminal
    /// open, so it does not wait for ever.
    #[test]
    fn an_exit_is_told_behind_the_last_output() {
        for ends in [true, false] {
            let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
            session.is_alive.store(true, Ordering::SeqCst);
            session.print_for_test(b"first ");
            let (unread, all_read) = std::sync::mpsc::channel();
            let claude = crate::session::failure_recovery::PaneCli {
                provider: "claude".to_string(),
                resumed: true,
                ran_before: Duration::ZERO,
            };
            let waiter = Waiter {
                all_read,
                pane_cli: crate::session::failure_recovery::pane_cli_cell(Some(claude)),
                ..session.waiter()
            };
            let effects = RecordingWaiterEffects::default();
            let told = thread::scope(|scope| {
                let effects = &effects;
                let told = scope.spawn(move || waiter.settled(Ok(0), effects));
                thread::sleep(Duration::from_millis(50));
                assert!(session.is_alive.load(Ordering::SeqCst));
                session.print_for_test(b"last");
                let still_open = (!ends).then_some(unread);
                let told = told.join().unwrap();
                drop(still_open);
                told
            });
            assert_eq!(told, WaiterVerdict::Exited);
            assert_eq!(*effects.ended_at.lock().unwrap(), Some(10));
            let screen = effects.screen.lock().unwrap();
            assert!(screen.contains("first last"), "{screen:?}");
        }
    }

    /// D3 end to end on a REAL waiter thread: the thread blocked in `wait`
    /// wakes on the handoff's release and settles as a handoff, because the
    /// intent was stored before the release. The kill twin wakes as an exit.
    #[test]
    fn a_live_waiter_woken_by_a_handoff_release_runs_no_exit_effect() {
        for handoff in [true, false] {
            let io = Arc::new(FakeHolderIo::holder());
            let (session, closes) = handoff_fixture(io, "live");
            let effects = Arc::new(RecordingWaiterEffects::default());
            let waiter = session.waiter();
            let thread_effects = effects.clone();
            let t = std::thread::spawn(move || waiter.run(thread_effects.as_ref()));
            let sink = Option::<&crate::terminal::exit_notice::RecordingExitSink>::None;
            if handoff {
                session.close_for_handoff_with(None, sink);
            } else {
                session.close_inner_with(None, CloseKind::Kill, sink);
            }
            let verdict = t.join().unwrap();
            if handoff {
                assert_eq!(verdict, WaiterVerdict::HandedOff);
                assert!(effects.calls.lock().unwrap().is_empty());
                assert_eq!(closes.load(Ordering::SeqCst), 0);
            } else {
                assert_eq!(verdict, WaiterVerdict::Exited);
                assert_eq!(effects.calls.lock().unwrap().len(), 5);
                assert_eq!(closes.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[test]
    fn handoff_outcome_classifies_release_failures_as_unconfirmed() {
        use crate::session::tracking_health::HolderProtection;
        let protected: fn(u32) -> HolderProtection = |_| HolderProtection::Protected;
        let before = crate::terminal::pane_io::HolderHandoff {
            holder_pid: 7,
            child_pid: 8,
            detach_confirmed: false,
        };
        let taken = crate::terminal::pane_io::HolderHandoff {
            detach_confirmed: true,
            ..before.clone()
        };
        assert_eq!(
            handoff_outcome(&before, Some(taken.clone()), Ok(()), protected),
            HandoffOutcome::Detached { holder_pid: 7 }
        );
        assert!(matches!(
            handoff_outcome(&before, Some(taken), Err("boom".into()), protected),
            HandoffOutcome::Unconfirmed { .. }
        ));
        assert!(matches!(
            handoff_outcome(&before, None, Ok(()), protected),
            HandoffOutcome::Unconfirmed { .. }
        ));
    }

    // The operator-input emitter through the real write funnels:
    // `terminal/session/tests/operator_input_funnel.rs`.
    mod operator_input_funnel;

    // Typing into a terminal whose program does not read:
    // `terminal/session/tests/typing.rs`.
    pub(crate) mod typing;

    // ---- operator-touch close signal (plan 2026-10-05-operator-touch-close-
    // path, Phase 3, D4) — through the real write / submit_prompt funnel ----

    fn open_touch_for(
        session: &TerminalSession,
        kind: &str,
    ) -> crate::session::operator_touch_close::OpenTouch {
        let sid = uuid::Uuid::new_v4();
        crate::session::operator_touch_close::OpenTouch {
            terminal_id: session.id().to_string(),
            kind: kind.to_string(),
            coord_session_id: sid,
            idempotency_key: crate::session::operator_touch::idempotency_key(sid, kind, 60),
            open_payload: crate::session::operator_touch::touch_payload(kind, sid, None, 60),
            open_recorded_at: chrono::Utc::now(),
            open_confirmed: true,
            failed_close: None,
            tenant_id: None,
            reloaded: false,
        }
    }

    /// Clicking into a pane (a focus report) is the emulator talking: it
    /// closes nothing. The first REAL keystroke after it does.
    #[test]
    fn a_control_response_never_closes_an_operator_touch_but_the_next_keystroke_does() {
        use crate::session::operator_touch_close::{
            test_hook, CloseActorClass, OpenTouchStore, Resolution,
        };
        assert!(
            crate::session::operator_touch::armed(),
            "QONTINUI_OPERATOR_TOUCH_HOOK=0 is set in the test env — this test would be vacuous"
        );
        let session = LiveTestSession::new(Arc::new(Mutex::new(Vec::new())));
        let store = Arc::new(OpenTouchStore::in_memory());
        store
            .remember(open_touch_for(
                &session,
                crate::session::operator_touch::KIND_IDLE_AT_PROMPT,
            ))
            .unwrap();

        let ((), closed) = test_hook::with_store(store.clone(), || {
            session
                .write(b"\x1b[I", PtyWriteCaller::TauriTerminalWrite)
                .expect("live fixture write");
            session
                .write(&[], PtyWriteCaller::TauriTerminalWrite)
                .expect("live fixture write");
        });
        assert!(
            closed.is_empty(),
            "a focus report / empty write closed {closed:?}"
        );
        assert_eq!(store.snapshot().len(), 1);

        let ((), closed) = test_hook::with_store(store.clone(), || {
            session
                .write(b"y", PtyWriteCaller::TauriTerminalWrite)
                .expect("live fixture write");
        });
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].resolution, Resolution::Answered);
        assert_eq!(closed[0].actor_class, Some(CloseActorClass::Human));
        assert!(store.snapshot().is_empty());
    }

    /// `submit_prompt` is the second funnel: an automated submit (which opens
    /// no operator-input episode) still closes a permission prompt as
    /// `self_resolved`, and an ambiguous-door submit answers it as `unknown`.
    #[test]
    fn submit_prompt_closes_an_operator_touch_with_the_doors_words() {
        use crate::session::operator_touch_close::{
            test_hook, CloseActorClass, OpenTouchStore, Resolution,
        };
        assert!(
            crate::session::operator_touch::armed(),
            "QONTINUI_OPERATOR_TOUCH_HOOK=0 is set in the test env — this test would be vacuous"
        );
        for (caller, resolution, class) in [
            (
                PtyWriteCaller::LoopingAgentNudge,
                Resolution::SelfResolved,
                CloseActorClass::None,
            ),
            (
                PtyWriteCaller::HttpSubmitPrompt,
                Resolution::Answered,
                CloseActorClass::Unknown,
            ),
        ] {
            let session = LiveTestSession::new(Arc::new(Mutex::new(Vec::new())));
            let store = Arc::new(OpenTouchStore::in_memory());
            store
                .remember(open_touch_for(
                    &session,
                    crate::session::operator_touch::KIND_PERMISSION_PROMPT,
                ))
                .unwrap();
            let tag = caller.to_string();
            let ((), closed) = test_hook::with_store(store.clone(), || {
                session
                    .submit_prompt("go on", caller)
                    .expect("live fixture submit");
            });
            assert_eq!(closed.len(), 1, "{tag}");
            assert_eq!(closed[0].resolution, resolution, "{tag}");
            assert_eq!(closed[0].actor_class, Some(class), "{tag}");
        }
    }
}
