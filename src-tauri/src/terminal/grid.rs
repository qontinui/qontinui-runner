//! Server-side VT parser — per-session cell grid state.
//!
//! `Grid` consumes raw PTY output via `vte::Parser` and maintains a
//! coherent cell-grid snapshot of the terminal viewport. The frontend
//! fetches `GridSnapshot` once at mount and paints the final state in
//! a single write — no byte-stream replay, no scroll-off ambiguity.
//! See `plans/terminal-grid-snapshot.md` for the full design.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use unicode_width::UnicodeWidthChar;
use vte::{Params, Perform};

// ---- Color encoding ------------------------------------------------------

/// High byte 0x01 marks the "default" color sentinel. Low 24 bits hold
/// packed RGB (0xRRGGBB) for explicit colors. We pick 0x01 (not 0x00)
/// for the default tag so that an all-zero `u32` cell still renders as
/// black-on-black explicit color rather than "default" — keeps Default
/// derives unambiguous when callers want truly explicit black.
///
/// High bytes 0x10 to 0x1F mark the sixteen basic colours, which every terminal
/// shows in those of its own theme: 0x10 plus the colour's number. The low bits
/// hold its usual RGB.
pub const COLOR_DEFAULT: u32 = 0x0100_0000;
const COLOR_RGB_MASK: u32 = 0x00FF_FFFF;
const COLOR_BASIC: u32 = 0x1000_0000;

#[inline]
fn pack_rgb(r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

// ---- Attribute bitfield --------------------------------------------------

pub const ATTR_BOLD: u16 = 1 << 0;
pub const ATTR_ITALIC: u16 = 1 << 1;
pub const ATTR_UNDERLINE: u16 = 1 << 2;
pub const ATTR_INVERSE: u16 = 1 << 3;
pub const ATTR_DIM: u16 = 1 << 4;
pub const ATTR_STRIKE: u16 = 1 << 5;
/// Left half of a width-2 glyph; carries the actual char.
pub const ATTR_WIDE_LEFT: u16 = 1 << 6;
/// Right half of a width-2 glyph; sentinel cell, ch is ' '.
pub const ATTR_WIDE_RIGHT: u16 = 1 << 7;

// ---- Cell ----------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Cell {
    #[serde(rename = "c")]
    pub ch: char,
    pub fg: u32,
    pub bg: u32,
    #[serde(rename = "a")]
    pub attrs: u16,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: COLOR_DEFAULT,
            bg: COLOR_DEFAULT,
            attrs: 0,
        }
    }
}

// ---- Cursor --------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Default)]
pub struct Cursor {
    pub row: u16,
    pub col: u16,
    pub visible: bool,
}

/// What saving the cursor keeps: its place and the colours, not whether it is
/// visible. The default is what restoring gives when nothing was saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SavedCursor {
    pub row: u16,
    pub col: u16,
    pub fg: u32,
    pub bg: u32,
    #[serde(rename = "a")]
    pub attrs: u16,
}

impl Default for SavedCursor {
    fn default() -> Self {
        Self {
            row: 0,
            col: 0,
            fg: COLOR_DEFAULT,
            bg: COLOR_DEFAULT,
            attrs: 0,
        }
    }
}

/// The normal screen while a full-screen program shows the alternate one.
struct HiddenScreen {
    cells: Vec<Cell>,
    /// The cursor's row at the switch. A resize keeps this row.
    row: u16,
    saved: Option<SavedCursor>,
    scroll_top: u16,
    scroll_bottom: u16,
}

// ---- Size history --------------------------------------------------------

/// A size of the grid, and the place in the output from which it applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SizeChange {
    pub offset: u64,
    pub cols: u16,
    pub rows: u16,
}

/// How many of the rows above the normal screen a grid remembers.
const MAX_ROWS_ABOVE: usize = 200;

/// How many size changes a grid remembers; the oldest goes first.
const MAX_SIZE_CHANGES: usize = 32;

// ---- Grid ----------------------------------------------------------------

pub struct Grid {
    cols: u16,
    rows: u16,
    /// The screen that is shown. So are the saved cursor and the scroll region.
    cells: Vec<Cell>,
    cursor: Cursor,
    saved: Option<SavedCursor>,
    scroll_top: u16,
    scroll_bottom: u16,
    title: Option<String>,
    /// Pen state — applied to printed cells.
    cur_fg: u32,
    cur_bg: u32,
    cur_attrs: u16,
    /// A DEC private mode flag we observe but the grid itself does not gate
    /// cell mutation on: DEC 2026, read by the session reader thread via
    /// [`Grid::sync_output`] to coalesce a multi-read frame into one emit.
    sync_output: bool,
    /// When the currently-open DEC 2026 block opened (`None` while closed).
    /// A block open longer than [`SYNC_OUTPUT_TIMEOUT`] is treated as closed:
    /// see [`Grid::sync_output`].
    sync_output_opened_at: Option<Instant>,
    /// The normal screen while the alternate one is shown, `None` otherwise.
    normal: Option<Box<HiddenScreen>>,
    /// Where in the output the alternate screen was entered: the last
    /// [`Self::stream_end`] before the switch, so the switch itself is never
    /// before it. `None` on the normal screen.
    alt_since: Option<u64>,
    /// The sizes this grid has had, oldest first, never empty. A pane replays
    /// the output at the sizes it was written for.
    sizes: Vec<SizeChange>,
    /// Exclusive end, in the session's absolute output stream, of the bytes this
    /// grid has absorbed (`ring` / `terminal-output` offsets), taken at the
    /// last point where no escape sequence or UTF-8 character was open.
    /// Surfaced in the snapshot so a frontend that paints it knows which stream
    /// bytes the paint already contains, and can feed the rest to a fresh
    /// parser from a clean boundary. Set via [`Grid::absorb_stream`].
    stream_end: u64,
    /// Exclusive end of all absorbed bytes, an open sequence included: where
    /// the next read starts.
    read_end: u64,
    /// For each line that left the top of the normal screen, where the read
    /// that moved it starts. Oldest first, at most [`MAX_ROWS_ABOVE`].
    scrolled_at: VecDeque<u64>,
    /// The rows right above the normal screen, oldest first, without the blank
    /// end of each. They come back when the screen gets more rows.
    above: VecDeque<Vec<Cell>>,
    /// Tracks whether the absorbed stream is at a sequence boundary.
    stream_boundary: SequenceBoundary,
    /// DEC private mode 2004 — bracketed paste. Tracked here because it is the
    /// only place in the runner that sees EVERY output byte of a session and
    /// already parses DEC private modes; the frontend's copy lives inside a
    /// mounted xterm and is therefore unreadable for a pane that mounts nothing
    /// (manual-test-loop iter 24, item 6). Observe-only in the grid itself —
    /// the runner never *interprets* a paste, it only needs to know whether the
    /// foreground app asked for the `ESC[200~ … ESC[201~` envelope.
    bracketed_paste: bool,
    dirty: bool,
    /// Latest OSC 9999 agent-status sideband payload (raw, UNPARSED).
    /// Latest-wins: a payload that arrives before the reader thread drains
    /// the previous one supersedes it. See [`OSC_AGENT_STATUS`].
    agent_status_sideband: Option<String>,
    /// Bumped on every ACCEPTED OSC 9999 payload. The reader thread compares
    /// this across a chunk feed to detect "a new payload arrived" without
    /// locking twice or cloning on the common (no-sideband) path — the same
    /// cheap before/after shape the first-OSC-title detection already uses.
    /// Never reset, so a drained-then-refilled slot is still detectable.
    agent_status_sideband_seq: u64,
    /// Latest OSC 9999 `session_start` report (raw, UNPARSED) — the provider
    /// session id a `SessionStart` hook wrote to the PTY (plan
    /// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// D11). A SEPARATE slot from [`Self::agent_status_sideband`]: that one is
    /// latest-wins because a status is a level, and a report arriving in the
    /// same chunk as a status must not be the thing that loses. An arrival
    /// bumps the same [`Self::agent_status_sideband_seq`], so the reader
    /// thread's one before/after check covers both. See
    /// [`OSC_SESSION_START_TAG`].
    session_start_sideband: Option<String>,
}

// ---- OSC 9999 agent-status sideband --------------------------------------

/// OSC number carrying the agent-status sideband (plan
/// `2026-08-11-coord-hook-sourced-agent-status` §3.3, Channel 2).
///
/// Channel 1 is a Claude Code `PostToolUse` hook that POSTs tool-grain status
/// straight to coord. This sideband is the INDEPENDENT second channel: a
/// session whose hooks failed to install is then *degraded*, not invisible.
/// It rides the VT stream we already parse, so it costs one match arm rather
/// than a second transport.
pub const OSC_AGENT_STATUS: &[u8] = b"9999";

/// Hard cap on an accepted sideband payload.
///
/// A payload over the cap is DROPPED WHOLE, never truncated: a truncated JSON
/// document either fails to parse or — worse — parses as a *different* status
/// than the writer meant, and a wrong status is worse than no status. The
/// payload arrives over a PTY from whatever is running in the terminal, so it
/// is untrusted input and the cap is a bound, not a hint.
///
/// (`vte`'s own OSC buffer is a `Vec` under the `std` feature, i.e. unbounded,
/// so this cap is the only one in the path once the sequence is dispatched.)
pub const MAX_AGENT_STATUS_SIDEBAND_BYTES: usize = 8192;

/// The first parameter after [`OSC_AGENT_STATUS`] that marks a `SessionStart`
/// report rather than a status: `ESC ] 9999 ; session_start ; {json} BEL`.
///
/// A typed sub-tag, not a JSON key, so the grid routes the report without
/// parsing JSON on the PTY reader thread — and a status payload, which always
/// begins with `{`, can never be mistaken for one. Plan
/// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`, D11:
/// the hook-reported session id rides the PTY itself, needing no socket, port
/// or file. Bounded by the same [`MAX_AGENT_STATUS_SIDEBAND_BYTES`].
pub const OSC_SESSION_START_TAG: &[u8] = b"session_start";

/// How long a DEC 2026 synchronized-output block may stay open before the grid
/// stops reporting it.
///
/// A TUI that dies (or is killed) between `?2026h` and `?2026l` never sends
/// the close, and nothing else clears the flag. Without an expiry the session
/// reader's `SyncFrameCoalescer` then holds EVERY later chunk of that session
/// until the first read that returns after its 50 ms time cap — the pane runs
/// one read behind for the rest of the session, and a chunk followed by quiet
/// output stays invisible until the next byte arrives. 150 ms is
/// alacritty/vte's value for the same timeout (idea only; alacritty/vte is
/// Apache-2.0, no code taken): long enough for any real frame, which the
/// coalescer already caps at 50 ms / 256 KiB anyway.
pub const SYNC_OUTPUT_TIMEOUT: Duration = Duration::from_millis(150);

/// Rejoin an OSC 9999 payload's `;`-split parts (vte splits every `;`, so a
/// JSON body containing one arrives in pieces), or `None` when it is over
/// [`MAX_AGENT_STATUS_SIDEBAND_BYTES`] — dropped whole, never truncated — or
/// is not UTF-8. The size check runs BEFORE the joined payload is allocated:
/// `parts.len() - 1` is the count of separators the rejoin puts back.
fn join_sideband(parts: &[&[u8]]) -> Option<String> {
    let joined_len: usize =
        parts.iter().map(|p| p.len()).sum::<usize>() + parts.len().saturating_sub(1);
    if joined_len > MAX_AGENT_STATUS_SIDEBAND_BYTES {
        return None;
    }
    let mut raw = Vec::with_capacity(joined_len);
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            raw.push(b';');
        }
        raw.extend_from_slice(part);
    }
    String::from_utf8(raw).ok()
}

