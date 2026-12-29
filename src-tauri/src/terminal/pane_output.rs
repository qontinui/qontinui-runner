//! `PaneOutput` — the offset-anchored output channel shared by every
//! out-of-process [`super::pane_io::PaneIo`].
//!
//! Plan `2026-08-31-remote-session-tabs-in-runner-terminal` built this inside
//! `RemotePaneIo`: an output channel the session's reader thread drains, an
//! absolute stream offset advanced only by bytes that really came from the
//! source, an in-band loss marker whenever the source's ring rolled past bytes
//! this pane never received, and an exit slot `wait` parks on. Plan
//! `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions` (D2,
//! Phase 2) has a second consumer — `DaemonPaneIo`, whose bytes come from a
//! local PTY holder — and says to reuse that machinery wholesale rather than
//! re-implement it. So it lives here, once, and both panes hold one:
//! `RemotePaneIo` keyed by its `grant_jti`, `DaemonPaneIo` by its local pane
//! id. The key only attributes log lines; nothing routes on it here.
//!
//! What differs between the two consumers is only the WORDING of the loss
//! marker (a remote ring rolled past the bytes vs. the holder's ring did), so
//! the marker is a constructor argument.
//!
//! # The exit slot
//!
//! `wait` returns `Result<i32, String>`, the [`super::pane_io::PaneIo::wait`]
//! contract, and the slot stores exactly that: `Err` is how a pane says its
//! exit code is UNKNOWN (the session layer records `None`, never a fabricated
//! number). First writer wins.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tracing::{debug, warn};

/// Size of one PTY read, and the largest chunk [`PaneChunks`] ever yields. A
/// coalesced sync frame can overshoot the session's `SYNC_FLUSH_BYTE_CAP` by up
/// to one chunk, so this sets the largest frame the emission gate admits, and
/// with it how far past the flow-control high watermark the gap can be when the
/// gate pauses. Sources queue larger chunks than this (a holder ships up to
/// 64 KiB, a remote seed is a whole ring), which is why the bound is enforced
/// where chunks are taken rather than where they are queued.
pub const PTY_READ_BYTES: usize = 8192;

/// The in-band loss notice for `lost_bytes` bytes. A plain `fn` so a pane can
/// carry its own wording without a closure allocation.
pub type LossMarker = fn(u64) -> Vec<u8>;

/// The sending half: unbounded (`RemotePaneIo`, whose producer is the relay's
/// async routing loop and must never block) or bounded (`DaemonPaneIo`, whose
/// producer is its own pump thread and SHOULD wait, so a flood backs up into
/// the holder's ring rather than into this process's memory).
enum OutputTx {
    Unbounded(mpsc::Sender<Vec<u8>>),
    Bounded(mpsc::SyncSender<Vec<u8>>),
}

/// Why a non-blocking send did not queue.
enum NotSent {
    /// A bounded channel is full; the chunk comes back for a retry.
    Full(Vec<u8>),
    /// The reader is gone.
    Closed,
}

impl OutputTx {
    /// NEVER blocks, so it can run under the `output_tx` lock — which is what
    /// makes "nothing is delivered after `close_output`" hold (see
    /// [`PaneOutput::deliver`]).
    fn try_send(&self, chunk: Vec<u8>) -> Result<(), NotSent> {
        match self {
            OutputTx::Unbounded(tx) => tx.send(chunk).map_err(|_| NotSent::Closed),
            OutputTx::Bounded(tx) => tx.try_send(chunk).map_err(|e| match e {
                mpsc::TrySendError::Full(c) => NotSent::Full(c),
                mpsc::TrySendError::Disconnected(_) => NotSent::Closed,
            }),
        }
    }
}