impl Grid {
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let cells = vec![Cell::default(); cols as usize * rows as usize];
        Self {
            cols,
            rows,
            cells,
            cursor: Cursor {
                row: 0,
                col: 0,
                visible: true,
            },
            saved: None,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            title: None,
            cur_fg: COLOR_DEFAULT,
            cur_bg: COLOR_DEFAULT,
            cur_attrs: 0,
            sync_output: false,
            sync_output_opened_at: None,
            normal: None,
            alt_since: None,
            sizes: vec![SizeChange {
                offset: 0,
                cols,
                rows,
            }],
            stream_end: 0,
            read_end: 0,
            scrolled_at: VecDeque::new(),
            above: VecDeque::new(),
            stream_boundary: SequenceBoundary::default(),
            bracketed_paste: false,
            dirty: false,
            agent_status_sideband: None,
            agent_status_sideband_seq: 0,
            session_start_sideband: None,
        }
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }
    pub fn rows(&self) -> u16 {
        self.rows
    }
    pub fn cursor(&self) -> Cursor {
        self.cursor
    }
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Whether the VT stream is currently inside a DEC mode 2026
    /// (synchronized output) block — i.e. a `?2026h` was seen with no
    /// matching `?2026l` yet. Full-screen TUIs (Claude Code) bracket a
    /// whole-frame redraw in `?2026h … ?2026l` so the terminal can swap the
    /// frame atomically. The reader thread reads this at the emit boundary to
    /// coalesce a multi-read frame into a single `terminal-output` event,
    /// killing mid-frame overdraw. Observe-only in the grid itself.
    ///
    /// A block open for [`SYNC_OUTPUT_TIMEOUT`] or longer reads as closed, so a
    /// TUI that died mid-frame stops holding later output. The stored flag is
    /// cleared on the next parser advance ([`GridPerformer::new`]).
    pub fn sync_output(&self) -> bool {
        self.sync_output_at(Instant::now())
    }

    /// [`Self::sync_output`] evaluated at `now` — the clock is a parameter so
    /// the expiry is testable without sleeping.
    pub fn sync_output_at(&self, now: Instant) -> bool {
        self.sync_output && !self.sync_output_expired_at(now)
    }

    fn sync_output_expired_at(&self, now: Instant) -> bool {
        self.sync_output_opened_at
            .is_some_and(|opened| now.saturating_duration_since(opened) >= SYNC_OUTPUT_TIMEOUT)
    }

    /// Clear a DEC 2026 block that has been open past [`SYNC_OUTPUT_TIMEOUT`].
    /// Runs before every parser advance, so a later `?2026h` in the same chunk
    /// opens a fresh block with a fresh clock.
    fn expire_stale_sync_output(&mut self, now: Instant) {
        if self.sync_output && self.sync_output_expired_at(now) {
            self.close_sync_output();
        }
    }

    fn open_sync_output(&mut self) {
        // Only the closed→open transition starts the clock: a repeated
        // `?2026h` inside an open block must not extend it, or a producer that
        // keeps re-opening without ever closing would never expire.
        if !self.sync_output {
            self.sync_output = true;
            self.sync_output_opened_at = Some(Instant::now());
        }
    }

    fn close_sync_output(&mut self) {
        self.sync_output = false;
        self.sync_output_opened_at = None;
    }

    /// Test hook: pretend the open DEC 2026 block opened `by` earlier.
    #[cfg(test)]
    pub(crate) fn backdate_sync_output_open(&mut self, by: Duration) {
        if let Some(opened) = self.sync_output_opened_at {
            self.sync_output_opened_at = Some(opened.checked_sub(by).expect("backdate"));
        }
    }

    /// Whether the foreground app has bracketed paste (DEC private mode 2004)
    /// enabled right now — i.e. a `?2004h` was seen with no matching `?2004l`.
    ///
    /// Read by `terminal_get_bracketed_paste` so the MOUNT-INDEPENDENT paste
    /// path can produce the same bytes as the mounted one. Before this existed
    /// the proxy hardcoded `false`, so one `pasteText` call delivered a raw
    /// keystroke stream to a virtualized pane and a properly enveloped paste to
    /// a mounted one — the same request, two different results, decided by
    /// whether the pane happened to be scrolled into view.
    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    /// Monotonic counter of ACCEPTED OSC 9999 sideband payloads. Read either
    /// side of a [`Grid::feed`] to learn whether a new payload arrived without
    /// taking a second lock or cloning the payload on the common path (no
    /// sideband at all). See [`OSC_AGENT_STATUS`].
    pub fn agent_status_sideband_seq(&self) -> u64 {
        self.agent_status_sideband_seq
    }

    /// Drain the latest OSC 9999 sideband payload, leaving the slot empty.
    /// The payload is RAW and UNTRUSTED — it came off a PTY. Parse and bound
    /// it (`terminal::agent_status_sideband`) before doing anything with it,
    /// and never log it verbatim. The seq counter is deliberately NOT reset:
    /// it counts arrivals, not pending items.
    pub fn take_agent_status_sideband(&mut self) -> Option<String> {
        self.agent_status_sideband.take()
    }

    /// Drain the latest OSC 9999 `session_start` report, leaving the slot
    /// empty. RAW and UNTRUSTED, exactly like
    /// [`Self::take_agent_status_sideband`]: parse it with
    /// `terminal::session_start_sideband` and never log it verbatim.
    pub fn take_session_start_sideband(&mut self) -> Option<String> {
        self.session_start_sideband.take()
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        let from = (self.cols, self.rows);
        let to = (cols, rows);
        // The alternate screen has no rows above it.
        let above = self.normal.is_none().then_some(&mut self.above);
        resize_screen(
            &mut self.cells,
            &mut self.cursor.row,
            &mut self.saved,
            above,
            from,
            to,
        );
        if let Some(normal) = &mut self.normal {
            resize_screen(
                &mut normal.cells,
                &mut normal.row,
                &mut normal.saved,
                Some(&mut self.above),
                from,
                to,
            );
            normal.scroll_top = 0;
            normal.scroll_bottom = rows - 1;
        }
        self.cols = cols;
        self.rows = rows;
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.cursor.col = self.cursor.col.min(cols - 1);
        self.note_size();
        self.dirty = true;
    }

    /// Record the present size at the present place in the output.
    fn note_size(&mut self) {
        let change = SizeChange {
            offset: self.stream_end,
            cols: self.cols,
            rows: self.rows,
        };
        match self.sizes.last_mut() {
            Some(last) if last.offset == change.offset => *last = change,
            _ => self.sizes.push(change),
        }
        if self.sizes.len() > MAX_SIZE_CHANGES {
            self.sizes.remove(0);
        }
    }

    /// The sizes that output from `start` on was written for: the last one at
    /// or before `start`, and all later ones.
    pub fn sizes_since(&self, start: u64) -> Vec<SizeChange> {
        let later = self.sizes.partition_point(|s| s.offset <= start);
        self.sizes[later.saturating_sub(1)..].to_vec()
    }

    /// Show the alternate screen, blank. The cursor and the colours stay.
    fn enter_alternate(&mut self) {
        if self.normal.is_some() {
            return;
        }
        let blank = vec![self.blank(); self.cells.len()];
        self.normal = Some(Box::new(HiddenScreen {
            cells: std::mem::replace(&mut self.cells, blank),
            row: self.cursor.row,
            saved: self.saved.take(),
            scroll_top: self.scroll_top,
            scroll_bottom: self.scroll_bottom,
        }));
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.alt_since = Some(self.stream_end);
        self.dirty = true;
    }

    /// Show the normal screen again. The cursor and the colours stay.
    fn leave_alternate(&mut self) {
        let Some(normal) = self.normal.take() else {
            return;
        };
        self.cells = normal.cells;
        self.saved = normal.saved;
        self.scroll_top = normal.scroll_top;
        self.scroll_bottom = normal.scroll_bottom;
        self.alt_since = None;
        self.dirty = true;
    }

    /// What [`Self::save_cursor`] keeps: the cursor's place and the colours.
    fn pen(&self) -> SavedCursor {
        SavedCursor {
            row: self.cursor.row,
            col: self.cursor.col,
            fg: self.cur_fg,
            bg: self.cur_bg,
            attrs: self.cur_attrs,
        }
    }

    fn save_cursor(&mut self) {
        self.saved = Some(self.pen());
    }

    fn restore_cursor(&mut self) {
        let saved = self.saved.unwrap_or_default();
        self.cursor.row = saved.row.min(self.rows - 1);
        self.cursor.col = saved.col.min(self.cols - 1);
        self.cur_fg = saved.fg;
        self.cur_bg = saved.bg;
        self.cur_attrs = saved.attrs;
    }

    /// `ESC c`: everything a program can have changed is as it was at first.
    fn reset(&mut self) {
        self.leave_alternate();
        self.clear();
        self.above.clear();
        self.cursor.visible = true;
        self.saved = None;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.reset_pen();
        self.bracketed_paste = false;
        self.close_sync_output();
    }

    /// Behind the last column the cursor waits for the next character, which
    /// then goes to the next row. What moves the cursor first takes it back.
    fn cursor_in_row(&mut self) {
        self.cursor.col = self.cursor.col.min(self.cols - 1);
    }

    pub fn clear(&mut self) {
        for cell in &mut self.cells {
            *cell = Cell::default();
        }
        self.cursor = Cursor {
            row: 0,
            col: 0,
            visible: self.cursor.visible,
        };
        self.dirty = true;
    }

    pub fn row_text(&self, row: u16) -> String {
        if row >= self.rows {
            return String::new();
        }
        let start = (row as usize) * (self.cols as usize);
        let end = start + self.cols as usize;
        let mut s = String::with_capacity(self.cols as usize);
        for cell in &self.cells[start..end] {
            if cell.attrs & ATTR_WIDE_RIGHT != 0 {
                continue;
            }
            s.push(cell.ch);
        }
        // Trim trailing whitespace per row for the buffer endpoint contract.
        let trimmed = s.trim_end().to_string();
        trimmed
    }

    /// The DIM attribute of each cell of `row`, indexed as [`Self::row_text`]'s
    /// characters are (wide-glyph right halves skipped, NOT trimmed), so entry
    /// `i` belongs to `row_text(row).chars().nth(i)`. Empty for a row off the
    /// grid. Claude Code paints its prompt ghost text (a suggestion, the
    /// placeholder) DIM and typed input normal, so this tells them apart where
    /// the text alone cannot.
    pub fn row_dim_mask(&self, row: u16) -> Vec<bool> {
        if row >= self.rows {
            return Vec::new();
        }
        let start = (row as usize) * (self.cols as usize);
        let end = start + self.cols as usize;
        self.cells[start..end]
            .iter()
            .filter(|cell| cell.attrs & ATTR_WIDE_RIGHT == 0)
            .map(|cell| cell.attrs & ATTR_DIM != 0)
            .collect()
    }

    pub fn lines(&self) -> Vec<String> {
        (0..self.rows).map(|r| self.row_text(r)).collect()
    }

    pub fn snapshot(&self) -> GridSnapshot {
        GridSnapshot {
            cols: self.cols,
            rows: self.rows,
            cursor: self.cursor,
            title: self.title.clone(),
            alt_screen: self.normal.is_some(),
            alt_since: self.alt_since,
            stream_offset: self.stream_boundary.resumable().then_some(self.stream_end),
            cells: self.cells.clone(),
        }
    }

    /// [`Self::snapshot`] with everything a pane needs to go on from it: the
    /// colours, the saved cursor and the scroll region, and the normal screen
    /// while the alternate one is shown.
    pub fn pane_snapshot(&self) -> PaneSnapshot {
        PaneSnapshot {
            grid: self.snapshot(),
            pen: self.pen(),
            saved: self.saved,
            region: (self.scroll_top, self.scroll_bottom),
            normal: self.normal.as_deref().map(|n| NormalScreen {
                cells: n.cells.clone(),
                saved: n.saved,
                region: (n.scroll_top, n.scroll_bottom),
            }),
            scrolled_at: {
                let most = self.rows as usize;
                let older = self.scrolled_at.len().saturating_sub(most);
                self.scrolled_at.iter().skip(older).copied().collect()
            },
        }
    }

    /// Record that the grid has absorbed `data`, which starts at absolute stream
    /// offset `start`. The stream end advances to the last byte boundary in
    /// `data` where no escape sequence or UTF-8 character is open, so the
    /// snapshot's `stream_offset` never falls inside one: a read boundary can
    /// split `ESC [ 3 8 ; 5 ;` from `1 9 6 m`, and a fresh xterm fed from the
    /// middle would print `196m` as text.
    pub fn absorb_stream(&mut self, start: u64, data: &[u8]) {
        if let Some(boundary) = self.stream_boundary.scan(data) {
            self.set_stream_end(start + boundary as u64);
        }
        self.read_end = self.read_end.max(start + data.len() as u64);
    }

    /// Advance the stream end to `end` (exclusive). Monotonic: an older offset
    /// never moves it back.
    fn set_stream_end(&mut self, end: u64) {
        self.stream_end = self.stream_end.max(end);
    }

    /// Feed bytes through a parser into this grid. The rest of a character that
    /// the last read ended within goes in alone: the parser drops what it finds
    /// behind it in the same call.
    pub fn feed(&mut self, parser: &mut vte::Parser, bytes: &[u8]) {
        let mut perf = GridPerformer::new(self);
        let rest = bytes.iter().take(3).take_while(|b| **b & 0xC0 == 0x80);
        let (rest, bytes) = bytes.split_at(rest.count());
        parser.advance(&mut perf, rest);
        parser.advance(&mut perf, bytes);
    }

    // ---- internal helpers ------------------------------------------------

    /// Accept (or reject) one OSC 9999 payload.
    ///
    /// `parts` is everything after the `9999;` introducer. `vte` splits an OSC
    /// on `;`, and a JSON payload may legitimately contain one (inside a tool
    /// name, say), so the parts are rejoined with `;` to reconstruct the
    /// writer's bytes verbatim rather than silently keeping only the first
    /// segment.
    ///
    /// Two rejections, both silent and both leaving the slot AND the seq
    /// counter untouched — an unaccepted payload must be indistinguishable
    /// from no payload for the reader thread's before/after check:
    ///
    /// * over [`MAX_AGENT_STATUS_SIDEBAND_BYTES`] — dropped whole, not
    ///   truncated (a truncated JSON body can parse as a *different* status);
    /// * not valid UTF-8.
    fn accept_agent_status_sideband(&mut self, parts: &[&[u8]]) {
        // `9999;session_start;{json}` is a SessionStart report, not a status.
        if parts.first() == Some(&OSC_SESSION_START_TAG) {
            if let Some(text) = join_sideband(&parts[1..]) {
                self.session_start_sideband = Some(text);
                self.agent_status_sideband_seq = self.agent_status_sideband_seq.wrapping_add(1);
            }
            return;
        }
        let Some(text) = join_sideband(parts) else {
            return;
        };
        self.agent_status_sideband = Some(text);
        self.agent_status_sideband_seq = self.agent_status_sideband_seq.wrapping_add(1);
    }

    fn idx(&self, row: u16, col: u16) -> usize {
        (row as usize) * (self.cols as usize) + col as usize
    }

    /// What an erased cell and a new row hold: nothing, on the present background.
    fn blank(&self) -> Cell {
        Cell {
            bg: self.cur_bg,
            ..Cell::default()
        }
    }

    /// The cells `start..end` of one row are about to be overwritten. A wide
    /// character with only one half among them goes: the other half gets `blank`.
    fn split_wide(&mut self, start: usize, end: usize, blank: Cell) {
        let cols = self.cols as usize;
        for (at, other) in [(start, start.wrapping_sub(1)), (end, end)] {
            if at % cols != 0 && self.cells[at].attrs & ATTR_WIDE_RIGHT != 0 {
                self.cells[other] = blank;
            }
        }
    }

    fn put_cell(&mut self, row: u16, col: u16, cell: Cell) {
        let i = self.idx(row, col);
        if let Some(slot) = self.cells.get_mut(i) {
            *slot = cell;
            self.dirty = true;
        }
    }

    fn clear_row_range(&mut self, row: u16, start_col: u16, end_col_exclusive: u16) {
        if row >= self.rows {
            return;
        }
        let start = self.idx(row, start_col.min(self.cols));
        let end = self.idx(row, end_col_exclusive.min(self.cols));
        let blank = self.blank();
        if start < end {
            self.split_wide(start, end, blank);
        }
        for cell in &mut self.cells[start..end] {
            *cell = blank;
        }
        self.dirty = true;
    }

    /// Move the cells from the cursor to the end of its row by `n` columns, to
    /// the right for `insert` and else to the left, and blank what gets free.
    fn shift_cells(&mut self, n: u16, insert: bool) {
        self.cursor_in_row();
        let start = self.idx(self.cursor.row, self.cursor.col);
        let end = self.idx(self.cursor.row, 0) + self.cols as usize;
        let n = (n as usize).min(end - start);
        let blank = self.blank();
        self.split_wide(start, start + if insert { 0 } else { n }, blank);
        let row = &mut self.cells[start..end];
        if insert {
            row.rotate_right(n);
            row[..n].fill(blank);
            if let Some(half) = row.iter_mut().last() {
                if half.attrs & ATTR_WIDE_LEFT != 0 {
                    *half = blank;
                }
            }
        } else {
            row.rotate_left(n);
            let kept = row.len() - n;
            row[kept..].fill(blank);
        }
        self.dirty = true;
    }

    fn scroll_up(&mut self, n: u16) {
        let top = self.scroll_top as usize;
        let bottom = self.scroll_bottom as usize;
        if top > bottom {
            return;
        }
        let region_rows = bottom - top + 1;
        let n = (n as usize).min(region_rows);
        let cols = self.cols as usize;
        let blank = self.blank();
        if top == 0 && self.normal.is_none() {
            self.scrolled_at
                .extend(std::iter::repeat_n(self.read_end, n));
            let over = self.scrolled_at.len().saturating_sub(MAX_ROWS_ABOVE);
            self.scrolled_at.drain(..over);
            keep_above(&mut self.above, self.cells[..n * cols].chunks(cols));
        }
        for r in top..=bottom {
            let src = r + n;
            if src <= bottom {
                let src_start = src * cols;
                let dst_start = r * cols;
                self.cells
                    .copy_within(src_start..src_start + cols, dst_start);
            } else {
                let dst_start = r * cols;
                for cell in &mut self.cells[dst_start..dst_start + cols] {
                    *cell = blank;
                }
            }
        }
        self.dirty = true;
    }

    fn newline(&mut self) {
        if self.cursor.row == self.scroll_bottom {
            self.scroll_up(1);
        } else if self.cursor.row + 1 < self.rows {
            self.cursor.row += 1;
        }
        self.cursor_in_row();
    }

    fn print_char(&mut self, ch: char) {
        let width = ch.width().unwrap_or(1) as u16;
        if width == 0 {
            return;
        }
        let space = Cell {
            ch: ' ',
            fg: self.cur_fg,
            bg: self.cur_bg,
            attrs: self.cur_attrs,
        };
        if self.cursor.col + width > self.cols {
            // Wrap. A wide character leaves the last column blank.
            if self.cursor.col < self.cols {
                let last = self.idx(self.cursor.row, self.cursor.col);
                self.split_wide(last, last + 1, space);
                self.cells[last] = space;
            }
            self.cursor.col = 0;
            self.newline();
        }
        let row = self.cursor.row.min(self.rows.saturating_sub(1));
        let col = self.cursor.col;
        let start = self.idx(row, col);
        self.split_wide(start, start + width as usize, space);
        if width == 2 {
            let left = Cell {
                ch,
                fg: self.cur_fg,
                bg: self.cur_bg,
                attrs: self.cur_attrs | ATTR_WIDE_LEFT,
            };
            let right = Cell {
                ch: ' ',
                fg: self.cur_fg,
                bg: self.cur_bg,
                attrs: self.cur_attrs | ATTR_WIDE_RIGHT,
            };
            self.put_cell(row, col, left);
            if col + 1 < self.cols {
                self.put_cell(row, col + 1, right);
            }
            self.cursor.col += 2;
        } else {
            let cell = Cell {
                ch,
                fg: self.cur_fg,
                bg: self.cur_bg,
                attrs: self.cur_attrs,
            };
            self.put_cell(row, col, cell);
            self.cursor.col += 1;
        }
    }

    fn handle_sgr(&mut self, params: &Params) {
        if params.is_empty() {
            self.reset_pen();
            return;
        }
        // One entry per `;`-separated parameter, each holding its `:` sub-
        // parameters. A colon group is ONE attribute (`4:2` is double
        // underline, `38:2::R:G:B` one colour) and its sub-parameters are
        // never read as SGR codes of their own: flattening them would turn a
        // trailing `2` into DIM — and DIM on the input row is how ghost text
        // is told from typed text.
        let groups: Vec<&[u16]> = params.iter().collect();
        let mut i = 0;
        while i < groups.len() {
            let group = groups[i];
            let p = group.first().copied().unwrap_or(0);
            match p {
                0 => self.reset_pen(),
                1 => self.cur_attrs |= ATTR_BOLD,
                2 => self.cur_attrs |= ATTR_DIM,
                3 => self.cur_attrs |= ATTR_ITALIC,
                // `4:0` is "no underline"; any other `4:n` style underlines.
                4 => {
                    if group.get(1) == Some(&0) {
                        self.cur_attrs &= !ATTR_UNDERLINE;
                    } else {
                        self.cur_attrs |= ATTR_UNDERLINE;
                    }
                }
                7 => self.cur_attrs |= ATTR_INVERSE,
                9 => self.cur_attrs |= ATTR_STRIKE,
                22 => self.cur_attrs &= !(ATTR_BOLD | ATTR_DIM),
                23 => self.cur_attrs &= !ATTR_ITALIC,
                24 => self.cur_attrs &= !ATTR_UNDERLINE,
                27 => self.cur_attrs &= !ATTR_INVERSE,
                29 => self.cur_attrs &= !ATTR_STRIKE,
                30..=37 => self.cur_fg = ansi_color_16(p as u8 - 30, false),
                90..=97 => self.cur_fg = ansi_color_16(p as u8 - 90, true),
                39 => self.cur_fg = COLOR_DEFAULT,
                40..=47 => self.cur_bg = ansi_color_16(p as u8 - 40, false),
                100..=107 => self.cur_bg = ansi_color_16(p as u8 - 100, true),
                49 => self.cur_bg = COLOR_DEFAULT,
                // 58 is the underline colour: the grid does not keep it, but
                // its parameters must be consumed like 38/48's, or a stray `2`
                // in `58;2;R;G;B` reads as DIM.
                38 | 48 | 58 => {
                    let color = if group.len() > 1 {
                        // Colon form, self-contained: `38:5:n`, `38:2:R:G:B`,
                        // or the ITU `38:2:CS:R:G:B` with a colour-space slot.
                        match group[1] {
                            5 => group.get(2).map(|&n| palette_256(n as u8)),
                            2 => {
                                let rgb = if group.len() >= 6 {
                                    &group[3..6]
                                } else {
                                    group.get(2..5).unwrap_or(&[])
                                };
                                (rgb.len() == 3)
                                    .then(|| pack_rgb(rgb[0] as u8, rgb[1] as u8, rgb[2] as u8))
                            }
                            _ => None,
                        }
                    } else {
                        // Semicolon form: the selector and values are the
                        // following parameters, consumed here.
                        let next = |k: usize| groups.get(i + k).and_then(|g| g.first()).copied();
                        match next(1) {
                            Some(5) if i + 2 < groups.len() => {
                                let n = next(2).unwrap_or(0) as u8;
                                i += 2;
                                Some(palette_256(n))
                            }
                            Some(2) if i + 4 < groups.len() => {
                                let (r, g, b) = (
                                    next(2).unwrap_or(0) as u8,
                                    next(3).unwrap_or(0) as u8,
                                    next(4).unwrap_or(0) as u8,
                                );
                                i += 4;
                                Some(pack_rgb(r, g, b))
                            }
                            _ => None,
                        }
                    };
                    if let Some(c) = color {
                        if p == 38 {
                            self.cur_fg = c;
                        } else if p == 48 {
                            self.cur_bg = c;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn reset_pen(&mut self) {
        self.cur_fg = COLOR_DEFAULT;
        self.cur_bg = COLOR_DEFAULT;
        self.cur_attrs = 0;
    }
}

/// Bring one screen from size `from` to size `to` (columns, rows), as the page's
/// terminal does. Columns are cut or padded. Of fewer rows, those below the
/// cursor's go first and then those at the top, so the cursor's row stays. More
/// rows come from `above` when the cursor is in the last one, and else, or when
/// there are none left, blank ones at the bottom.
fn resize_screen(
    cells: &mut Vec<Cell>,
    cursor_row: &mut u16,
    saved: &mut Option<SavedCursor>,
    above: Option<&mut VecDeque<Vec<Cell>>>,
    from: (u16, u16),
    to: (u16, u16),
) {
    let gone = (*cursor_row + 1).saturating_sub(to.1);
    let cols = from.0 as usize;
    let mut back = Vec::new();
    if let Some(above) = above {
        keep_above(above, cells[..gone as usize * cols].chunks(cols));
        if *cursor_row + 1 == from.1 {
            let on_screen = cells.chunks(cols).skip(gone as usize);
            let more = rows_that_fit(above, on_screen.take(*cursor_row as usize + 1), from, to);
            back.extend(above.drain(above.len() - more..));
        }
    }
    let mut resized = vec![Cell::default(); to.0 as usize * to.1 as usize];
    let old = cells.chunks(cols).skip(gone as usize);
    let rows = back.iter().map(Vec::as_slice).chain(old);
    for (new, old) in resized.chunks_mut(to.0 as usize).zip(rows) {
        let width = new.len().min(old.len());
        new[..width].copy_from_slice(&old[..width]);
    }
    *cells = resized;
    let back = back.len() as u16;
    *cursor_row = *cursor_row - gone + back;
    if let Some(saved) = saved {
        saved.row = saved.row.saturating_sub(gone) + back;
        saved.col = saved.col.min(to.0 - 1);
    }
}

/// A row without its blank end.
fn used(row: &[Cell]) -> &[Cell] {
    let last = row.iter().rposition(|cell| *cell != Cell::default());
    &row[..last.map_or(0, |last| last + 1)]
}

/// How many rows of `above` come back to a screen with more rows. The page's
/// terminal wraps a row that is too long now, so fewer of them fit.
fn rows_that_fit<'a>(
    above: &VecDeque<Vec<Cell>>,
    on_screen: impl Iterator<Item = &'a [Cell]>,
    from: (u16, u16),
    to: (u16, u16),
) -> usize {
    let wrapped = |row: &[Cell]| used(row).len().div_ceil(to.0 as usize).max(1);
    let mut free = (to.1 as usize).saturating_sub(on_screen.map(wrapped).sum());
    let more = to.1.saturating_sub(from.1) as usize;
    let fits = above.iter().rev().take(more).take_while(|row| {
        let needed = wrapped(row);
        let fits = needed <= free;
        free = free.saturating_sub(needed);
        fits
    });
    fits.count()
}

/// Keep the rows that leave the top of the normal screen.
fn keep_above<'a>(above: &mut VecDeque<Vec<Cell>>, rows: impl Iterator<Item = &'a [Cell]>) {
    for row in rows {
        above.push_back(used(row).to_vec());
    }
    let over = above.len().saturating_sub(MAX_ROWS_ABOVE);
    above.drain(..over);
}

// ---- Sequence boundary ---------------------------------------------------

/// Where an escape sequence or UTF-8 character open across a read would leave
/// a parser. A coarse model of the VT500 state machine `vte` 0.15 implements
/// (whose own state is private): enough to tell "between sequences" from
/// "inside one", which is all [`Grid::absorb_stream`] needs. It follows vte
/// where vte and the frontend's parser could disagree on where a sequence
/// ends: a raw 0x9C (8-bit ST) ends a DCS, as in vte's passthrough, but not
/// SOS / PM / APC, which vte ends only on ESC, CAN or SUB.
///
/// Known divergence, between the parsers rather than in this tracker: vte
/// decodes UTF-8 in ground, so a UTF-8-encoded C1 (`C2 9C`, U+009C) is a
/// character to it, while a parser that honours C1 controls in UTF-8 may act
/// on it. This tracker sides with vte, which drew the grid being painted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SeqState {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    /// OSC: ends at BEL, or at ST (`ESC \`, via `Escape`).
    Osc,
    /// DCS: ends at ST (via `Escape`) or a raw 0x9C.
    Dcs,
    /// SOS, PM, APC: end at ST (via `Escape`).
    SosPmApc,
}

#[derive(Clone, Copy, Debug, Default)]
struct SequenceBoundary {
    state: SeqState,
    /// UTF-8 continuation bytes still owed by the character in progress.
    utf8_left: u8,
    /// The open sequence has had a C0 control EXECUTED inside it (vte, like
    /// xterm, executes C0 in ESC and CSI states). The grid already shows its
    /// effect, so resuming a fresh parser from before the sequence would apply
    /// it twice: while this holds, no clean resume point exists.
    executed_c0: bool,
}

impl SequenceBoundary {
    fn at_boundary(&self) -> bool {
        self.state == SeqState::Ground && self.utf8_left == 0
    }

    /// Whether the last boundary is still a faithful resume point: nothing past
    /// it has already changed the grid.
    fn resumable(&self) -> bool {
        !self.executed_c0
    }

    /// Feed `data`; return the index just past the last byte after which the
    /// stream was at a boundary (`Some(0)` when only the start was), or `None`
    /// when no point in `data` was.
    fn scan(&mut self, data: &[u8]) -> Option<usize> {
        let mut last = self.at_boundary().then_some(0);
        for (i, &b) in data.iter().enumerate() {
            self.step(b);
            if self.at_boundary() {
                last = Some(i + 1);
            }
        }
        last
    }

    fn step(&mut self, b: u8) {
        if self.state != SeqState::Ground {
            // "Anywhere" transitions: CAN and SUB abort a sequence, ESC starts
            // one. BEL ends an OSC; a raw 0x9C ends a DCS.
            let next = match (b, self.state) {
                (0x18 | 0x1A, _) => Some(SeqState::Ground),
                (0x1B, _) => Some(SeqState::Escape),
                (0x07, SeqState::Osc) | (0x9C, SeqState::Dcs) => Some(SeqState::Ground),
                _ => None,
            };
            if let Some(next) = next {
                self.state = next;
                self.executed_c0 &= next != SeqState::Ground;
                return;
            }
            if matches!(b, 0x00..=0x17 | 0x19 | 0x1C..=0x1F)
                && matches!(
                    self.state,
                    SeqState::Escape | SeqState::EscapeIntermediate | SeqState::Csi
                )
            {
                self.executed_c0 = true;
                return;
            }
        }
        self.state = match self.state {
            SeqState::Ground => {
                if self.utf8_left > 0 {
                    if (0x80..=0xBF).contains(&b) {
                        self.utf8_left -= 1;
                        return;
                    }
                    // Invalid continuation: the character is abandoned, and
                    // this byte starts afresh.
                    self.utf8_left = 0;
                }
                match b {
                    0x1B => SeqState::Escape,
                    0xC2..=0xDF => {
                        self.utf8_left = 1;
                        SeqState::Ground
                    }
                    0xE0..=0xEF => {
                        self.utf8_left = 2;
                        SeqState::Ground
                    }
                    0xF0..=0xF4 => {
                        self.utf8_left = 3;
                        SeqState::Ground
                    }
                    // ASCII, C0, and bytes that cannot start UTF-8 (0x80..=0xC1,
                    // 0xF5..=0xFF), which a decoder replaces on the spot.
                    _ => SeqState::Ground,
                }
            }
            SeqState::Escape => match b {
                0x20..=0x2F => SeqState::EscapeIntermediate,
                b'[' => SeqState::Csi,
                b']' => SeqState::Osc,
                b'P' => SeqState::Dcs,
                b'X' | b'^' | b'_' => SeqState::SosPmApc,
                0x30..=0x7E => SeqState::Ground,
                _ => SeqState::Escape,
            },
            SeqState::EscapeIntermediate => match b {
                0x30..=0x7E => SeqState::Ground,
                _ => SeqState::EscapeIntermediate,
            },
            SeqState::Csi => match b {
                0x40..=0x7E => SeqState::Ground,
                _ => SeqState::Csi,
            },
            state @ (SeqState::Osc | SeqState::Dcs | SeqState::SosPmApc) => state,
        };
        if self.state == SeqState::Ground {
            self.executed_c0 = false;
        }
    }
}

// ---- Wire format ---------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
pub struct GridSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub cursor: Cursor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// True when the alternate screen is shown (DEC modes 47, 1047, 1049).
    /// `cells` are then that screen's; the frontend bootstrap paint hard-skips
    /// them rather than overlay them onto the normal screen of a fresh xterm.
    /// See `paintGrid.ts` / `TerminalInstance.tsx`.
    pub alt_screen: bool,
    /// Where in the output the alternate screen was entered; absent on the
    /// normal screen. A pane that has the output from there on knows the whole
    /// picture and is not painted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_since: Option<u64>,
    /// Exclusive end, in the absolute output stream, of the bytes this
    /// snapshot reflects. A pane that paints the snapshot already shows every
    /// stream byte before this offset, so it must not replay them on top of the
    /// paint (`TerminalInstance.tsx`, the reconnect path).
    ///
    /// `None` while the stream is inside an escape sequence that has already
    /// changed the grid (a C0 control executed inside a CSI): resuming from
    /// before it would apply that control twice, so there is no faithful
    /// resume point, and the reconnect path replays from the ring instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_offset: Option<u64>,
    pub cells: Vec<Cell>,
}

impl GridSnapshot {
    /// Every colour as RGB or the default, for readers that do not know the
    /// numbers of the basic ones.
    pub fn with_plain_colors(mut self) -> Self {
        for color in self.cells.iter_mut().flat_map(|c| [&mut c.fg, &mut c.bg]) {
            if *color & COLOR_BASIC != 0 {
                *color &= COLOR_RGB_MASK;
            }
        }
        self
    }
}

/// [`Grid::pane_snapshot`]: what the answer of `terminal_get_grid` carries.
#[derive(Clone, Debug, Serialize)]
pub struct PaneSnapshot {
    #[serde(flatten)]
    pub grid: GridSnapshot,
    /// The cursor's place and the colours of the next character.
    pub pen: SavedCursor,
    /// The saved cursor of the screen that is shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<SavedCursor>,
    /// The first and the last row of its scroll region.
    pub region: (u16, u16),
    /// The normal screen, while the alternate one is shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normal: Option<NormalScreen>,
    /// For the last lines that left the top of the normal screen, at most one
    /// screen of them, where in the output that happened. A pane that lacks
    /// output learns from it how far its screen has moved on.
    pub scrolled_at: Vec<u64>,
}

/// The screen a full-screen program gives back when it ends.
#[derive(Clone, Debug, Serialize)]
pub struct NormalScreen {
    pub cells: Vec<Cell>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<SavedCursor>,
    pub region: (u16, u16),
}

// ---- Text snapshot, search, diff ----------------------------------------
//
// Higher-level helpers that operate on the rendered grid as text. These
// are what consumers (the agentic verifier, automated tests, the UI Bridge
// cell-content test pattern) should reach for instead of poking at cells
// or replaying byte streams.

/// Compact text-only view of a grid. Stable wire shape — safe to consume
/// from the verification module, mobile bridge, automated tests.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextSnapshot {
    pub cols: u16,
    pub rows: u16,
    /// Each row's rendered text, trimmed-right.
    pub lines: Vec<String>,
    /// Lines joined with `\n`, suitable for pasting into a verifier prompt.
    pub text: String,
    pub cursor_row: u16,
    pub cursor_col: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// One match from `Grid::search`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
    /// The full row text (trimmed-right) where the match was found.
    pub line: String,
}