/// The longest a producer facing a FULL bounded channel sleeps before
/// retrying, with the lock released. A backstop only: the reader taking a chunk
/// and `close_output` both WAKE it (see [`Room`]), so in practice it retries
/// the moment there is room — not on a poll (pty_holder review follow-up L5:
/// the 2 ms poll this replaces spun ~500 wakeups/s per stalled pane).
const FULL_CHANNEL_BACKSTOP: Duration = Duration::from_secs(1);

/// "There may be room now": a generation counter bumped by every chunk the
/// reader takes and by `close_output`, with a condvar a full-channel producer
/// parks on. The producer reads the generation BEFORE its `try_send`, so a
/// take that lands between a `Full` and the park still wakes it.
#[derive(Default)]
struct Room {
    generation: Mutex<u64>,
    cv: Condvar,
}

impl Room {
    fn generation(&self) -> u64 {
        *self.generation.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn bump(&self) {
        let mut g = self.generation.lock().unwrap_or_else(|p| p.into_inner());
        *g = g.wrapping_add(1);
        self.cv.notify_all();
    }

    /// Park until the generation moves past `seen`, or `backstop` elapses.
    fn wait_past(&self, seen: u64, backstop: Duration) {
        let g = self.generation.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.cv.wait_timeout_while(g, backstop, |g| *g == seen);
    }
}

/// See the module docs.
pub struct PaneOutput {
    /// The correlation key, for log lines only.
    key: String,
    /// Sender half of the output channel. `None` once closed — the reader
    /// sees EOF when the last sender drops.
    output_tx: Mutex<Option<OutputTx>>,
    /// Receiver half, taken exactly once by [`Self::take_chunks`].
    output_rx: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    /// The settled exit; `wait` parks on the condvar until it is `Some`.
    exit: Mutex<Option<Result<i32, String>>>,
    exit_cv: Condvar,
    /// Absolute source offset of the next byte this pane expects — the
    /// reconnect splice point.
    offset: AtomicU64,
    loss_marker: LossMarker,
    /// `Some(n)` for a bounded channel (see [`Self::new_bounded`]).
    capacity: Option<usize>,
    /// Wakes a producer waiting on a full bounded channel.
    room: Arc<Room>,
}

impl PaneOutput {
    /// A channel whose first bytes are `seed`, which begins at absolute
    /// source offset `start_offset`.
    pub fn new(
        key: impl Into<String>,
        seed: Vec<u8>,
        start_offset: u64,
        loss_marker: LossMarker,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let next = start_offset.saturating_add(seed.len() as u64);
        if !seed.is_empty() {
            // The receiver is alive (we hold it), so this cannot fail.
            let _ = tx.send(seed);
        }
        Self {
            key: key.into(),
            output_tx: Mutex::new(Some(OutputTx::Unbounded(tx))),
            output_rx: Mutex::new(Some(rx)),
            exit: Mutex::new(None),
            exit_cv: Condvar::new(),
            offset: AtomicU64::new(next),
            loss_marker,
            capacity: None,
            room: Arc::default(),
        }
    }

    /// An empty channel holding at most `capacity` chunks, beginning at
    /// absolute source offset `start_offset`. [`Self::push_output`] and
    /// [`Self::push_local`] WAIT while it is full (until the reader makes room
    /// or the channel is closed) — call them only from a thread whose waiting
    /// is the backpressure you want (a pump), never from an async task.
    pub fn new_bounded(
        key: impl Into<String>,
        start_offset: u64,
        loss_marker: LossMarker,
        capacity: usize,
    ) -> Self {
        let capacity = capacity.max(1);
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(capacity);
        Self {
            key: key.into(),
            output_tx: Mutex::new(Some(OutputTx::Bounded(tx))),
            output_rx: Mutex::new(Some(rx)),
            exit: Mutex::new(None),
            exit_cv: Condvar::new(),
            offset: AtomicU64::new(start_offset),
            loss_marker,
            capacity: Some(capacity),
            room: Arc::default(),
        }
    }

    /// How many chunks the channel holds before a producer blocks — `None`
    /// for an unbounded channel.
    pub fn capacity(&self) -> Option<usize> {
        self.capacity
    }

    /// Queue `chunk`; when `advance`, move the offset by its length. Every
    /// attempt is a NON-blocking send made UNDER the `output_tx` lock, and the
    /// offset moves under it too, so a chunk is either in the channel before
    /// `close_output` / `settle` takes that lock, or never delivered at all —
    /// RemotePaneIo's ordering guarantee ("nothing after exit"), kept with a
    /// bounded channel. A full bounded channel is retried with the lock
    /// RELEASED, so `close_output` never waits behind a slow reader; once it
    /// has run, the retry finds the slot empty and drops the chunk. Between
    /// retries the producer parks until the reader takes a chunk or the
    /// channel closes ([`Room`]).
    fn deliver(&self, chunk: Vec<u8>, advance: bool) -> bool {
        let len = chunk.len() as u64;
        let mut chunk = chunk;
        loop {
            let seen = self.room.generation();
            {
                let Ok(guard) = self.output_tx.lock() else {
                    return false;
                };
                let Some(tx) = guard.as_ref() else {
                    return false;
                };
                match tx.try_send(chunk) {
                    Ok(()) => {
                        if advance {
                            self.offset.fetch_add(len, Ordering::AcqRel);
                        }
                        return true;
                    }
                    Err(NotSent::Closed) => return false,
                    Err(NotSent::Full(back)) => chunk = back,
                }
            }
            self.room.wait_past(seen, FULL_CHANNEL_BACKSTOP);
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Absolute source offset of the next byte this pane expects.
    pub fn offset(&self) -> u64 {
        self.offset.load(Ordering::Acquire)
    }

    /// The receiving side of the channel, handed out once.
    pub fn take_chunks(&self) -> Result<PaneChunks, String> {
        let rx = self
            .output_rx
            .lock()
            .map_err(|e| format!("pane output reader lock poisoned: {e}"))?
            .take()
            .ok_or_else(|| "pane output reader already taken".to_string())?;
        Ok(PaneChunks {
            rx,
            pending: Vec::new(),
            pos: 0,
            room: Some(self.room.clone()),
            _wake_on_drop: Some(WakeOnDrop(self.room.clone())),
        })
    }

    /// Queue one chunk of SOURCE bytes, advancing the offset. Silently dropped
    /// once the channel is closed — a late frame after exit has nowhere to
    /// go, exactly like bytes after a local PTY's EOF.
    ///
    /// Returns whether the chunk was DELIVERED (queued and the offset
    /// advanced) — a caller that records receipts (`RemotePaneIo`'s
    /// interactivity) stamps one only then. An empty chunk delivers nothing.
    pub fn push_output(&self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        self.deliver(bytes.to_vec(), true)
    }

    /// True while the channel is open — false once the pane exited or was
    /// released, when a late frame goes nowhere.
    pub fn is_open(&self) -> bool {
        self.output_tx
            .lock()
            .map(|tx| tx.is_some())
            .unwrap_or(false)
    }

    /// Queue bytes that originate HERE (an in-band notice) without moving the
    /// offset, so the splice arithmetic stays anchored to the source stream.
    pub fn push_local(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.deliver(bytes.to_vec(), false);
    }

    /// Splice `buffer`, which begins at absolute source offset `start`: bytes
    /// this pane has already delivered are skipped, the rest is queued. A
    /// chunk that starts past what we have seen means the source produced
    /// more than its ring holds while we were not reading — the loss is
    /// written into the pane as an in-band marker (never silently) and the
    /// whole chunk is delivered after it.
    ///
    /// Returns whether the source's chunk counts as a RECEIPT: it delivered
    /// new bytes, or it added nothing new while the pane is still open (the
    /// source answered; we already had it). A chunk arriving after exit went
    /// nowhere and is not a receipt.
    pub fn splice(&self, start: u64, buffer: &[u8]) -> bool {
        let have = self.offset();
        let end = start.saturating_add(buffer.len() as u64);
        if have >= end {
            debug!(
                pane = %self.key,
                have,
                ring_end = end,
                "pane output: spliced chunk adds nothing new"
            );
            return self.is_open();
        }
        let skip = if have > start {
            (have - start) as usize
        } else {
            if have < start {
                self.note_gap(start - have);
            }
            0
        };
        // `push_output` advances the offset by the delivered length; align it
        // to the chunk's own start first so the arithmetic lands on `end`.
        self.offset
            .store(start.saturating_add(skip as u64), Ordering::Release);
        self.push_output(buffer.get(skip..).unwrap_or_default())
    }

    /// The source reported `[from, to)` gone before it reached us. Writes the
    /// marker for the part we had not already seen and moves the offset to
    /// `to`; a range entirely behind us is ignored.
    pub fn note_lost(&self, from: u64, to: u64) {
        let have = self.offset();
        if to <= have {
            return;
        }
        // Everything from the last byte we delivered up to `to` is missing —
        // including any part of `[have, from)` the source did not mention.
        debug!(pane = %self.key, from, to, have, "pane output: source reported a loss");
        self.note_gap(to - have);
        self.offset.store(to, Ordering::Release);
    }

    fn note_gap(&self, lost: u64) {
        warn!(
            pane = %self.key,
            lost_bytes = lost,
            "pane output: the source's ring rolled past bytes this pane never received"
        );
        self.push_local(&(self.loss_marker)(lost));
    }

    /// Settle the exit (first writer wins) and close the channel so a reader
    /// blocked in `read()` sees EOF.
    pub fn settle(&self, exit: Result<i32, String>) {
        if let Ok(mut slot) = self.exit.lock() {
            if slot.is_none() {
                *slot = Some(exit);
            }
        }
        self.exit_cv.notify_all();
        self.close_output();
    }

    /// True once `wait` has an answer.
    pub fn is_finished(&self) -> bool {
        self.exit.lock().map(|e| e.is_some()).unwrap_or(true)
    }

    /// Close the channel without settling the exit.
    pub fn close_output(&self) {
        if let Ok(mut tx) = self.output_tx.lock() {
            drop(tx.take());
        }
        // A producer parked on a full channel retries now, finds the slot
        // empty and returns "not delivered".
        self.room.bump();
    }

    /// Block until the exit is settled.
    pub fn wait(&self) -> Result<i32, String> {
        let mut slot = self
            .exit
            .lock()
            .map_err(|e| format!("pane exit lock poisoned: {e}"))?;
        loop {
            if let Some(exit) = slot.as_ref() {
                return exit.clone();
            }
            slot = self
                .exit_cv
                .wait(slot)
                .map_err(|e| format!("pane exit lock poisoned: {e}"))?;
        }
    }

    /// [`Self::wait`] bounded by `timeout`: `None` when the exit was not
    /// settled in time.
    pub fn wait_for(&self, timeout: Duration) -> Option<Result<i32, String>> {
        let deadline = Instant::now() + timeout;
        let mut slot = self.exit.lock().ok()?;
        loop {
            if let Some(exit) = slot.as_ref() {
                return Some(exit.clone());
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            if left.is_zero() {
                return None;
            }
            slot = self.exit_cv.wait_timeout(slot, left).ok()?.0;
        }
    }
}

/// A pane's output as a stream of chunks, each at most [`PTY_READ_BYTES`] long:
/// what [`super::pane_io::PaneIo::output`] hands the session's reader thread.
///
/// A channel rather than a blocking `Read`, because the consumer has something
/// to do when nothing arrives: a held synchronized-output frame must be flushed
/// on its time cap even though the child has gone quiet, and a thread parked in
/// `read()` cannot be told that. [`Self::recv_timeout`] can.
pub struct PaneChunks {
    rx: mpsc::Receiver<Vec<u8>>,
    /// Bytes already taken off the channel but not yet yielded.
    pending: Vec<u8>,
    pos: usize,
    /// Bumped on every chunk taken, so a producer waiting on a full bounded
    /// [`PaneOutput`] retries at once. `None` when the producer blocks in the
    /// channel's own `send`, which needs no waking.
    room: Option<Arc<Room>>,
    /// Bumps `room` once more when this is dropped. Declared AFTER `rx` so it
    /// runs after the receiver is gone: the woken producer's retry then sees
    /// the channel closed, not full, and returns at once instead of sleeping
    /// out the backstop.
    _wake_on_drop: Option<WakeOnDrop>,
}

/// See [`PaneChunks::_wake_on_drop`].
struct WakeOnDrop(Arc<Room>);

impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        self.0.bump();
    }
}

impl PaneChunks {
    /// Chunks from a channel whose producer blocks in `send` (or never blocks).
    pub fn from_receiver(rx: mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            pending: Vec::new(),
            pos: 0,
            room: None,
            _wake_on_drop: None,
        }
    }