/// Errors `Grid::search` can return when the caller passes a regex.
#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("invalid regex: {0}")]
    InvalidRegex(String),
}

/// One row-level change between two grids.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LineChange {
    /// Row exists in `b` but not `a` (rows added on the larger grid).
    Added { row: u16, after: String },
    /// Row exists in `a` but not `b` (rows removed on the smaller grid).
    Removed { row: u16, before: String },
    /// Row index exists in both but the rendered text differs.
    Modified {
        row: u16,
        before: String,
        after: String,
    },
}

/// Result of `Grid::diff_lines`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GridDiff {
    pub a_rows: u16,
    pub b_rows: u16,
    pub changes: Vec<LineChange>,
}

impl Grid {
    /// Cheap text-only view for verifiers / external tools. The
    /// `lines` and `text` fields contain the same data in two shapes:
    /// `lines` for row-level access, `text` for prompt insertion.
    pub fn text_snapshot(&self) -> TextSnapshot {
        let lines = self.lines();
        let text = lines.join("\n");
        TextSnapshot {
            cols: self.cols,
            rows: self.rows,
            lines,
            text,
            cursor_row: self.cursor.row,
            cursor_col: self.cursor.col,
            title: self.title.clone(),
        }
    }

    /// Search the rendered grid for `needle`. When `regex` is true, the
    /// needle is compiled as a regex; otherwise it's a case-sensitive
    /// substring match. Returns at most one hit per row (the leftmost),
    /// matching how a user would scan the screen.
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    pub fn search(&self, needle: &str, regex: bool) -> Result<Vec<SearchHit>, SearchError> {
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let mut hits = Vec::new();
        if regex {
            let re =
                regex::Regex::new(needle).map_err(|e| SearchError::InvalidRegex(e.to_string()))?;
            for row in 0..self.rows {
                let line = self.row_text(row);
                if let Some(m) = re.find(&line) {
                    // Byte offsets → char-column offsets. Row text is
                    // typically ASCII for terminal output, but be safe.
                    let start_col = line[..m.start()].chars().count() as u16;
                    let end_col = line[..m.end()].chars().count() as u16;
                    hits.push(SearchHit {
                        row,
                        start_col,
                        end_col,
                        line,
                    });
                }
            }
        } else {
            for row in 0..self.rows {
                let line = self.row_text(row);
                if let Some(byte_idx) = line.find(needle) {
                    let start_col = line[..byte_idx].chars().count() as u16;
                    let end_col = start_col + needle.chars().count() as u16;
                    hits.push(SearchHit {
                        row,
                        start_col,
                        end_col,
                        line,
                    });
                }
            }
        }
        Ok(hits)
    }