    /// These chunks with `prefix` yielded before anything not yet taken.
    pub fn with_prefix(mut self, mut prefix: Vec<u8>) -> Self {
        prefix.extend_from_slice(&self.pending[self.pos..]);
        self.pending = prefix;
        self.pos = 0;
        self
    }

    /// The next chunk, waiting for as long as it takes. `Err` once every sender
    /// is gone and everything queued has been yielded.
    pub fn recv(&mut self) -> Result<Vec<u8>, mpsc::RecvError> {
        while self.pos >= self.pending.len() {
            let chunk = self.rx.recv()?;
            self.took(chunk);
        }
        Ok(self.next_piece())
    }

    /// [`Self::recv`], giving up after `timeout`. A chunk that is already here
    /// is returned even when `timeout` is zero.
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<Vec<u8>, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        while self.pos >= self.pending.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            let chunk = self.rx.recv_timeout(left)?;
            self.took(chunk);
        }
        Ok(self.next_piece())
    }

    /// An empty chunk carries nothing and is never yielded: both receive loops
    /// go round again on one.
    fn took(&mut self, chunk: Vec<u8>) {
        self.pending = chunk;
        self.pos = 0;
        if let Some(room) = &self.room {
            room.bump();
        }
    }

    /// The next at most [`PTY_READ_BYTES`] of `pending`, which is not empty.
    fn next_piece(&mut self) -> Vec<u8> {
        if self.pos == 0 && self.pending.len() <= PTY_READ_BYTES {
            return std::mem::take(&mut self.pending);
        }
        let end = (self.pos + PTY_READ_BYTES).min(self.pending.len());
        let piece = self.pending[self.pos..end].to_vec();
        self.pos = end;
        piece
    }
}

#[cfg(test)]
impl PaneChunks {
    /// Exactly `bytes`, then closed.
    pub(crate) fn from_bytes(bytes: Vec<u8>) -> Self {
        Self::empty().with_prefix(bytes)
    }

    /// Closed from the start.
    pub(crate) fn empty() -> Self {
        Self::from_receiver(mpsc::channel().1)
    }
}

/// Lets a test assert on the byte STREAM (`read_to_end`) without caring where
/// its chunk boundaries fall. Test-only on purpose: a production consumer
/// parked in `read()` is the defect [`PaneChunks`] exists to remove.
#[cfg(test)]
impl std::io::Read for PaneChunks {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pos >= self.pending.len() {
            match self.rx.recv() {
                Ok(chunk) => self.took(chunk),
                Err(mpsc::RecvError) => return Ok(0),
            }
        }
        let n = (self.pending.len() - self.pos).min(buf.len());
        buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn marker(n: u64) -> Vec<u8> {
        format!("<lost {n}>").into_bytes()
    }

    fn drain(out: &PaneOutput) -> Vec<u8> {
        let mut r = out.take_chunks().unwrap();
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        v
    }

    /// `note_lost` marks only the unseen part, moves the offset to the end of
    /// the range, and ignores a range already behind us.
    #[test]
    fn note_lost_marks_only_the_unseen_part() {
        let out = PaneOutput::new("k", b"abc".to_vec(), 0, marker);
        out.note_lost(0, 2); // behind us
        assert_eq!(out.offset(), 3);
        out.note_lost(1, 10); // [3, 10) unseen
        assert_eq!(out.offset(), 10);
        out.splice(10, b"XY");
        out.settle(Ok(0));
        assert_eq!(drain(&out), b"abc<lost 7>XY");
    }