    /// Row-by-row diff of two grids. Identical rows are omitted; only
    /// rows that differ — added, removed, or modified — show up in the
    /// `changes` list.
    pub fn diff_lines(&self, other: &Grid) -> GridDiff {
        let a_lines = self.lines();
        let b_lines = other.lines();
        let common = a_lines.len().min(b_lines.len());
        let mut changes = Vec::new();

        for row in 0..common {
            if a_lines[row] != b_lines[row] {
                changes.push(LineChange::Modified {
                    row: row as u16,
                    before: a_lines[row].clone(),
                    after: b_lines[row].clone(),
                });
            }
        }
        if a_lines.len() > common {
            for row in common..a_lines.len() {
                changes.push(LineChange::Removed {
                    row: row as u16,
                    before: a_lines[row].clone(),
                });
            }
        } else if b_lines.len() > common {
            for row in common..b_lines.len() {
                changes.push(LineChange::Added {
                    row: row as u16,
                    after: b_lines[row].clone(),
                });
            }
        }

        GridDiff {
            a_rows: self.rows,
            b_rows: other.rows,
            changes,
        }
    }
}

// ---- 256-color palette ---------------------------------------------------

fn ansi_color_16(idx: u8, bright: bool) -> u32 {
    // Standard xterm 16-color palette.
    static BASE: [(u8, u8, u8); 8] = [
        (0, 0, 0),
        (205, 0, 0),
        (0, 205, 0),
        (205, 205, 0),
        (0, 0, 238),
        (205, 0, 205),
        (0, 205, 205),
        (229, 229, 229),
    ];
    static BRIGHT: [(u8, u8, u8); 8] = [
        (127, 127, 127),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (92, 92, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    let (r, g, b) = if bright {
        BRIGHT[idx as usize & 7]
    } else {
        BASE[idx as usize & 7]
    };
    let number = (idx as u32 & 7) + if bright { 8 } else { 0 };
    COLOR_BASIC | number << 24 | pack_rgb(r, g, b)
}

fn palette_256(n: u8) -> u32 {
    if n < 16 {
        ansi_color_16(n & 7, n >= 8)
    } else if n < 232 {
        // 6x6x6 cube
        let v = n - 16;
        let r_idx = v / 36;
        let g_idx = (v % 36) / 6;
        let b_idx = v % 6;
        let map = |i: u8| -> u8 {
            if i == 0 {
                0
            } else {
                55 + i * 40
            }
        };
        pack_rgb(map(r_idx), map(g_idx), map(b_idx))
    } else {
        // grayscale 24-step
        let v = 8 + (n - 232) * 10;
        pack_rgb(v, v, v)
    }
}

// ---- Performer -----------------------------------------------------------

pub struct GridPerformer<'a> {
    grid: &'a mut Grid,
}

impl<'a> GridPerformer<'a> {
    /// Every parser advance goes through here, so this is where a DEC 2026
    /// block left open past [`SYNC_OUTPUT_TIMEOUT`] is cleared.
    pub fn new(grid: &'a mut Grid) -> Self {
        grid.expire_stale_sync_output(Instant::now());
        Self { grid }
    }
}

#[inline]
fn first_param(params: &Params, default: u16) -> u16 {
    params
        .iter()
        .next()
        .and_then(|p| p.first().copied())
        .filter(|v| *v != 0)
        .unwrap_or(default)
}

#[inline]
fn first_param_default_zero(params: &Params, default: u16) -> u16 {
    params
        .iter()
        .next()
        .and_then(|p| p.first().copied())
        .unwrap_or(default)
}

impl<'a> Perform for GridPerformer<'a> {
    fn print(&mut self, c: char) {
        self.grid.print_char(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' => self.grid.newline(),
            b'\r' => self.grid.cursor.col = 0,
            b'\x08' => {
                self.grid.cursor_in_row();
                if self.grid.cursor.col > 0 {
                    self.grid.cursor.col -= 1;
                }
            }
            b'\t' => {
                let cols = self.grid.cols;
                if self.grid.cursor.col < cols {
                    let next = ((self.grid.cursor.col / 8) + 1) * 8;
                    self.grid.cursor.col = next.min(cols.saturating_sub(1));
                }
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        // A marker makes another sequence of it: Claude Code sends `CSI ? u`,
        // which restores no cursor, and vi `CSI > 4 m`, which underlines nothing.
        let private = intermediates == b"?";
        if !(intermediates.is_empty() || private && matches!(action, 'h' | 'l' | 'J' | 'K')) {
            return;
        }
        match action {
            'H' | 'f' => {
                let row = first_param(params, 1).saturating_sub(1);
                let col = params
                    .iter()
                    .nth(1)
                    .and_then(|p| p.first().copied())
                    .filter(|v| *v != 0)
                    .unwrap_or(1)
                    .saturating_sub(1);
                self.grid.cursor.row = row.min(self.grid.rows.saturating_sub(1));
                self.grid.cursor.col = col.min(self.grid.cols.saturating_sub(1));
            }
            'A' => {
                self.grid.cursor_in_row();
                let n = first_param(params, 1);
                let row = self.grid.cursor.row;
                let top = if row < self.grid.scroll_top {
                    0
                } else {
                    self.grid.scroll_top
                };
                self.grid.cursor.row = row.saturating_sub(n).max(top);
            }
            'B' => {
                self.grid.cursor_in_row();
                let n = first_param(params, 1);
                let row = self.grid.cursor.row;
                let bottom = if row > self.grid.scroll_bottom {
                    self.grid.rows - 1
                } else {
                    self.grid.scroll_bottom
                };
                self.grid.cursor.row = row.saturating_add(n).min(bottom);
            }
            'C' => {
                self.grid.cursor_in_row();
                let n = first_param(params, 1);
                self.grid.cursor.col = self
                    .grid
                    .cursor
                    .col
                    .saturating_add(n)
                    .min(self.grid.cols.saturating_sub(1));
            }
            'D' => {
                self.grid.cursor_in_row();
                let n = first_param(params, 1);
                self.grid.cursor.col = self.grid.cursor.col.saturating_sub(n);
            }
            // CHA / HPA — cursor to an absolute column (1-based), row kept.
            // Claude Code's diff renderer leans on CHA to skip cells it
            // believes unchanged (`SAFE\x1b[8GTO`); ignoring it shifted every
            // later glyph left, so the grid dropped blanks and letters
            // (`✻Brewed for 1m 16s ·dne 9:09 AM`) and the idle predicate's
            // finished-turn matcher could not read the line.
            'G' | '`' => {
                let col = first_param(params, 1).saturating_sub(1);
                self.grid.cursor.col = col.min(self.grid.cols.saturating_sub(1));
            }
            // VPA — cursor to an absolute row (1-based), column kept.
            'd' => {
                self.grid.cursor_in_row();
                let row = first_param(params, 1).saturating_sub(1);
                self.grid.cursor.row = row.min(self.grid.rows.saturating_sub(1));
            }
            'J' => {
                let mode = first_param_default_zero(params, 0);
                let cols = self.grid.cols;
                let rows = self.grid.rows;
                match mode {
                    0 => {
                        // From cursor to end of screen.
                        let row = self.grid.cursor.row;
                        let col = self.grid.cursor.col;
                        self.grid.clear_row_range(row, col, cols);
                        for r in (row + 1)..rows {
                            self.grid.clear_row_range(r, 0, cols);
                        }
                    }
                    1 => {
                        let row = self.grid.cursor.row;
                        let col = self.grid.cursor.col;
                        for r in 0..row {
                            self.grid.clear_row_range(r, 0, cols);
                        }
                        self.grid.clear_row_range(row, 0, col + 1);
                    }
                    2 => {
                        for r in 0..rows {
                            self.grid.clear_row_range(r, 0, cols);
                        }
                    }
                    // The rows above the screen.
                    3 => self.grid.above.clear(),
                    _ => {}
                }
            }
            'K' => {
                let mode = first_param_default_zero(params, 0);
                let cols = self.grid.cols;
                let row = self.grid.cursor.row;
                let col = self.grid.cursor.col;
                match mode {
                    0 => self.grid.clear_row_range(row, col, cols),
                    1 => self.grid.clear_row_range(row, 0, col + 1),
                    2 => self.grid.clear_row_range(row, 0, cols),
                    _ => {}
                }
            }
            // ICH, DCH and ECH. Bash sends the first two when a line is edited in its
            // middle.
            '@' => self.grid.shift_cells(first_param(params, 1), true),
            'P' => self.grid.shift_cells(first_param(params, 1), false),
            'X' => {
                self.grid.cursor_in_row();
                let Cursor { row, col, .. } = self.grid.cursor;
                let end = col.saturating_add(first_param(params, 1));
                self.grid.clear_row_range(row, col, end);
            }
            'm' => self.grid.handle_sgr(params),
            'r' => {
                let top = first_param(params, 1).saturating_sub(1);
                let bottom = params
                    .iter()
                    .nth(1)
                    .and_then(|p| p.first().copied())
                    .filter(|v| *v != 0)
                    .unwrap_or(self.grid.rows)
                    .saturating_sub(1);
                let bottom = bottom.min(self.grid.rows.saturating_sub(1));
                if top < bottom {
                    self.grid.scroll_top = top;
                    self.grid.scroll_bottom = bottom;
                    self.grid.cursor.row = 0;
                    self.grid.cursor.col = 0;
                }
            }
            'h' if private => {
                for p in params.iter().flatten() {
                    match *p {
                        25 => self.grid.cursor.visible = true,
                        47 | 1047 => self.grid.enter_alternate(),
                        1048 => self.grid.save_cursor(),
                        1049 => {
                            self.grid.save_cursor();
                            self.grid.enter_alternate();
                        }
                        2004 => self.grid.bracketed_paste = true,
                        2026 => self.grid.open_sync_output(),
                        _ => {}
                    }
                }
            }
            'l' if private => {
                for p in params.iter().flatten() {
                    match *p {
                        25 => self.grid.cursor.visible = false,
                        47 | 1047 => self.grid.leave_alternate(),
                        1048 => self.grid.restore_cursor(),
                        1049 => {
                            self.grid.leave_alternate();
                            self.grid.restore_cursor();
                        }
                        2004 => self.grid.bracketed_paste = false,
                        2026 => self.grid.close_sync_output(),
                        _ => {}
                    }
                }
            }
            's' => self.grid.save_cursor(),
            'u' => self.grid.restore_cursor(),
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if params.len() < 2 {
            return;
        }
        let kind = params[0];
        if kind == b"0" || kind == b"2" {
            if let Ok(s) = std::str::from_utf8(params[1]) {
                self.grid.title = Some(s.to_string());
            }
        } else if kind == OSC_AGENT_STATUS {
            self.grid.accept_agent_status_sideband(&params[1..]);
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        if !intermediates.is_empty() {
            return;
        }
        match byte {
            b'7' => self.grid.save_cursor(),
            b'8' => self.grid.restore_cursor(),
            b'c' => self.grid.reset(),
            _ => {}
        }
    }
}

// ---- Tests ---------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed `reads` as the session reader would, from stream offset 0, and
    /// return the snapshot's `stream_offset` after each.
    fn offsets_after(reads: &[&[u8]]) -> Vec<u64> {
        let mut grid = Grid::new(80, 24);
        let mut parser = vte::Parser::new();
        let mut start = 0u64;
        reads
            .iter()
            .map(|r| {
                grid.feed(&mut parser, r);
                grid.absorb_stream(start, r);
                start += r.len() as u64;
                grid.snapshot().stream_offset.expect("a resumable boundary")
            })
            .collect()
    }

    #[test]
    fn stream_offset_tracks_absorbed_bytes() {
        assert_eq!(Grid::new(80, 24).snapshot().stream_offset, Some(0));
        assert_eq!(offsets_after(&[&b"hello"[..], &b" world"[..]]), vec![5, 11]);
    }

    #[test]
    fn stream_offset_stops_before_an_sgr_split_across_reads() {
        // `hello` then ESC [ 38;5; | 196m world: the offset after the first
        // read must be before the ESC, so a fresh parser fed from it gets the
        // whole sequence, not `196m` as text.
        let first: &[u8] = b"hello\x1b[38;5;";
        let second: &[u8] = b"196mworld";
        assert_eq!(offsets_after(&[first, second]), vec![5, 21]);
    }

    #[test]
    fn stream_offset_stops_before_a_split_utf8_character() {
        // "é" is C3 A9.
        assert_eq!(offsets_after(&[&b"ab\xC3"[..], &b"\xA9c"[..]]), vec![2, 5]);
    }

    #[test]
    fn stream_offset_spans_osc_dcs_and_aborted_sequences() {
        // An OSC title ended by BEL, then one ended by ST, split mid-string.
        assert_eq!(
            offsets_after(&[
                &b"x\x1b]0;ti"[..],
                &b"tle\x07y\x1b]2;a\x1b"[..],
                &b"\\z"[..]
            ]),
            vec![1, 12, 20]
        );
        // A CSI aborted by CAN, and a DCS ended by ST.
        assert_eq!(
            offsets_after(&[&b"\x1b[3\x18q\x1bPq#0"[..], &b"\x1b\\r"[..]]),
            vec![5, 13]
        );
        // A whole read inside a sequence leaves the offset where it was.
        assert_eq!(
            offsets_after(&[&b"ok\x1b]0;"[..], &b"long title"[..], &b"\x07"[..]]),
            vec![2, 2, 17]
        );
    }

    #[test]
    fn stream_offset_handles_charset_sos_pm_apc_and_esc_esc() {
        // ESC ( B (designate G0) split after the intermediate.
        assert_eq!(offsets_after(&[&b"a\x1b("[..], &b"Bc"[..]]), vec![1, 5]);
        // SOS, PM and APC each end only at ST, not at a raw 0x9C.
        assert_eq!(
            offsets_after(&[
                &b"\x1bXs\x9c"[..],
                &b"\x1b\\"[..],
                &b"\x1b^p\x1b\\\x1b_a"[..],
                &b"\x1b\\!"[..]
            ]),
            vec![0, 6, 11, 17]
        );
        // ESC ESC restarts the escape: the sequence is still open after it.
        assert_eq!(offsets_after(&[&b"x\x1b\x1b"[..], &b"7y"[..]]), vec![1, 5]);
    }

    #[test]
    fn stream_offset_ends_a_dcs_on_a_raw_st_byte() {
        assert_eq!(
            offsets_after(&[&b"\x1bPq#0"[..], &b"\x9cz"[..]]),
            vec![0, 7]
        );
    }

    #[test]
    fn stream_offset_treats_invalid_utf8_as_complete() {
        // Bytes that cannot start UTF-8, and a lead abandoned by a non-continuation.
        assert_eq!(
            offsets_after(&[&b"a\xff\x80\xc0"[..], &b"\xc3A"[..]]),
            vec![4, 6]
        );
    }

    #[test]
    fn stream_offset_withheld_while_a_csi_has_executed_a_c0() {
        // ESC [ 3 LF ... : vte executes the LF inside the CSI, so the grid has
        // moved. Resuming before the ESC would apply it twice: no offset.
        let mut grid = Grid::new(80, 24);
        let mut parser = vte::Parser::new();
        let first: &[u8] = b"hi\x1b[3\n";
        grid.feed(&mut parser, first);
        grid.absorb_stream(0, first);
        assert_eq!(grid.snapshot().stream_offset, None);
        // Once the sequence ends, the boundary after it is clean again.
        let second: &[u8] = b"8mok";
        grid.feed(&mut parser, second);
        grid.absorb_stream(first.len() as u64, second);
        assert_eq!(grid.snapshot().stream_offset, Some(10));
        // A C0 inside an OSC is ignored, not executed: the offset stands.
        let third: &[u8] = b"\x1b]0;a\nb";
        grid.feed(&mut parser, third);
        grid.absorb_stream(10, third);
        assert_eq!(grid.snapshot().stream_offset, Some(10));
    }

    fn feed(grid: &mut Grid, bytes: &[u8]) {
        let mut parser = vte::Parser::new();
        grid.feed(&mut parser, bytes);
    }

    /// The grid's rows up to the last one with text, and its cursor.
    fn shown(grid: &Grid) -> (Vec<String>, (u16, u16)) {
        let mut rows = grid.lines();
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        (rows, (grid.cursor.row, grid.cursor.col))
    }

    fn rows(text: &str) -> Vec<String> {
        text.split('|').map(str::to_string).collect()
    }

    #[test]
    fn the_shells_screen_is_back_after_a_full_screen_program() {
        let mut grid = Grid::new(120, 40);
        feed(
            &mut grid,
            b"1\r\n2\r\n3\r\n\x1b[31m\x1b[?1049h\x1b[2;30r\x1b[0m\x1b[H",
        );
        for n in 1..=39 {
            feed(&mut grid, format!("page {n}\r\n").as_bytes());
        }
        assert!(grid.snapshot().alt_screen);
        feed(&mut grid, b"\x1b[?1049l");
        let snapshot = grid.snapshot();
        assert!(!snapshot.alt_screen);
        assert_eq!(shown(&grid), (rows("1|2|3"), (3, 0)));
        feed(&mut grid, b"back\r\n$ ");
        assert_eq!(shown(&grid), (rows("1|2|3|back|$"), (4, 2)));
        // The colour the program had changed is back, and the region is full.
        assert_eq!(grid.cells[3 * 120].fg, ansi_color_16(1, false));
        assert_eq!((grid.scroll_top, grid.scroll_bottom), (0, 39));
    }

    /// What each of the modes 47, 1047, 1048 and 1049 does when it is set, set
    /// again and reset, and when it is reset without having been set.
    #[test]
    fn the_modes_of_the_alternate_screen() {
        // Row 1 of the screen after each step, whether it is the alternate one,
        // the cursor, and whether the pen is red.
        type Step = (&'static str, bool, (u16, u16), bool);
        let steps = |mode: u16| -> Vec<Step> {
            let mut grid = Grid::new(20, 5);
            let mut steps = Vec::new();
            let mut step = |bytes: String| {
                feed(&mut grid, bytes.as_bytes());
                let row = match grid.row_text(0).as_str() {
                    "shell" => "shell",
                    "full" => "full",
                    "" => "",
                    other => panic!("{other}"),
                };
                let red = grid.cur_fg == ansi_color_16(1, false);
                let at = (grid.cursor.row, grid.cursor.col);
                steps.push((row, grid.normal.is_some(), at, red));
            };
            step(format!("shell\x1b[3;4H\x1b[31m\x1b[?{mode}h"));
            step("\x1b[0m\x1b[Hfull\x1b[5;6H".to_string());
            step(format!("\x1b[?{mode}h"));
            step(format!("\x1b[?{mode}l"));
            step(format!("\x1b[2;2H\x1b[?{mode}l"));
            steps
        };
        for mode in [47, 1047] {
            assert_eq!(
                steps(mode),
                [
                    ("", true, (2, 3), true),
                    ("full", true, (4, 5), false),
                    ("full", true, (4, 5), false),
                    ("shell", false, (4, 5), false),
                    ("shell", false, (1, 1), false),
                ],
                "{mode}"
            );
        }
        assert_eq!(
            steps(1049),
            [
                ("", true, (2, 3), true),
                ("full", true, (4, 5), false),
                ("full", true, (4, 5), false),
                ("shell", false, (2, 3), true),
                ("shell", false, (2, 3), true),
            ]
        );
        // 1048 stays on the one screen and only saves and restores the cursor.
        let mut grid = Grid::new(20, 5);
        feed(
            &mut grid,
            b"\x1b[3;4H\x1b[31m\x1b[?1048h\x1b[0m\x1b[H\x1b[?1048l",
        );
        assert_eq!(shown(&grid), (vec![], (2, 3)));
        assert_eq!(grid.cur_fg, ansi_color_16(1, false));
        // Nothing was saved: the top left corner and the default colours.
        let mut grid = Grid::new(20, 5);
        feed(&mut grid, b"\x1b[3;4H\x1b[31m\x1b[?1049l");
        assert_eq!(shown(&grid), (vec![], (0, 0)));
        assert_eq!(grid.cur_fg, COLOR_DEFAULT);
    }

    #[test]
    fn a_smaller_screen_keeps_the_rows_up_to_the_cursor() {
        let full = |last: &str| {
            let lines: Vec<String> = (1..40).map(|n| format!("line {n}")).collect();
            format!("{}\r\n{last}", lines.join("\r\n"))
        };
        // The prompt is in the last row.
        let mut grid = Grid::new(80, 40);
        feed(&mut grid, full("$ ").as_bytes());
        let mut hidden = Grid::new(80, 40);
        feed(&mut hidden, full("$ \x1b[?1049h\x1b[Hpage").as_bytes());
        for grid in [&mut grid, &mut hidden] {
            grid.resize(80, 30);
        }
        assert_eq!(shown(&hidden), (rows("page"), (0, 4)));
        feed(&mut hidden, b"\x1b[?1049l");
        for grid in [&grid, &hidden] {
            let (lines, cursor) = shown(grid);
            assert_eq!((lines.len(), cursor), (30, (29, 2)));
            assert_eq!(
                (&*lines[0], &*lines[28], &*lines[29]),
                ("line 11", "line 39", "$")
            );
        }
        // It is near the top: what stands below it goes.
        let mut grid = Grid::new(80, 40);
        feed(&mut grid, full("end\x1b[5;3H").as_bytes());
        grid.resize(80, 30);
        let (lines, cursor) = shown(&grid);
        assert_eq!(
            (&*lines[0], &*lines[29], cursor),
            ("line 1", "line 30", (4, 2))
        );
    }

    #[test]
    fn a_full_reset_ends_a_full_screen_program_that_was_killed() {
        let mut grid = Grid::new(20, 5);
        feed(
            &mut grid,
            b"shell\x1b[?1049h\x1b[2;4r\x1b[31m\x1b[?25l\x1b[?2004hfull\x1b7\x1bc",
        );
        let snapshot = grid.snapshot();
        assert_eq!((snapshot.alt_screen, snapshot.alt_since), (false, None));
        assert_eq!(shown(&grid), (vec![], (0, 0)));
        assert!(snapshot.cursor.visible && !grid.bracketed_paste());
        feed(&mut grid, b"\x1b[3;3H\x1b8a\n\n\n\n\nb");
        assert_eq!(shown(&grid).0, rows("|||| b"));
        assert_eq!(grid.cells[4 * 20 + 1].fg, COLOR_DEFAULT);
    }

    #[test]
    fn a_marker_makes_another_sequence() {
        let mut grid = Grid::new(20, 5);
        feed(&mut grid, b"one\x1b7\r\ntwo");
        for other in [
            "\x1b[?u",
            "\x1b[<u",
            "\x1b[>1u",
            "\x1b[?s",
            "\x1b[>4m",
            "\x1b[?2;3r",
            "\x1b#8",
        ] {
            feed(&mut grid, other.as_bytes());
            assert_eq!(shown(&grid), (rows("one|two"), (1, 3)), "{other:?}");
            assert_eq!(grid.cur_attrs, 0, "{other:?}");
            assert_eq!((grid.scroll_top, grid.scroll_bottom), (0, 4), "{other:?}");
        }
        // The history is no part of the screen.
        feed(&mut grid, b"\x1b[3J");
        assert_eq!(shown(&grid), (rows("one|two"), (1, 3)));
    }

    #[test]
    fn readers_outside_see_no_colour_numbers() {
        let mut grid = Grid::new(4, 1);
        feed(
            &mut grid,
            b"\x1b[31;102ma\x1b[38;5;12;49mb\x1b[38;2;205;0;0mc",
        );
        let colors = |cells: &[Cell]| cells.iter().map(|c| (c.fg, c.bg)).collect::<Vec<_>>();
        assert_eq!(
            colors(&grid.cells),
            [
                (0x11CD_0000, 0x1A00_FF00),
                (0x1C5C_5CFF, COLOR_DEFAULT),
                (0x00CD_0000, COLOR_DEFAULT),
                (COLOR_DEFAULT, COLOR_DEFAULT),
            ]
        );
        assert_eq!(
            colors(&grid.snapshot().with_plain_colors().cells),
            [
                (0x00CD_0000, 0x0000_FF00),
                (0x005C_5CFF, COLOR_DEFAULT),
                (0x00CD_0000, COLOR_DEFAULT),
                (COLOR_DEFAULT, COLOR_DEFAULT),
            ]
        );
    }

    /// What bash sends when a line is edited in its middle.
    #[test]
    fn a_line_edited_in_its_middle() {
        let mut grid = Grid::new(20, 3);
        feed(&mut grid, b"$ echo abcd\x08\x08\x08\x1b[1P");
        assert_eq!(shown(&grid), (rows("$ echo acd"), (0, 8)));
        feed(&mut grid, b"\x1b[2@XY");
        assert_eq!(shown(&grid), (rows("$ echo aXYcd"), (0, 10)));
        feed(&mut grid, b"\x1b[1X");
        assert_eq!(shown(&grid), (rows("$ echo aXY d"), (0, 10)));
        // No further than the row's end.
        feed(&mut grid, b"\x1b[99@");
        assert_eq!(shown(&grid), (rows("$ echo aXY"), (0, 10)));
        feed(&mut grid, b"\x1b[1;4H\x1b[99P\x1b[1G\x1b[99X");
        assert_eq!(shown(&grid), (vec![], (0, 0)));
    }

    /// Behind the last column the cursor still counts as in it.
    #[test]
    fn the_cursor_behind_the_last_column() {
        for (bytes, row, cursor) in [
            (&b"\x08X"[..], "abXd", (0, 3)),
            (b"\x1b[2DX", "aXcd", (0, 2)),
            (b"\nX", "abcd", (1, 4)),
            (b"X", "abcd", (1, 1)),
        ] {
            let mut grid = Grid::new(4, 3);
            feed(&mut grid, b"abcd");
            feed(&mut grid, bytes);
            assert_eq!(
                (&*grid.row_text(0), shown(&grid).1),
                (row, cursor),
                "{bytes:?}"
            );
        }
    }

    #[test]
    fn empty_snapshot_has_correct_dims_and_default_cells() {
        let grid = Grid::new(80, 24);
        let snap = grid.snapshot();
        assert_eq!(snap.cols, 80);
        assert_eq!(snap.rows, 24);
        assert_eq!(snap.cells.len(), 80 * 24);
        assert!(snap.cells.iter().all(|c| *c == Cell::default()));
        assert_eq!(snap.cursor.row, 0);
        assert_eq!(snap.cursor.col, 0);
        assert!(snap.cursor.visible);
    }

    #[test]
    fn print_hello_advances_cursor() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"hello");
        let cells = &grid.snapshot().cells;
        assert_eq!(cells[0].ch, 'h');
        assert_eq!(cells[1].ch, 'e');
        assert_eq!(cells[2].ch, 'l');
        assert_eq!(cells[3].ch, 'l');
        assert_eq!(cells[4].ch, 'o');
        assert_eq!(grid.cursor().col, 5);
        assert_eq!(grid.cursor().row, 0);
    }

    #[test]
    fn cha_and_hpa_move_to_an_absolute_column() {
        // Claude Code's diff renderer skips cells it believes unchanged with
        // CHA (`ESC[nG`). Before CHA was handled, both writes below landed
        // back to back and the row read `SAFETO`.
        let mut grid = Grid::new(40, 4);
        feed(&mut grid, b"\x1b[2CSAFE\x1b[8GTO\x1b[11GCLOSE");
        assert_eq!(grid.row_text(0), "  SAFE TO CLOSE");
        // The 1-based column is clamped to the grid; 0 and no param mean 1.
        feed(&mut grid, b"\r\n\x1b[99Gx\r\n\x1b[5`y\x1b[0Gz\r\n\x1b[Gw");
        assert_eq!(grid.row_text(1), format!("{}x", " ".repeat(39)));
        assert_eq!(grid.row_text(2), "z   y");
        assert_eq!(grid.row_text(3), "w");
    }

    #[test]
    fn vpa_moves_to_an_absolute_row_keeping_the_column() {
        let mut grid = Grid::new(20, 6);
        feed(&mut grid, b"\x1b[4Ca\x1b[3db\x1b[99dc");
        assert_eq!(grid.row_text(0), "    a");
        assert_eq!(grid.row_text(2), "     b");
        assert_eq!(grid.row_text(5), "      c");
    }

    #[test]
    fn underline_colour_params_do_not_leak_into_the_pen() {
        let mut grid = Grid::new(20, 2);
        feed(&mut grid, b"\x1b[58;2;255;100;50mA\x1b[58;5;2mB");
        let cells = &grid.snapshot().cells;
        for cell in &cells[..2] {
            assert_eq!(cell.attrs & ATTR_DIM, 0, "{cell:?}");
            assert_eq!(cell.fg, COLOR_DEFAULT);
            assert_eq!(cell.bg, COLOR_DEFAULT);
        }
    }

    /// A colon group is one attribute: its sub-parameters never read as SGR
    /// codes, so a trailing `2` (ITU colour-space form, double underline) is
    /// not DIM, and colon colours land on the right channel.
    #[test]
    fn colon_subparameters_are_one_attribute_never_dim() {
        let mut grid = Grid::new(20, 2);
        feed(
            &mut grid,
            b"[58:2::0:0:2mA[4:2mB[38:2::1:2:2mC[48:2:3:4:2mD[38:5:2mE[4:0mF",
        );
        let cells = &grid.snapshot().cells;
        for cell in &cells[..6] {
            assert_eq!(cell.attrs & ATTR_DIM, 0, "{cell:?}");
        }
        assert_ne!(cells[1].attrs & ATTR_UNDERLINE, 0, "4:2 underlines");
        assert_eq!(
            cells[2].fg,
            pack_rgb(1, 2, 2),
            "ITU form skips the colour space"
        );
        assert_eq!(cells[3].bg, pack_rgb(3, 4, 2), "plain colon truecolour");
        assert_eq!(cells[4].fg, palette_256(2));
        assert_eq!(cells[5].attrs & ATTR_UNDERLINE, 0, "4:0 is no underline");
    }

    #[test]
    fn sgr_truecolor_then_reset() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b[38;2;255;0;0mABC\x1b[0mD");
        let cells = &grid.snapshot().cells;
        assert_eq!(cells[0].ch, 'A');
        assert_eq!(cells[0].fg, 0x00FF_0000);
        assert_eq!(cells[1].fg, 0x00FF_0000);
        assert_eq!(cells[2].fg, 0x00FF_0000);
        assert_eq!(cells[3].ch, 'D');
        assert_eq!(cells[3].fg, COLOR_DEFAULT);
        assert_eq!(cells[3].attrs, 0);
    }

    #[test]
    fn cursor_position_is_one_indexed() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b[10;20H");
        assert_eq!(grid.cursor().row, 9);
        assert_eq!(grid.cursor().col, 19);
    }

    #[test]
    fn erase_display_2j_then_home() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"hello world");
        feed(&mut grid, b"\x1b[2J\x1b[H");
        assert!(grid.snapshot().cells.iter().all(|c| *c == Cell::default()));
        assert_eq!(grid.cursor().row, 0);
        assert_eq!(grid.cursor().col, 0);
    }

    #[test]
    fn wide_char_emits_sentinel_pair() {
        let mut grid = Grid::new(80, 24);
        // U+4F60 你 has east-asian width 2.
        feed(&mut grid, "你".as_bytes());
        let cells = &grid.snapshot().cells;
        assert_eq!(cells[0].ch, '你');
        assert_ne!(cells[0].attrs & ATTR_WIDE_LEFT, 0);
        assert_ne!(cells[1].attrs & ATTR_WIDE_RIGHT, 0);
        assert_eq!(grid.cursor().col, 2);
    }

    #[test]
    fn resize_preserves_content_and_fills_default() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"hello");
        grid.resize(100, 30);
        let snap = grid.snapshot();
        assert_eq!(snap.cols, 100);
        assert_eq!(snap.rows, 30);
        assert_eq!(snap.cells.len(), 100 * 30);
        // Original content preserved.
        assert_eq!(snap.cells[0].ch, 'h');
        assert_eq!(snap.cells[4].ch, 'o');
        // Cells beyond original 80x24 region are default.
        let last = snap.cells.len() - 1;
        assert_eq!(snap.cells[last], Cell::default());
        // Cell at (row=0, col=80) is in the new region — default.
        assert_eq!(snap.cells[80], Cell::default());
    }

    fn size(offset: u64, cols: u16, rows: u16) -> SizeChange {
        SizeChange { offset, cols, rows }
    }

    /// Feed `data` as the session reader would, behind what was fed before.
    fn read(grid: &mut Grid, at: &mut u64, data: &[u8]) {
        feed(grid, data);
        grid.absorb_stream(*at, data);
        *at += data.len() as u64;
    }

    #[test]
    fn a_resize_is_recorded_with_its_place_in_the_output() {
        let (mut grid, mut at) = (Grid::new(80, 24), 0);
        // Before any output the new size replaces the first one.
        grid.resize(90, 24);
        read(&mut grid, &mut at, b"0123456789");
        grid.resize(100, 30);
        grid.resize(120, 40);
        grid.resize(120, 40);
        read(&mut grid, &mut at, b"abcde");
        grid.resize(60, 20);
        let all = [size(0, 90, 24), size(10, 120, 40), size(15, 60, 20)];
        assert_eq!(grid.sizes_since(0), all);
        // Cut at the start of the output: the size that held there, and later ones.
        assert_eq!(grid.sizes_since(9), all);
        assert_eq!(grid.sizes_since(10), all[1..]);
        assert_eq!(grid.sizes_since(14), all[1..]);
        assert_eq!(grid.sizes_since(99), all[2..]);
    }

    #[test]
    fn only_the_last_size_changes_are_kept() {
        let (mut grid, mut at) = (Grid::new(80, 24), 0);
        for n in 0..40 {
            read(&mut grid, &mut at, b"x");
            grid.resize(100 + n, 30);
        }
        let kept = grid.sizes_since(0);
        assert_eq!(kept.len(), MAX_SIZE_CHANGES);
        assert_eq!(kept[0], size(9, 108, 30));
        assert_eq!(kept[MAX_SIZE_CHANGES - 1], size(40, 139, 30));
    }

    #[test]
    fn the_snapshot_says_where_the_full_screen_began() {
        for mode in [47, 1047, 1049] {
            let (mut grid, mut at) = (Grid::new(80, 24), 0);
            read(&mut grid, &mut at, b"$ top\r\n");
            assert_eq!(grid.snapshot().alt_since, None);
            let enter = format!("\x1b[?{mode}h");
            read(&mut grid, &mut at, enter.as_bytes());
            read(&mut grid, &mut at, b"frame");
            // Entering again does not move it.
            read(&mut grid, &mut at, enter.as_bytes());
            assert_eq!(grid.snapshot().alt_since, Some(7), "{mode}");
            read(&mut grid, &mut at, format!("\x1b[?{mode}l").as_bytes());
            assert_eq!(grid.snapshot().alt_since, None, "{mode}");
        }
    }

    #[test]
    fn dec_2026_sync_output_does_not_corrupt_cells() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b[?2026hABC\x1b[?2026lDEF");
        let cells = &grid.snapshot().cells;
        assert_eq!(cells[0].ch, 'A');
        assert_eq!(cells[1].ch, 'B');
        assert_eq!(cells[2].ch, 'C');
        assert_eq!(cells[3].ch, 'D');
        assert_eq!(cells[4].ch, 'E');
        assert_eq!(cells[5].ch, 'F');
    }

    #[test]
    fn sync_output_getter_tracks_dec_2026_open_and_close() {
        let mut grid = Grid::new(80, 24);
        assert!(!grid.sync_output(), "starts closed");
        // Open the synchronized-output block.
        feed(&mut grid, b"\x1b[?2026h");
        assert!(grid.sync_output(), "open after ?2026h");
        // Bytes inside the block keep it open (mid-frame).
        feed(&mut grid, b"PARTIAL");
        assert!(grid.sync_output(), "still open mid-frame");
        // Close it.
        feed(&mut grid, b"\x1b[?2026l");
        assert!(!grid.sync_output(), "closed after ?2026l");
    }

    /// Plan `2026-09-20-terminal-output-transport-is-unmeasured-encoded-broadcast`
    /// Phase 8: a `?2026h` with no `?2026l` stops reporting after
    /// [`SYNC_OUTPUT_TIMEOUT`], and the stored flag is cleared on the next feed.
    #[test]
    fn never_closed_sync_block_expires_after_timeout() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b[?2026hHALF A FRAME");
        let opened = grid.sync_output_opened_at.expect("clock started");
        let just_before = opened + SYNC_OUTPUT_TIMEOUT - Duration::from_millis(1);
        assert!(
            grid.sync_output_at(just_before),
            "still open inside the timeout"
        );
        assert!(
            !grid.sync_output_at(opened + SYNC_OUTPUT_TIMEOUT),
            "expired at the timeout"
        );

        // The stored flag is cleared by the next advance, even one carrying
        // no DEC 2026 sequence at all.
        grid.backdate_sync_output_open(SYNC_OUTPUT_TIMEOUT);
        assert!(
            grid.sync_output,
            "flag is still stored until the next advance"
        );
        feed(&mut grid, b"later output");
        assert!(!grid.sync_output, "cleared on the next advance");
        assert!(grid.sync_output_opened_at.is_none());
        assert!(!grid.sync_output());
    }

    /// A fresh `?2026h` after an expired block opens a NEW block with a new
    /// clock — expiry must not disable sync output for the rest of the session.
    #[test]
    fn sync_block_reopens_after_expiry() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b[?2026h");
        grid.backdate_sync_output_open(SYNC_OUTPUT_TIMEOUT * 2);
        feed(&mut grid, b"\x1b[?2026hNEXT FRAME");
        assert!(grid.sync_output(), "a new block is open");
        feed(&mut grid, b"\x1b[?2026l");
        assert!(!grid.sync_output());
    }

    /// A repeated `?2026h` inside an open block does not restart the clock,
    /// so a producer re-opening without closing still expires.
    #[test]
    fn repeated_open_does_not_extend_sync_block() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b[?2026h");
        // Backdate well inside the timeout, so a restarted clock (a fresh
        // `Instant::now()`) could never compare equal to the stored value.
        grid.backdate_sync_output_open(SYNC_OUTPUT_TIMEOUT / 2);
        let opened = grid.sync_output_opened_at.expect("open");
        feed(&mut grid, b"\x1b[?2026h");
        assert_eq!(
            grid.sync_output_opened_at,
            Some(opened),
            "clock not restarted"
        );
        assert!(!grid.sync_output_at(opened + SYNC_OUTPUT_TIMEOUT));
    }

    /// Manual-test-loop iteration 24, item 6.
    ///
    /// The mount-independent paste path hardcoded `bracketedPasteMode: false`
    /// because the state lived only inside a mounted xterm, so ONE `pasteText`
    /// call produced different bytes on a virtualized pane than on a mounted
    /// one. This getter is what closes that: the grid sees every output byte of
    /// every session, mounted or not.
    #[test]
    fn bracketed_paste_getter_tracks_dec_2004_open_and_close() {
        let mut grid = Grid::new(80, 24);
        assert!(!grid.bracketed_paste(), "starts disabled");
        // A TUI (Claude Code, vim, fzf) enables it on entry.
        feed(&mut grid, b"\x1b[?2004h");
        assert!(grid.bracketed_paste(), "enabled after ?2004h");
        // Ordinary output does not disturb it.
        feed(&mut grid, b"some output\r\n");
        assert!(grid.bracketed_paste(), "still enabled after plain output");
        // ...and disables it on exit.
        feed(&mut grid, b"\x1b[?2004l");
        assert!(!grid.bracketed_paste(), "disabled after ?2004l");
    }

    /// 2004 must not be confused with its neighbours: a `?2026h` sync-output
    /// block or a `?1049h` alt-screen switch must leave bracketed paste alone,
    /// and vice versa. Cheap, and the three arms sit on adjacent lines.
    #[test]
    fn dec_2004_is_independent_of_2026_and_1049() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b[?2004h");
        feed(&mut grid, b"\x1b[?2026h\x1b[?1049h");
        assert!(grid.bracketed_paste(), "2026/1049 must not clear 2004");
        feed(&mut grid, b"\x1b[?2026l\x1b[?1049l");
        assert!(
            grid.bracketed_paste(),
            "closing 2026/1049 must not clear 2004"
        );
        feed(&mut grid, b"\x1b[?2004l");
        assert!(!grid.bracketed_paste());
        assert!(!grid.sync_output());
    }

    /// A single CSI can carry several private parameters (`ESC[?1049;2004h`),
    /// which is exactly how a full-screen TUI enters. The `for p in
    /// params.iter().flatten()` loop handles it; this pins that it does.
    #[test]
    fn dec_2004_is_tracked_inside_a_multi_parameter_private_set() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b[?1049;2004h");
        assert!(grid.bracketed_paste(), "enabled by a combined ?1049;2004h");
        feed(&mut grid, b"\x1b[?1049;2004l");
        assert!(
            !grid.bracketed_paste(),
            "disabled by a combined ?1049;2004l"
        );
    }

    #[test]
    fn osc_set_title() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b]0;Hello Title\x07");
        assert_eq!(grid.title(), Some("Hello Title"));
    }

    // ---- OSC 9999 agent-status sideband ----------------------------------

    #[test]
    fn osc9999_sets_slot_bumps_seq_and_drains_once() {
        let mut grid = Grid::new(80, 24);
        assert_eq!(grid.agent_status_sideband_seq(), 0);
        feed(
            &mut grid,
            b"\x1b]9999;{\"state\":\"working\",\"tool_name\":\"Bash\"}\x1b\\",
        );
        assert_eq!(grid.agent_status_sideband_seq(), 1, "seq bumped on accept");
        assert_eq!(
            grid.take_agent_status_sideband().as_deref(),
            Some(r#"{"state":"working","tool_name":"Bash"}"#)
        );
        assert!(
            grid.take_agent_status_sideband().is_none(),
            "slot is drained by the first take"
        );
        assert_eq!(
            grid.agent_status_sideband_seq(),
            1,
            "seq counts arrivals, not pending items — a drain does not reset it"
        );
    }

    #[test]
    fn osc9999_both_terminators_accepted() {
        // BEL-terminated.
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b]9999;{\"state\":\"blocked\"}\x07");
        assert_eq!(
            grid.take_agent_status_sideband().as_deref(),
            Some(r#"{"state":"blocked"}"#)
        );
        // ST-terminated (ESC \).
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b]9999;{\"state\":\"finished\"}\x1b\\");
        assert_eq!(
            grid.take_agent_status_sideband().as_deref(),
            Some(r#"{"state":"finished"}"#)
        );
    }

    /// Plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`
    /// Phase 6 (D11): a `session_start` report lands in ITS OWN slot — a
    /// status in the same chunk does not overwrite it, nor it the status —
    /// bumps the shared seq, keeps a `;` inside the JSON, and is bounded by
    /// the same cap.
    #[test]
    fn osc9999_session_start_report_has_its_own_slot() {
        let mut grid = Grid::new(80, 24);
        feed(
            &mut grid,
            b"\x1b]9999;session_start;{\"session_id\":\"abc\",\"argv\":[\"a;b\"]}\x07\
              \x1b]9999;{\"state\":\"working\"}\x07",
        );
        assert_eq!(grid.agent_status_sideband_seq(), 2, "both arrivals counted");
        assert_eq!(
            grid.take_session_start_sideband().as_deref(),
            Some(r#"{"session_id":"abc","argv":["a;b"]}"#),
            "the report survives a status in the same chunk, `;` and all"
        );
        assert_eq!(
            grid.take_agent_status_sideband().as_deref(),
            Some(r#"{"state":"working"}"#),
            "and the status is not displaced by the report"
        );
        assert!(grid.take_session_start_sideband().is_none());

        // Over the cap: dropped whole, slot and seq untouched.
        let mut grid = Grid::new(80, 24);
        let mut big = b"\x1b]9999;session_start;".to_vec();
        big.extend(std::iter::repeat_n(
            b'x',
            MAX_AGENT_STATUS_SIDEBAND_BYTES + 1,
        ));
        big.push(0x07);
        feed(&mut grid, &big);
        assert_eq!(grid.agent_status_sideband_seq(), 0);
        assert!(grid.take_session_start_sideband().is_none());
        assert!(grid.take_agent_status_sideband().is_none());
    }

    #[test]
    fn osc9999_and_titles_do_not_clobber_each_other() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b]0;Title Zero\x07");
        feed(&mut grid, b"\x1b]9999;{\"state\":\"working\"}\x07");
        assert_eq!(
            grid.title(),
            Some("Title Zero"),
            "OSC 9999 left title alone"
        );
        assert_eq!(
            grid.take_agent_status_sideband().as_deref(),
            Some(r#"{"state":"working"}"#)
        );

        // And the other direction: OSC 2 does not disturb a pending sideband.
        feed(&mut grid, b"\x1b]9999;{\"state\":\"blocked\"}\x07");
        feed(&mut grid, b"\x1b]2;Title Two\x07");
        assert_eq!(grid.title(), Some("Title Two"));
        assert_eq!(
            grid.take_agent_status_sideband().as_deref(),
            Some(r#"{"state":"blocked"}"#)
        );
    }

    #[test]
    fn osc9999_survives_a_split_mid_escape() {
        // The whole reason this rides the EXISTING `vte::Parser` instead of a
        // hand-rolled scanner: OSC state carries across `advance` calls, so a
        // payload split across two PTY reads needs no partial-prefix buffer.
        let mut grid = Grid::new(80, 24);
        let mut parser = vte::Parser::new();
        grid.feed(&mut parser, b"\x1b]9999;{\"state\":\"wor");
        assert_eq!(
            grid.agent_status_sideband_seq(),
            0,
            "nothing dispatched until the terminator"
        );
        grid.feed(&mut parser, b"king\",\"model\":\"opus\"}\x07");
        assert_eq!(grid.agent_status_sideband_seq(), 1);
        assert_eq!(
            grid.take_agent_status_sideband().as_deref(),
            Some(r#"{"state":"working","model":"opus"}"#)
        );
    }

    #[test]
    fn osc9999_rejoins_semicolons_inside_the_payload() {
        // `vte` splits OSC params on `;`; a JSON payload may contain one.
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b]9999;{\"tool_name\":\"a;b\"}\x07");
        assert_eq!(
            grid.take_agent_status_sideband().as_deref(),
            Some(r#"{"tool_name":"a;b"}"#)
        );
    }

    #[test]
    fn osc9999_over_cap_is_dropped_whole() {
        let mut grid = Grid::new(80, 24);
        // Seed an accepted payload so we can prove the over-cap one neither
        // replaces it nor bumps the counter.
        feed(&mut grid, b"\x1b]9999;{\"state\":\"working\"}\x07");
        let seq_before = grid.agent_status_sideband_seq();

        let mut huge = Vec::from(&b"\x1b]9999;"[..]);
        huge.extend(std::iter::repeat_n(
            b'x',
            MAX_AGENT_STATUS_SIDEBAND_BYTES + 1,
        ));
        huge.push(0x07);
        feed(&mut grid, &huge);

        assert_eq!(
            grid.agent_status_sideband_seq(),
            seq_before,
            "over-cap payload does not bump the seq"
        );
        assert_eq!(
            grid.take_agent_status_sideband().as_deref(),
            Some(r#"{"state":"working"}"#),
            "over-cap payload left the previous slot untouched (dropped, not truncated)"
        );
    }

    #[test]
    fn osc9999_at_exactly_the_cap_is_accepted() {
        let mut grid = Grid::new(80, 24);
        let mut exact = Vec::from(&b"\x1b]9999;"[..]);
        exact.extend(std::iter::repeat_n(b'x', MAX_AGENT_STATUS_SIDEBAND_BYTES));
        exact.push(0x07);
        feed(&mut grid, &exact);
        assert_eq!(grid.agent_status_sideband_seq(), 1, "the cap is inclusive");
        assert_eq!(
            grid.take_agent_status_sideband().map(|s| s.len()),
            Some(MAX_AGENT_STATUS_SIDEBAND_BYTES)
        );
    }

    #[test]
    fn osc9999_non_utf8_is_dropped() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b]9999;\xff\xfe\x07");
        assert_eq!(grid.agent_status_sideband_seq(), 0);
        assert!(grid.take_agent_status_sideband().is_none());
    }

    #[test]
    fn osc9999_latest_wins_when_undrained() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"\x1b]9999;{\"state\":\"working\"}\x07");
        feed(&mut grid, b"\x1b]9999;{\"state\":\"finished\"}\x07");
        assert_eq!(grid.agent_status_sideband_seq(), 2);
        assert_eq!(
            grid.take_agent_status_sideband().as_deref(),
            Some(r#"{"state":"finished"}"#)
        );
    }

    #[test]
    fn newline_and_carriage_return() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"abc\r\ndef");
        assert_eq!(grid.snapshot().cells[0].ch, 'a');
        assert_eq!(grid.snapshot().cells[80].ch, 'd');
        assert_eq!(grid.cursor().row, 1);
        assert_eq!(grid.cursor().col, 3);
    }

    #[test]
    fn lines_strips_trailing_whitespace() {
        let mut grid = Grid::new(80, 24);
        feed(&mut grid, b"hi");
        let lines = grid.lines();
        assert_eq!(lines[0], "hi");
        assert_eq!(lines[1], "");
    }

    #[test]
    fn erases_and_scrolls_on_the_present_background() {
        // Each with the cells it blanks, in a full screen of two rows.
        for (bytes, blanked) in [
            ("\x1b[2;3H\x1b[41m\x1b[K", 6..8),
            ("\x1b[2;3H\x1b[41m\x1b[1J", 0..7),
            ("\x1b[2;3H\x1b[41m\x1b[X", 6..7),
            ("\x1b[2;3H\x1b[41m\x1b[P", 7..8),
            ("\x1b[2;3H\x1b[41m\x1b[@", 6..7),
            ("\x1b[2;3H\x1b[41m\n", 4..8),
            ("\x1b[41m\x1b[?1047h", 0..8),
        ] {
            let mut grid = Grid::new(4, 2);
            feed(&mut grid, format!("aaaabbbb{bytes}").as_bytes());
            let red = Cell {
                bg: ansi_color_16(1, false),
                ..Cell::default()
            };
            let cells = grid.snapshot().cells;
            let is_red: Vec<usize> = (0..8).filter(|&i| cells[i] == red).collect();
            assert_eq!(is_red, blanked.collect::<Vec<_>>(), "{bytes:?}");
        }
    }

    #[test]
    fn half_a_wide_character_does_not_stay() {
        // 世 is in the columns 2 and 3, 界 in 5 and 6.
        for (bytes, row) in [
            ("\x1b[3Gx", "a x 界b"),
            ("\x1b[2Gx", "ax  界b"),
            ("\x1b[3G四", "a 四界b"),
            ("\x1b[3G\x1b[K", "a"),
            ("\x1b[2G\x1b[1K", "    界b"),
            ("\x1b[3G\x1b[X", "a   界b"),
            ("\x1b[2G\x1b[P", "a  界b"),
            ("\x1b[3G\x1b[P", "a  界b"),
            ("\x1b[3G\x1b[@", "a    界b"),
            ("\x1b[2G\x1b[3@", "a   世 "),
            ("\x1b[8Gx\x1b[8G四", "a世 界b"),
        ] {
            let mut grid = Grid::new(8, 2);
            feed(&mut grid, format!("a世 界b{bytes}").as_bytes());
            assert_eq!(grid.row_text(0), row.trim_end(), "{bytes:?}");
            let halves = |half| grid.cells.iter().filter(|c| c.attrs & half != 0).count();
            assert_eq!(halves(ATTR_WIDE_LEFT), halves(ATTR_WIDE_RIGHT), "{bytes:?}");
        }
    }

    #[test]
    fn keeps_what_follows_a_character_that_two_reads_share() {
        let text = "aε ─世─ b";
        for cut in 0..=text.len() {
            let mut grid = Grid::new(20, 1);
            let mut parser = vte::Parser::new();
            let (one, two) = text.as_bytes().split_at(cut);
            grid.feed(&mut parser, one);
            grid.feed(&mut parser, two);
            assert_eq!(grid.row_text(0), text, "cut at {cut}");
        }
    }

    #[test]
    fn tells_where_lines_left_the_normal_screen() {
        let mut grid = Grid::new(10, 3);
        let mut parser = vte::Parser::new();
        let mut end = 0;
        let mut read = |grid: &mut Grid, bytes: &[u8]| {
            grid.feed(&mut parser, bytes);
            grid.absorb_stream(end, bytes);
            end += bytes.len() as u64;
            serde_json::to_value(grid.pane_snapshot()).unwrap()["scrolled_at"].clone()
        };
        assert_eq!(read(&mut grid, b"a\r\nb\r\nc"), serde_json::json!([]));
        // This read starts at 7, and ends within a sequence.
        assert_eq!(read(&mut grid, b"\r\nd\x1b["), serde_json::json!([7]));
        assert_eq!(
            read(&mut grid, b"m\r\ne\r\nf"),
            serde_json::json!([7, 12, 12])
        );
        // Neither lines of a full screen, nor those below a fixed head.
        read(&mut grid, b"\x1b[?1049h\n\n\n\n\x1b[?1049l");
        let at = read(&mut grid, b"\x1b[2;3r\x1b[3H\n\n");
        assert_eq!(at, serde_json::json!([7, 12, 12]));
        // Above a fixed foot they do, and the oldest places go.
        let start = grid.read_end;
        let at = read(&mut grid, b"\x1b[1;2r\x1b[2H\n\n");
        assert_eq!(at, serde_json::json!([12, start, start]));
    }

    #[test]
    fn a_resize_does_not_change_how_many_lines_scrolled() {
        let mut grid = Grid::new(10, 3);
        let text = b"\n".repeat(22);
        feed(&mut grid, &text);
        grid.absorb_stream(0, &text);
        for (rows, told) in [(3, 3), (30, 20), (2, 2), (12, 12)] {
            grid.resize(10, rows);
            assert_eq!(grid.pane_snapshot().scrolled_at.len(), told);
        }
    }

    #[test]
    fn a_resize_moves_rows_over_the_top_and_back() {
        let mut grid = Grid::new(10, 4);
        feed(&mut grid, b"a\r\nb\r\nc\r\nd\r\ne");
        let lines = |grid: &Grid| grid.text_snapshot().lines.join("|");
        assert_eq!(lines(&grid), "b|c|d|e");
        grid.resize(10, 2);
        assert_eq!(lines(&grid), "d|e");
        grid.resize(10, 3);
        assert_eq!(lines(&grid), "c|d|e");
        grid.resize(10, 6);
        assert_eq!(lines(&grid), "a|b|c|d|e|");
        assert_eq!(grid.cursor.row, 4);
    }

    #[test]
    fn more_rows_are_blank_below_a_cursor_that_is_not_in_the_last_row() {
        let mut grid = Grid::new(10, 2);
        feed(&mut grid, b"a\r\nb\r\nc\x1b[1;1H");
        grid.resize(10, 4);
        assert_eq!(grid.text_snapshot().lines, ["b", "c", "", ""]);
    }

    #[test]
    fn only_the_last_rows_above_the_screen_are_kept() {
        let mut grid = Grid::new(10, 2);
        feed(&mut grid, &b"x\r\n".repeat(MAX_ROWS_ABOVE + 50));
        assert_eq!(grid.above.len(), MAX_ROWS_ABOVE);
    }

    #[test]
    fn a_saved_cursor_moves_down_with_its_row() {
        let mut grid = Grid::new(10, 2);
        feed(&mut grid, b"a\r\nb\r\nc\x1b7");
        grid.resize(10, 3);
        feed(&mut grid, b"\x1b[H\x1b8!");
        assert_eq!(grid.text_snapshot().lines, ["a", "b", "c!"]);
    }

    /// The page's terminal shows the long row in two then.
    #[test]
    fn a_row_comes_back_only_where_it_fits_when_it_is_wrapped() {
        for (rows, lines) in [
            (3, vec!["b", "c", ""]),
            (4, vec!["12345", "b", "c", ""]),
            (5, vec!["a", "12345", "b", "c", ""]),
        ] {
            let mut grid = Grid::new(10, 2);
            feed(&mut grid, b"a\r\n1234567890\r\nb\r\nc");
            grid.resize(5, rows);
            assert_eq!(grid.text_snapshot().lines, lines);
        }
    }

    #[test]
    fn a_narrower_screen_does_not_cut_the_rows_above_it() {
        let mut grid = Grid::new(10, 2);
        feed(&mut grid, b"a\r\n1234567890\r\nb\r\nc");
        grid.resize(5, 2);
        grid.resize(10, 2);
        grid.resize(10, 4);
        assert_eq!(grid.text_snapshot().lines, ["a", "1234567890", "b", "c"]);
    }

    #[test]
    fn a_full_screen_program_gets_no_rows_from_above() {
        let mut grid = Grid::new(10, 2);
        feed(&mut grid, b"a\r\nb\r\nc\x1b[?1049h1\r\n2\r\n3");
        grid.resize(10, 4);
        assert_eq!(grid.text_snapshot().lines, ["2", "3", "", ""]);
        feed(&mut grid, b"\x1b[4;1H\n\n\x1b[?1049l");
        assert_eq!(grid.text_snapshot().lines, ["a", "b", "c", ""]);
    }

    #[test]
    fn rows_of_an_erased_history_do_not_come_back() {
        for erase in ["\x1b[3J", "\x1bc\n"] {
            let mut grid = Grid::new(10, 2);
            feed(&mut grid, b"a\r\nb\r\nc");
            feed(&mut grid, erase.as_bytes());
            grid.resize(10, 4);
            assert!(!grid.text_snapshot().lines.contains(&"a".to_string()));
        }
    }

    #[test]
    fn a_resize_under_a_full_screen_keeps_the_rows_of_the_normal_one() {
        let mut grid = Grid::new(10, 3);
        feed(&mut grid, b"a\r\nb\r\nc\x1b[?1049h\x1b[Hfull\n\n\n");
        grid.resize(10, 1);
        grid.resize(10, 3);
        assert!(!grid.text_snapshot().lines.contains(&"a".to_string()));
        feed(&mut grid, b"\x1b[?1049l");
        assert_eq!(grid.text_snapshot().lines, ["a", "b", "c"]);
    }

    #[test]
    fn scroll_when_cursor_passes_bottom() {
        let mut grid = Grid::new(80, 3);
        feed(&mut grid, b"a\r\nb\r\nc\r\nd");
        // After scrolling, row 0 should be 'b', row 1 'c', row 2 'd'.
        let snap = grid.snapshot();
        assert_eq!(snap.cells[0].ch, 'b');
        assert_eq!(snap.cells[80].ch, 'c');
        assert_eq!(snap.cells[160].ch, 'd');
    }

    // ---- text_snapshot / search / diff -----------------------------------

    #[test]
    fn text_snapshot_joins_lines_with_newline() {
        let mut grid = Grid::new(20, 3);
        feed(&mut grid, b"hello\r\nworld");
        let snap = grid.text_snapshot();
        assert_eq!(snap.lines.len(), 3);
        assert_eq!(snap.lines[0], "hello");
        assert_eq!(snap.lines[1], "world");
        assert_eq!(snap.lines[2], "");
        assert_eq!(snap.text, "hello\nworld\n");
        assert_eq!(snap.cursor_row, 1);
        assert_eq!(snap.cursor_col, 5);
    }

    #[test]
    fn search_substring_returns_one_hit_per_row() {
        let mut grid = Grid::new(20, 4);
        feed(&mut grid, b"foo bar foo\r\nclaude\r\nfoo");
        let hits = grid.search("foo", false).unwrap();
        assert_eq!(hits.len(), 2, "two rows contain 'foo'");
        assert_eq!(hits[0].row, 0);
        assert_eq!(hits[0].start_col, 0);
        assert_eq!(hits[0].end_col, 3);
        assert_eq!(hits[0].line, "foo bar foo");
        assert_eq!(hits[1].row, 2);
    }

    #[test]
    fn search_regex_compiles_and_matches() {
        let mut grid = Grid::new(40, 3);
        feed(&mut grid, b"build #42 ok\r\nbuild #007 fail");
        let hits = grid.search(r"#(\d+)", true).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].row, 0);
        assert_eq!(hits[1].row, 1);
    }

    #[test]
    fn search_invalid_regex_returns_error() {
        let grid = Grid::new(20, 2);
        let err = grid.search("(unclosed", true);
        assert!(matches!(err, Err(SearchError::InvalidRegex(_))));
    }

    #[test]
    fn search_empty_needle_returns_empty() {
        let mut grid = Grid::new(20, 2);
        feed(&mut grid, b"anything");
        assert!(grid.search("", false).unwrap().is_empty());
    }

    #[test]
    fn diff_lines_modified_only() {
        let mut a = Grid::new(20, 3);
        let mut b = Grid::new(20, 3);
        feed(&mut a, b"hello\r\nworld\r\nbye");
        feed(&mut b, b"hello\r\nWORLD\r\nbye");
        let d = a.diff_lines(&b);
        assert_eq!(d.changes.len(), 1);
        match &d.changes[0] {
            LineChange::Modified { row, before, after } => {
                assert_eq!(*row, 1);
                assert_eq!(before, "world");
                assert_eq!(after, "WORLD");
            }
            other => panic!("expected Modified, got {:?}", other),
        }
    }

    #[test]
    fn diff_lines_added_and_removed() {
        let mut a = Grid::new(20, 2);
        let mut b = Grid::new(20, 4);
        feed(&mut a, b"hi");
        feed(&mut b, b"hi\r\n\r\nadded1\r\nadded2");
        let d = a.diff_lines(&b);
        // a has 2 rows of which row 1 is empty in both -> only Added entries.
        let added: Vec<_> = d
            .changes
            .iter()
            .filter(|c| matches!(c, LineChange::Added { .. }))
            .collect();
        assert_eq!(added.len(), 2);

        let mut c = Grid::new(20, 4);
        feed(&mut c, b"hi\r\n\r\nlost1\r\nlost2");
        let mut shorter = Grid::new(20, 2);
        feed(&mut shorter, b"hi");
        let d2 = c.diff_lines(&shorter);
        let removed: Vec<_> = d2
            .changes
            .iter()
            .filter(|x| matches!(x, LineChange::Removed { .. }))
            .collect();
        assert_eq!(removed.len(), 2);
    }
}