    /// A reported range that starts PAST what we have still counts the bytes
    /// in between as lost (pty_holder review finding 8: `to - have`).
    #[test]
    fn pty_holder_note_lost_counts_from_the_last_delivered_byte() {
        let out = PaneOutput::new("k", b"abc".to_vec(), 0, marker);
        out.note_lost(5, 10);
        assert_eq!(out.offset(), 10);
        out.settle(Ok(0));
        assert_eq!(drain(&out), b"abc<lost 7>");
    }

    /// Review round 2, N8: nothing is delivered after `settle` /
    /// `close_output` — not even a chunk whose producer was already waiting on
    /// a full channel when the close happened. The reader gets what was queued
    /// before the close, then EOF; the waiting push reports "not delivered" and
    /// the offset does not count it.
    #[test]
    fn pty_holder_nothing_is_delivered_after_close() {
        let out = std::sync::Arc::new(PaneOutput::new_bounded("k", 0, marker, 1));
        assert!(out.push_output(b"first"));
        let producer = {
            let out = out.clone();
            std::thread::spawn(move || out.push_output(b"late"))
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !producer.is_finished(),
            "the second push waits on the full channel"
        );
        out.settle(Ok(0));
        assert_eq!(drain(&out), b"first", "nothing after the close");
        assert!(
            !producer.join().unwrap(),
            "the waiting push was not delivered"
        );
        assert_eq!(out.offset(), 5);
    }

    /// A bounded channel blocks its producer while full and releases it as the
    /// reader drains; nothing is dropped and the offset counts every byte.
    #[test]
    fn pty_holder_bounded_output_blocks_the_producer_instead_of_growing() {
        let out = std::sync::Arc::new(PaneOutput::new_bounded("k", 0, marker, 2));
        let producer = {
            let out = out.clone();
            std::thread::spawn(move || {
                for _ in 0..10 {
                    out.push_output(b"0123456789");
                }
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            out.offset() <= 30,
            "the producer ran ahead of a full channel"
        );
        let mut r = out.take_chunks().unwrap();
        let mut buf = [0u8; 100];
        let mut got = 0;
        while got < 100 {
            got += r.read(&mut buf).unwrap();
        }
        producer.join().unwrap();
        assert_eq!(out.offset(), 100);
    }

    /// Review follow-up L5: a producer waiting on a full channel is WOKEN by
    /// the reader taking a chunk — it does not sit out the backstop.
    #[test]
    fn pty_holder_full_channel_producer_is_woken_by_the_reader() {
        let out = std::sync::Arc::new(PaneOutput::new_bounded("k", 0, marker, 1));
        assert!(out.push_output(b"a"));
        let producer = {
            let out = out.clone();
            std::thread::spawn(move || {
                let t = Instant::now();
                let delivered = out.push_output(b"b");
                (delivered, t.elapsed())
            })
        };
        // Long enough for the producer to be parked, well past several of the
        // old 2 ms polls; far short of a backstop multiple.
        std::thread::sleep(Duration::from_millis(50));
        let mut r = out.take_chunks().unwrap();
        let mut one = [0u8; 1];
        let woke = Instant::now();
        r.read_exact(&mut one).unwrap();
        let (delivered, _) = producer.join().unwrap();
        assert!(delivered);
        assert!(
            woke.elapsed() < FULL_CHANNEL_BACKSTOP,
            "the producer waited out the backstop instead of being woken: {:?}",
            woke.elapsed()
        );
        out.settle(Ok(0));
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"b");
    }

    /// A queued chunk of any size comes out in pieces of at most
    /// `PTY_READ_BYTES`, byte-identical and in order, before the next one.
    #[test]
    fn pane_chunks_yields_bounded_pieces_in_order() {
        let out = PaneOutput::new("k", Vec::new(), 0, marker);
        let big: Vec<u8> = (0..3 * PTY_READ_BYTES + 1).map(|i| i as u8).collect();
        assert!(out.push_output(&big));
        assert!(out.push_output(b"next"));
        let mut chunks = out.take_chunks().unwrap();
        let pieces: Vec<Vec<u8>> = (0..4).map(|_| chunks.recv().unwrap()).collect();
        assert_eq!(
            pieces.iter().map(Vec::len).collect::<Vec<_>>(),
            [PTY_READ_BYTES, PTY_READ_BYTES, PTY_READ_BYTES, 1]
        );
        assert_eq!(pieces.concat(), big);
        // A piece still pending is served without waiting, like a queued chunk.
        assert_eq!(chunks.recv_timeout(Duration::ZERO).unwrap(), b"next");
        assert_eq!(
            chunks.recv_timeout(Duration::ZERO),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        out.settle(Ok(0));
        assert_eq!(
            chunks.recv_timeout(Duration::ZERO),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(chunks.recv().is_err());
    }

    /// A prefix comes before the pane's first byte, and an empty chunk is
    /// skipped rather than read as the end of the stream.
    #[test]
    fn pane_chunks_prefix_comes_first_and_empty_chunks_are_skipped() {
        let (tx, rx) = mpsc::channel();
        for chunk in [&b""[..], b"one", b"", b"two"] {
            tx.send(chunk.to_vec()).unwrap();
        }
        drop(tx);
        let mut chunks = PaneChunks::from_receiver(rx).with_prefix(b"notice".to_vec());
        assert_eq!(chunks.recv().unwrap(), b"notice");
        assert_eq!(chunks.recv().unwrap(), b"one");
        assert_eq!(chunks.recv_timeout(Duration::ZERO).unwrap(), b"two");
        assert!(chunks.recv().is_err());
    }

    /// A producer waiting on a full channel whose READER is dropped returns
    /// "not delivered" at once rather than after the backstop.
    #[test]
    fn pty_holder_dropped_reader_releases_a_waiting_producer() {
        let out = std::sync::Arc::new(PaneOutput::new_bounded("k", 0, marker, 1));
        assert!(out.push_output(b"a"));
        let reader = out.take_chunks().unwrap();
        let producer = {
            let out = out.clone();
            std::thread::spawn(move || out.push_output(b"b"))
        };
        std::thread::sleep(Duration::from_millis(50));
        let dropped = Instant::now();
        drop(reader);
        assert!(
            !producer.join().unwrap(),
            "nothing can deliver to a dropped reader"
        );
        assert!(
            dropped.elapsed() < FULL_CHANNEL_BACKSTOP,
            "the producer slept out the backstop: {:?}",
            dropped.elapsed()
        );
    }

    /// `wait_for` is bounded and sees a later settle; first settle wins.
    #[test]
    fn wait_for_is_bounded_and_first_settle_wins() {
        let out = PaneOutput::new("k", Vec::new(), 0, marker);
        assert!(out.wait_for(Duration::from_millis(20)).is_none());
        out.settle(Err("unknown".into()));
        out.settle(Ok(0));
        assert_eq!(out.wait_for(Duration::ZERO), Some(Err("unknown".into())));
        assert_eq!(out.wait(), Err("unknown".into()));
    }
}
