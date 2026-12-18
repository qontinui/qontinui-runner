//! A minimal VT screen: a port of the `pyte` 0.8.2 `ByteStream` + `Screen`
//! that E-DR1's `witness.py` renders a pane's buffer through, reduced to what
//! the composer witness reads (each cell's text and its DIM bit, the cursor,
//! and the cursor's visibility).
//!
//! **Why a port and not `vte`.** The vetted Phase 40 spec named `vte` (the
//! runner's own parser) as the tokenizer. E-DR1's measurements, and the golden
//! file this crate is tested against, were taken through pyte, and pyte's
//! parser is not a DEC-compliant one: `CSI < u` (which Claude Code 2.1.332
//! emits on every start) ends at `<` and DRAWS the `u`; `CSI > 4 m` is read as
//! SGR 4; any `CSI` parameter list ending in a byte pyte does not know ends
//! there and draws the rest; a `$` intermediate swallows one byte; an
//! unprintable character drops the rest of its text run; an exception in any
//! handler (a stray private flag, an out-of-range `EL`) aborts the whole
//! render. A `vte` performer cannot reproduce those (vte silently swallows
//! `CSI 1 < u`, for one), and a witness that disagrees with its own
//! measurements is not the measured witness. So this module ports pyte's
//! finite-state machine and screen semantics, method by method, and the golden
//! cells (`fixtures/edr1/golden.jsonl`) pin the agreement.
//!
//! **One deliberate divergence from witness.py, toward safety.** witness.py
//! reads every SGR parameter as a code, so the `2` opening a truecolor colour
//! (`38;2;r;g;b`) or a palette index `38;5;2` set DIM, and a draft typed after
//! such a span read as dim placeholder text and could read `Clear`. This port
//! consumes extended-colour sub-parameters first (see
//! `select_graphic_rendition`). No recorded reading depends on the old
//! behaviour: none of the captures contains such a sequence.
//!
//! Cell widths come from `unicode-width` and combining-mark folding from
//! `unicode-normalization`, standing in for pyte's `wcwidth` and
//! `unicodedata`; the tables differ only at the edges of Unicode versions, and
//! the golden cells are where a difference that mattered would show.
//!
//! Nothing here performs I/O.

use std::collections::BTreeSet;

use unicode_normalization::char::canonical_combining_class;
use unicode_normalization::UnicodeNormalization;
use unicode_width::UnicodeWidthChar;

/// An exception pyte would have raised: the render is unreadable, never empty.
/// Carries the Python exception class name for the reading's reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderError(pub &'static str);

type Res = Result<(), RenderError>;

const TYPE_ERROR: RenderError = RenderError("TypeError");

/// The largest side [`Screen::new`] builds.
pub const MAX_SIDE: usize = 1000;

// pyte.modes: plain modes are their number, private ones are `<< 5`.
const LNM: u32 = 20;
const IRM: u32 = 4;
const DECTCEM: u32 = 25 << 5;
const DECOM: u32 = 6 << 5;
const DECAWM: u32 = 7 << 5;
const DECCOLM: u32 = 3 << 5;

/// `wcwidth.wcwidth`: -1 for a control character, else the cell width.
pub(crate) fn wcwidth(c: char) -> i64 {
    match c.width() {
        None => -1,
        Some(w) => w as i64,
    }
}

/// Python `str.isspace` for one character: Unicode `White_Space` plus the
/// four information separators U+001C..U+001F that Python also counts.
pub(crate) fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// One cell's text: pyte's `Char.data`. `Empty` is the stub after a wide
/// character (`""`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CellData {
    Empty,
    One(char),
    Many(Box<str>),
}

impl CellData {
    fn push_str(&self, out: &mut String) {
        match self {
            CellData::Empty => {}
            CellData::One(c) => out.push(*c),
            CellData::Many(s) => out.push_str(s),
        }
    }

    pub(crate) fn as_string(&self) -> String {
        let mut s = String::new();
        self.push_str(&mut s);
        s
    }

    fn from_string(s: String) -> CellData {
        let mut it = s.chars();
        match (it.next(), it.next()) {
            (None, _) => CellData::Empty,
            (Some(c), None) => CellData::One(c),
            _ => CellData::Many(s.into_boxed_str()),
        }
    }

    /// Python `data.strip()` is non-empty.
    pub(crate) fn has_non_space(&self) -> bool {
        match self {
            CellData::Empty => false,
            CellData::One(c) => !py_isspace(*c),
            CellData::Many(s) => s.chars().any(|c| !py_isspace(c)),
        }
    }

    pub(crate) fn is_nbsp(&self) -> bool {
        matches!(self, CellData::One('\u{a0}'))
    }
}

/// One screen cell: its text and the DIM bit (SGR 2), the only attribute the
/// witness reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cell {
    pub(crate) data: CellData,
    pub(crate) dim: bool,
}

impl Cell {
    const DEFAULT: Cell = Cell {
        data: CellData::One(' '),
        dim: false,
    };

    fn blank(dim: bool) -> Cell {
        Cell {
            data: CellData::One(' '),
            dim,
        }
    }
}

/// pyte's `StaticDefaultDict[int, Char]`: a sparse line whose absent cells
/// read as the default blank.
#[derive(Debug, Clone, Default)]
struct Line {
    cells: Vec<Option<Cell>>,
}

impl Line {
    fn get(&self, x: i64) -> Cell {
        if x < 0 {
            return Cell::DEFAULT;
        }
        match self.cells.get(x as usize) {
            Some(Some(c)) => c.clone(),
            _ => Cell::DEFAULT,
        }
    }

    fn set(&mut self, x: i64, cell: Cell) {
        if x < 0 {
            return;
        }
        let x = x as usize;
        if self.cells.len() <= x {
            self.cells.resize(x + 1, None);
        }
        self.cells[x] = Some(cell);
    }

    fn pop(&mut self, x: i64) -> Option<Cell> {
        if x < 0 {
            return None;
        }
        self.cells.get_mut(x as usize).and_then(Option::take)
    }
}

#[derive(Debug, Clone)]
struct Cursor {
    x: i64,
    y: i64,
    dim: bool,
    hidden: bool,
}

impl Cursor {
    fn origin() -> Cursor {
        Cursor {
            x: 0,
            y: 0,
            dim: false,
            hidden: false,
        }
    }
}

#[derive(Debug, Clone)]
struct Savepoint {
    cursor: Cursor,
    origin: bool,
    wrap: bool,
}

#[derive(Debug, Clone, Default)]
enum ParseState {
    #[default]
    Ground,
    Esc,
    EscSharp,
    EscPercent,
    EscCharset,
    Csi {
        params: Vec<u32>,
        current: String,
        private: bool,
    },
    CsiDollar,
    OscCode,
    Osc,
    OscEsc,
}

/// The screen plus its stream parser (pyte's `Screen` and `ByteStream`).
#[derive(Debug, Clone)]
pub struct Screen {
    columns: i64,
    lines: i64,
    buffer: Vec<Option<Line>>,
    cursor: Cursor,
    savepoints: Vec<Savepoint>,
    mode: BTreeSet<u32>,
    margins: Option<(i64, i64)>,
    tabstops: BTreeSet<i64>,
    saved_columns: Option<i64>,
    state: ParseState,
    /// `false` is witness.py's `no_dim` mutation: SGR 2 is not tracked, and
    /// the bit follows pyte's own `blink` semantics instead.
    keep_dim: bool,
}

/// pyte's `Stream._special`: the characters that end a text run.
fn is_special(c: char) -> bool {
    matches!(
        c,
        '\x1b'
            | '\u{9b}'
            | '\0'
            | '\x7f'
            | '\u{9d}'
            | '\x07'
            | '\x08'
            | '\t'
            | '\n'
            | '\x0b'
            | '\x0c'
            | '\r'
            | '\x0e'
            | '\x0f'
    )
}

/// `codecs.getincrementaldecoder("utf-8")("replace").decode(data)` with
/// `final=False`: each maximal invalid subpart becomes U+FFFD, and an
/// incomplete sequence at the very end is held back (dropped here, since the
/// witness feeds once).
pub(crate) fn decode_utf8_like_python(mut data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len());
    loop {
        match std::str::from_utf8(data) {
            Ok(s) => {
                out.push_str(s);
                return out;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                let (good, rest) = data.split_at(valid);
                // `good` is valid UTF-8 by construction.
                out.push_str(std::str::from_utf8(good).unwrap_or_default());
                match e.error_len() {
                    Some(n) => {
                        out.push('\u{fffd}');
                        data = rest.get(n..).unwrap_or_default();
                    }
                    None => return out,
                }
            }
        }
    }
}

impl Screen {
    /// A blank `columns` x `lines` screen. Both are clamped to
    /// `1..=MAX_SIDE`: a zero side has no cursor cell (pyte itself breaks
    /// there), and the bound keeps a hostile geometry from allocating without
    /// limit. Callers that must refuse rather than clamp check first (see
    /// `classify_bytes`).
    pub fn new(columns: usize, lines: usize, keep_dim: bool) -> Screen {
        let columns = columns.clamp(1, MAX_SIDE);
        let lines = lines.clamp(1, MAX_SIDE);
        let mut s = Screen {
            columns: columns as i64,
            lines: lines as i64,
            buffer: vec![None; lines],
            cursor: Cursor::origin(),
            savepoints: Vec::new(),
            mode: BTreeSet::new(),
            margins: None,
            tabstops: BTreeSet::new(),
            saved_columns: None,
            state: ParseState::Ground,
            keep_dim,
        };
        s.reset();
        s.mode = [DECAWM, DECTCEM].into_iter().collect();
        s.margins = None;
        s
    }

    // ------------------------------------------------------------------
    // Reading the screen
    // ------------------------------------------------------------------

    pub fn columns(&self) -> usize {
        self.columns as usize
    }

    pub fn cursor(&self) -> (i64, i64) {
        (self.cursor.x, self.cursor.y)
    }

    pub fn cursor_hidden(&self) -> bool {
        self.cursor.hidden
    }

    pub(crate) fn cell(&self, x: usize, y: usize) -> Cell {
        match self.buffer.get(y) {
            Some(Some(line)) => line.get(x as i64),
            _ => Cell::DEFAULT,
        }
    }

    /// pyte's `Screen.display`: one string per line, the stub after a wide
    /// character skipped. Errors where pyte's own `display` raises (a cell
    /// with empty text that is not a stub: `IndexError`).
    pub fn display(&self) -> Result<Vec<String>, RenderError> {
        let mut out = Vec::with_capacity(self.lines as usize);
        for y in 0..self.lines as usize {
            let mut s = String::new();
            let mut is_wide = false;
            for x in 0..self.columns as usize {
                if is_wide {
                    is_wide = false;
                    continue;
                }
                let cell = self.cell(x, y);
                let text = cell.data.as_string();
                let mut chars = text.chars();
                let Some(first) = chars.next() else {
                    return Err(RenderError("IndexError"));
                };
                if chars.map(wcwidth).sum::<i64>() != 0 {
                    return Err(RenderError("AssertionError"));
                }
                is_wide = wcwidth(first) == 2;
                s.push_str(&text);
            }
            out.push(s);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // The stream (pyte.streams.ByteStream + Stream._parser_fsm)
    // ------------------------------------------------------------------

    /// Feed raw PTY bytes. Any error leaves the screen unusable for a reading.
    pub fn feed(&mut self, data: &[u8]) -> Res {
        let text = decode_utf8_like_python(data);
        self.feed_str(&text)
    }

    fn feed_str(&mut self, text: &str) -> Res {
        let mut iter = text.char_indices().peekable();
        while let Some(&(i, c)) = iter.peek() {
            if matches!(self.state, ParseState::Ground) && !is_special(c) {
                // A text run: everything up to the next special character is
                // one `draw` call.
                let mut end = text.len();
                while let Some(&(j, d)) = iter.peek() {
                    if is_special(d) {
                        end = j;
                        break;
                    }
                    iter.next();
                }
                self.draw(text.get(i..end).unwrap_or_default())?;
            } else {
                iter.next();
                self.step(c)?;
            }
        }
        Ok(())
    }

    fn step(&mut self, c: char) -> Res {
        let state = std::mem::take(&mut self.state);
        match state {
            ParseState::Ground => self.ground(c),
            ParseState::Esc => {
                match c {
                    '[' => self.state = Self::csi_start(),
                    ']' => self.state = ParseState::OscCode,
                    '#' => self.state = ParseState::EscSharp,
                    '%' => self.state = ParseState::EscPercent,
                    '(' | ')' => self.state = ParseState::EscCharset,
                    'c' => self.reset(),
                    'D' => self.index(),
                    'E' => self.linefeed(),
                    'M' => self.reverse_index(),
                    'H' => {
                        self.tabstops.insert(self.cursor.x);
                    }
                    '7' => self.save_cursor(),
                    '8' => self.restore_cursor(),
                    _ => {}
                }
                Ok(())
            }
            ParseState::EscSharp => {
                if c == '8' {
                    self.alignment_display();
                }
                Ok(())
            }
            ParseState::EscPercent => {
                if c == '@' {
                    // ByteStream switches to Latin-1 decoding mid-stream: not
                    // modelled, so the render is unreadable rather than wrong.
                    return Err(RenderError("UnsupportedLatin1Charset"));
                }
                Ok(())
            }
            // `ESC (` / `ESC )` consume their charset byte; under UTF-8 pyte
            // ignores it.
            ParseState::EscCharset => Ok(()),
            ParseState::Csi {
                mut params,
                mut current,
                mut private,
            } => {
                match c {
                    '?' => private = true,
                    '\x07' | '\x08' | '\t' | '\n' | '\x0b' | '\x0c' | '\r' => self.basic(c)?,
                    ' ' | '>' => {}
                    '\x18' | '\x1a' => {
                        self.draw(&c.to_string())?;
                        return Ok(());
                    }
                    '0'..='9' => current.push(c),
                    '$' => {
                        self.state = ParseState::CsiDollar;
                        return Ok(());
                    }
                    _ if c.is_numeric() => {
                        // Python `isdigit` accepts some non-ASCII digits that
                        // `int()` may then refuse; not modelled.
                        return Err(RenderError("ValueError"));
                    }
                    _ => {
                        params.push(parse_param(&current));
                        if c == ';' {
                            current.clear();
                        } else {
                            return self.csi_dispatch(c, &params, private);
                        }
                    }
                }
                self.state = ParseState::Csi {
                    params,
                    current,
                    private,
                };
                Ok(())
            }
            ParseState::CsiDollar => Ok(()),
            ParseState::OscCode => {
                if c != 'R' && c != 'P' {
                    self.state = ParseState::Osc;
                }
                Ok(())
            }
            ParseState::Osc => {
                match c {
                    '\x1b' => self.state = ParseState::OscEsc,
                    '\x07' | '\u{9c}' => {}
                    _ => self.state = ParseState::Osc,
                }
                Ok(())
            }
            ParseState::OscEsc => {
                if c != '\\' {
                    self.state = ParseState::Osc;
                }
                Ok(())
            }
        }
    }

    fn csi_start() -> ParseState {
        ParseState::Csi {
            params: Vec::new(),
            current: String::new(),
            private: false,
        }
    }

    /// A special character in the ground state.
    fn ground(&mut self, c: char) -> Res {
        match c {
            '\x1b' => self.state = ParseState::Esc,
            '\u{9b}' => self.state = Self::csi_start(),
            '\u{9d}' => self.state = ParseState::OscCode,
            '\0' | '\x7f' => {}
            // SO / SI are ignored under UTF-8.
            '\x0e' | '\x0f' => {}
            _ => self.basic(c)?,
        }
        Ok(())
    }

    /// pyte's `Stream.basic` table.
    fn basic(&mut self, c: char) -> Res {
        match c {
            '\x08' => self.cursor_back(None),
            '\t' => self.tab(),
            '\n' | '\x0b' | '\x0c' => self.linefeed(),
            '\r' => self.cursor.x = 0,
            // BEL, and SO / SI under UTF-8.
            _ => {}
        }
        Ok(())
    }

    /// pyte's `Stream.csi` table, with the arity and keyword checks Python
    /// would apply to each handler's signature (`TypeError` otherwise).
    fn csi_dispatch(&mut self, c: char, p: &[u32], private: bool) -> Res {
        let n = p.len();
        let first = p.first().copied();
        // A handler taking `count=None` (or one optional positional) and no
        // keyword arguments.
        let one = |n: usize, private: bool| -> Res {
            if n > 1 || private {
                Err(TYPE_ERROR)
            } else {
                Ok(())
            }
        };
        match c {
            '@' => {
                one(n, private)?;
                self.insert_characters(first);
            }
            'A' => {
                one(n, private)?;
                self.cursor_up(first);
            }
            'B' | 'e' => {
                one(n, private)?;
                self.cursor_down(first);
            }
            'C' | 'a' => {
                one(n, private)?;
                self.cursor_forward(first);
            }
            'D' => {
                one(n, private)?;
                self.cursor_back(first);
            }
            'E' => {
                one(n, private)?;
                self.cursor_down(first);
                self.cursor.x = 0;
            }
            'F' => {
                one(n, private)?;
                self.cursor_up(first);
                self.cursor.x = 0;
            }
            'G' | '\'' => {
                one(n, private)?;
                self.cursor_to_column(first);
            }
            'H' | 'f' => {
                if n > 2 || private {
                    return Err(TYPE_ERROR);
                }
                self.cursor_position(first, p.get(1).copied());
            }
            'J' => self.erase_in_display(first.unwrap_or(0))?,
            'K' => {
                // erase_in_line(how=0, private=False): a second positional
                // fills `private`, so a private flag beside it is a duplicate.
                if n > 2 || (n == 2 && private) {
                    return Err(TYPE_ERROR);
                }
                self.erase_in_line(first.unwrap_or(0))?;
            }
            'L' => {
                one(n, private)?;
                self.insert_lines(first);
            }
            'M' => {
                one(n, private)?;
                self.delete_lines(first);
            }
            'P' => {
                one(n, private)?;
                self.delete_characters(first);
            }
            'X' => {
                one(n, private)?;
                self.erase_characters(first);
            }
            // report_device_attributes(mode=0, **kwargs): replies only.
            'c' if n > 1 => return Err(TYPE_ERROR),
            'd' => {
                one(n, private)?;
                self.cursor_to_line(first)?;
            }
            'g' => {
                one(n, private)?;
                match first.unwrap_or(0) {
                    0 => {
                        self.tabstops.remove(&self.cursor.x);
                    }
                    3 => self.tabstops.clear(),
                    _ => {}
                }
            }
            'h' => self.set_mode(p, private),
            'l' => self.reset_mode(p, private),
            'm' => self.select_graphic_rendition(p, private)?,
            // report_device_status(mode): exactly one positional, replies only.
            'n' if n != 1 || private => return Err(TYPE_ERROR),
            'r' => {
                if n > 2 || private {
                    return Err(TYPE_ERROR);
                }
                self.set_margins(first, p.get(1).copied());
            }
            // Everything else goes to `debug`, which accepts anything.
            _ => {}
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // The screen (pyte.screens.Screen), method by method
    // ------------------------------------------------------------------

    fn line_mut(&mut self, y: i64) -> &mut Line {
        let idx = y.clamp(0, self.lines - 1) as usize;
        self.buffer[idx].get_or_insert_with(Line::default)
    }

    fn margins_or_screen(&self) -> (i64, i64) {
        self.margins.unwrap_or((0, self.lines - 1))
    }

    fn reset(&mut self) {
        self.buffer.iter_mut().for_each(|l| *l = None);
        self.margins = None;
        self.mode = [DECAWM, DECTCEM].into_iter().collect();
        self.tabstops = (8..self.columns).step_by(8).collect();
        self.cursor = Cursor::origin();
        self.cursor_position(None, None);
        self.saved_columns = None;
    }

    fn resize_columns(&mut self, columns: i64) {
        if columns == self.columns {
            return;
        }
        if columns < self.columns {
            let old = self.columns;
            for line in self.buffer.iter_mut().flatten() {
                for x in columns..old {
                    line.pop(x);
                }
            }
        }
        self.columns = columns;
        self.set_margins(None, None);
    }

    fn set_margins(&mut self, top: Option<u32>, bottom: Option<u32>) {
        if top.unwrap_or(0) == 0 && bottom.is_none() {
            self.margins = None;
            return;
        }
        let (mtop, mbottom) = self.margins_or_screen();
        let top = match top {
            None => mtop,
            Some(t) => (t as i64 - 1).min(self.lines - 1).max(0),
        };
        let bottom = match bottom {
            None => mbottom,
            Some(b) => (b as i64 - 1).min(self.lines - 1).max(0),
        };
        if bottom - top >= 1 {
            self.margins = Some((top, bottom));
            self.cursor_position(None, None);
        }
    }

    fn shifted(modes: &[u32], private: bool) -> Vec<u32> {
        if private {
            modes.iter().map(|m| m << 5).collect()
        } else {
            modes.to_vec()
        }
    }

    fn set_mode(&mut self, modes: &[u32], private: bool) {
        let list = Self::shifted(modes, private);
        self.mode.extend(list.iter().copied());
        if list.contains(&DECCOLM) {
            self.saved_columns = Some(self.columns);
            self.resize_columns(132);
            // erase_in_display(2) cannot fail.
            let _ = self.erase_in_display(2);
            self.cursor_position(None, None);
        }
        if list.contains(&DECOM) {
            self.cursor_position(None, None);
        }
        // DECSCNM (`?5`) marks cells reverse and selects SGR 7: neither
        // touches a cell's text or its DIM bit, so it is not modelled.
        if list.contains(&DECTCEM) {
            self.cursor.hidden = false;
        }
    }

    fn reset_mode(&mut self, modes: &[u32], private: bool) {
        let list = Self::shifted(modes, private);
        for m in &list {
            self.mode.remove(m);
        }
        if list.contains(&DECCOLM) {
            if self.columns == 132 {
                if let Some(saved) = self.saved_columns.take() {
                    self.resize_columns(saved);
                }
            }
            let _ = self.erase_in_display(2);
            self.cursor_position(None, None);
        }
        if list.contains(&DECOM) {
            self.cursor_position(None, None);
        }
        if list.contains(&DECTCEM) {
            self.cursor.hidden = true;
        }
    }

    /// pyte's `Screen.draw` over one text run. An unprintable character (or a
    /// zero-width one that is not a combining mark) ends the run: the rest of
    /// it is dropped, exactly as pyte's `break` drops it.
    fn draw(&mut self, run: &str) -> Res {
        for c in run.chars() {
            let w = wcwidth(c);
            if self.cursor.x == self.columns {
                if self.mode.contains(&DECAWM) {
                    self.cursor.x = 0;
                    self.linefeed();
                } else if w > 0 {
                    self.cursor.x -= w;
                }
            }
            if self.mode.contains(&IRM) && w > 0 {
                self.insert_characters(Some(w as u32));
            }
            let (x, y, dim, cols) = (self.cursor.x, self.cursor.y, self.cursor.dim, self.columns);
            if w == 1 {
                self.line_mut(y).set(
                    x,
                    Cell {
                        data: CellData::One(c),
                        dim,
                    },
                );
            } else if w == 2 {
                let line = self.line_mut(y);
                line.set(
                    x,
                    Cell {
                        data: CellData::One(c),
                        dim,
                    },
                );
                if x + 1 < cols {
                    line.set(
                        x + 1,
                        Cell {
                            data: CellData::Empty,
                            dim,
                        },
                    );
                }
            } else if w == 0 && canonical_combining_class(c) != 0 {
                let target = if x > 0 {
                    Some((y, x - 1))
                } else if y > 0 {
                    Some((y - 1, cols - 1))
                } else {
                    None
                };
                if let Some((ty, tx)) = target {
                    let line = self.line_mut(ty);
                    let last = line.get(tx);
                    let mut joined = last.data.as_string();
                    joined.push(c);
                    let normalized: String = joined.nfc().collect();
                    line.set(
                        tx,
                        Cell {
                            data: CellData::from_string(normalized),
                            dim: last.dim,
                        },
                    );
                }
            } else {
                break;
            }
            if w > 0 {
                self.cursor.x = (self.cursor.x + w).min(self.columns);
            }
        }
        Ok(())
    }

    fn index(&mut self) {
        let (top, bottom) = self.margins_or_screen();
        if self.cursor.y == bottom {
            for y in top..bottom {
                let moved = self.buffer[(y + 1) as usize].take().unwrap_or_default();
                self.buffer[y as usize] = Some(moved);
            }
            self.buffer[bottom as usize] = None;
        } else {
            self.cursor_down(None);
        }
    }

    fn reverse_index(&mut self) {
        let (top, bottom) = self.margins_or_screen();
        if self.cursor.y == top {
            for y in ((top + 1)..=bottom).rev() {
                let moved = self.buffer[(y - 1) as usize].take().unwrap_or_default();
                self.buffer[y as usize] = Some(moved);
            }
            self.buffer[top as usize] = None;
        } else {
            self.cursor_up(None);
        }
    }

    fn linefeed(&mut self) {
        self.index();
        if self.mode.contains(&LNM) {
            self.cursor.x = 0;
        }
    }

    fn tab(&mut self) {
        let x = self.cursor.x;
        self.cursor.x = self
            .tabstops
            .iter()
            .copied()
            .find(|&stop| x < stop)
            .unwrap_or(self.columns - 1);
    }

    fn save_cursor(&mut self) {
        self.savepoints.push(Savepoint {
            cursor: self.cursor.clone(),
            origin: self.mode.contains(&DECOM),
            wrap: self.mode.contains(&DECAWM),
        });
    }

    fn restore_cursor(&mut self) {
        if let Some(sp) = self.savepoints.pop() {
            if sp.origin {
                self.set_mode(&[DECOM], false);
            }
            if sp.wrap {
                self.set_mode(&[DECAWM], false);
            }
            self.cursor = sp.cursor;
            self.ensure_hbounds();
            self.ensure_vbounds(true);
        } else {
            self.reset_mode(&[DECOM], false);
            self.cursor_position(None, None);
        }
    }

    fn insert_lines(&mut self, count: Option<u32>) {
        let count = or_one(count);
        let (top, bottom) = self.margins_or_screen();
        let y0 = self.cursor.y;
        if top <= y0 && y0 <= bottom {
            for y in (y0..=bottom).rev() {
                if y + count <= bottom && self.buffer[y as usize].is_some() {
                    let moved = self.buffer[y as usize].take();
                    self.buffer[(y + count) as usize] = moved;
                }
                self.buffer[y as usize] = None;
            }
            self.cursor.x = 0;
        }
    }

    fn delete_lines(&mut self, count: Option<u32>) {
        let count = or_one(count);
        let (top, bottom) = self.margins_or_screen();
        let y0 = self.cursor.y;
        if top <= y0 && y0 <= bottom {
            for y in y0..=bottom {
                if y + count <= bottom {
                    // pyte moves the source line only when it exists, and
                    // otherwise leaves this line as it was.
                    if self.buffer[(y + count) as usize].is_some() {
                        let moved = self.buffer[(y + count) as usize].take();
                        self.buffer[y as usize] = moved;
                    }
                } else {
                    self.buffer[y as usize] = None;
                }
            }
            self.cursor.x = 0;
        }
    }

    fn insert_characters(&mut self, count: Option<u32>) {
        let count = or_one(count);
        let (x0, y, cols) = (self.cursor.x, self.cursor.y, self.columns);
        let line = self.line_mut(y);
        let mut x = cols;
        while x >= x0 {
            if x + count <= cols {
                let v = line.get(x);
                line.set(x + count, v);
            }
            line.pop(x);
            x -= 1;
        }
    }

    fn delete_characters(&mut self, count: Option<u32>) {
        let count = or_one(count);
        let (x0, y, cols) = (self.cursor.x, self.cursor.y, self.columns);
        let line = self.line_mut(y);
        for x in x0..cols {
            if x + count <= cols {
                let v = line.pop(x + count).unwrap_or(Cell::DEFAULT);
                line.set(x, v);
            } else {
                line.pop(x);
            }
        }
    }

    fn erase_characters(&mut self, count: Option<u32>) {
        let count = or_one(count);
        let (x0, y, dim, cols) = (self.cursor.x, self.cursor.y, self.cursor.dim, self.columns);
        let line = self.line_mut(y);
        for x in x0..(x0 + count).min(cols) {
            line.set(x, Cell::blank(dim));
        }
    }

    fn erase_in_line(&mut self, how: u32) -> Res {
        let (x0, y, dim, cols) = (self.cursor.x, self.cursor.y, self.cursor.dim, self.columns);
        let range = match how {
            0 => x0..cols,
            1 => 0..(x0 + 1),
            2 => 0..cols,
            // pyte leaves `interval` unbound.
            _ => return Err(RenderError("UnboundLocalError")),
        };
        let line = self.line_mut(y);
        for x in range {
            line.set(x, Cell::blank(dim));
        }
        Ok(())
    }

    fn erase_in_display(&mut self, how: u32) -> Res {
        let y0 = self.cursor.y;
        let range = match how {
            0 => (y0 + 1)..self.lines,
            1 => 0..y0,
            2 | 3 => 0..self.lines,
            _ => return Err(RenderError("UnboundLocalError")),
        };
        let dim = self.cursor.dim;
        for y in range {
            // Only the cells the line already holds are rewritten.
            for cell in self.line_mut(y).cells.iter_mut().flatten() {
                *cell = Cell::blank(dim);
            }
        }
        if how == 0 || how == 1 {
            self.erase_in_line(how)?;
        }
        Ok(())
    }

    fn ensure_hbounds(&mut self) {
        self.cursor.x = self.cursor.x.max(0).min(self.columns - 1);
    }

    fn ensure_vbounds(&mut self, use_margins: bool) {
        let (top, bottom) = match self.margins {
            Some(m) if use_margins || self.mode.contains(&DECOM) => m,
            _ => (0, self.lines - 1),
        };
        self.cursor.y = self.cursor.y.max(top).min(bottom);
    }

    fn cursor_up(&mut self, count: Option<u32>) {
        let (top, _) = self.margins_or_screen();
        self.cursor.y = (self.cursor.y - or_one(count)).max(top);
    }

    fn cursor_down(&mut self, count: Option<u32>) {
        let (_, bottom) = self.margins_or_screen();
        self.cursor.y = (self.cursor.y + or_one(count)).min(bottom);
    }

    fn cursor_back(&mut self, count: Option<u32>) {
        if self.cursor.x == self.columns {
            self.cursor.x -= 1;
        }
        self.cursor.x -= or_one(count);
        self.ensure_hbounds();
    }

    fn cursor_forward(&mut self, count: Option<u32>) {
        self.cursor.x += or_one(count);
        self.ensure_hbounds();
    }

    fn cursor_position(&mut self, line: Option<u32>, column: Option<u32>) {
        let column = or_one(column) - 1;
        let mut line = or_one(line) - 1;
        if let Some((top, bottom)) = self.margins {
            if self.mode.contains(&DECOM) {
                line += top;
                if !(top <= line && line <= bottom) {
                    return;
                }
            }
        }
        self.cursor.x = column;
        self.cursor.y = line;
        self.ensure_hbounds();
        self.ensure_vbounds(false);
    }

    fn cursor_to_column(&mut self, column: Option<u32>) {
        self.cursor.x = or_one(column) - 1;
        self.ensure_hbounds();
    }

    fn cursor_to_line(&mut self, line: Option<u32>) -> Res {
        self.cursor.y = or_one(line) - 1;
        if self.mode.contains(&DECOM) {
            match self.margins {
                Some((top, _)) => self.cursor.y += top,
                None => return Err(RenderError("AssertionError")),
            }
        }
        self.ensure_vbounds(false);
        Ok(())
    }

    fn alignment_display(&mut self) {
        let cols = self.columns;
        for y in 0..self.lines {
            let line = self.line_mut(y);
            for x in 0..cols {
                let cell = line.get(x);
                line.set(
                    x,
                    Cell {
                        data: CellData::One('E'),
                        dim: cell.dim,
                    },
                );
            }
        }
    }

    /// witness.py's `_DimScreen.select_graphic_rendition`, with ONE deliberate
    /// divergence toward safety: SGR parameters are read left to right, 0 and
    /// 22 clear DIM and 2 sets it, the rest go to pyte's own handler (which
    /// takes no keyword argument) — but the sub-parameters of an extended
    /// colour (`38`/`48`/`58` followed by `5;n` or `2;r;g;b`) are consumed
    /// first and never read as SGR codes.
    ///
    /// witness.py tests EVERY parameter, so the `2` that opens a truecolor
    /// `38;2;r;g;b` (or a palette index `38;5;2`) set DIM, and its `0`
    /// components cleared it. On a truecolor host that reads a draft typed
    /// after any coloured span as all-dim placeholder text, and with the
    /// cursor on the composer's first cell as `Clear` — the one misreading the
    /// witness exists to prevent. Neither the E-DR1 captures nor the golden
    /// file contain such a sequence, so the port still agrees with pyte on
    /// every recorded reading. Colon-form sub-parameters (`38:2:…`) are not
    /// re-parsed: the stream ends the CSI at `:` and draws the remainder as
    /// text, as pyte does, which can only add non-blank cells (Draft or
    /// Unknown, never a false Clear).
    fn select_graphic_rendition(&mut self, attrs: &[u32], private: bool) -> Res {
        if !self.keep_dim {
            // The `no_dim` mutation: pyte's own handler, whose `blink` slot is
            // where witness.py keeps DIM.
            if private {
                return Err(TYPE_ERROR);
            }
            if attrs.is_empty() || attrs == [0] {
                self.cursor.dim = false;
                return Ok(());
            }
            let mut rest: Vec<u32> = attrs.iter().rev().copied().collect();
            while let Some(a) = rest.pop() {
                match a {
                    0 | 25 => self.cursor.dim = false,
                    5 => self.cursor.dim = true,
                    38 | 48 => match rest.pop() {
                        Some(5) => {
                            rest.pop();
                        }
                        Some(2) => {
                            for _ in 0..3 {
                                rest.pop();
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            return Ok(());
        }
        let attrs: &[u32] = if attrs.is_empty() { &[0] } else { attrs };
        let mut dim = self.cursor.dim;
        let mut i = 0;
        while let Some(&a) = attrs.get(i) {
            i += 1;
            match a {
                0 | 22 => dim = false,
                2 => dim = true,
                // Extended colour: skip its sub-parameters (see above).
                38 | 48 | 58 => match attrs.get(i) {
                    Some(5) => i += 2,
                    Some(2) => i += 4,
                    _ => {}
                },
                _ => {}
            }
        }
        let rest_nonempty = attrs.iter().any(|a| !matches!(a, 2 | 5 | 25));
        if rest_nonempty && private {
            return Err(TYPE_ERROR);
        }
        self.cursor.dim = dim;
        Ok(())
    }
}

/// Python's `count or 1` over an optional CSI parameter.
fn or_one(count: Option<u32>) -> i64 {
    match count {
        None | Some(0) => 1,
        Some(n) => n as i64,
    }
}

/// `min(int(current or 0), 9999)`.
fn parse_param(digits: &str) -> u32 {
    let mut v: u32 = 0;
    for b in digits.bytes() {
        v = v.saturating_mul(10).saturating_add(u32::from(b - b'0'));
        if v > 9999 {
            return 9999;
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(bytes: &[u8], cols: usize, rows: usize) -> Screen {
        let mut s = Screen::new(cols, rows, true);
        s.feed(bytes).expect("renders");
        s
    }

    #[test]
    fn decode_matches_python_replace_and_holds_a_trailing_partial() {
        assert_eq!(decode_utf8_like_python(b"a\xffb"), "a\u{fffd}b");
        assert_eq!(decode_utf8_like_python(b"a\xe2\x94b"), "a\u{fffd}b");
        assert_eq!(decode_utf8_like_python(b"ab\xe2\x94"), "ab");
        assert_eq!(
            decode_utf8_like_python(b"\xed\xa0\x80"),
            "\u{fffd}\u{fffd}\u{fffd}"
        );
    }

    #[test]
    fn csi_lt_u_draws_the_u_as_pyte_does() {
        let s = render(b"\x1b[<u", 10, 2);
        assert_eq!(s.display().unwrap()[0], "u         ");
    }

    #[test]
    fn dim_is_sgr_2_and_never_a_colour_sub_parameter() {
        let s = render(
            b"\x1b[2ma\x1b[22mb\x1b[38;5;2mc\x1b[38;2;2;0;2md\x1b[48;5;2;58;2;2;2;2me\x1b[2;38;2;0;0;0mf\x1b[39mg\x1b[0mh",
            10,
            1,
        );
        let dims: Vec<bool> = (0..8).map(|x| s.cell(x, 0).dim).collect();
        // a: SGR 2; b: 22 clears; c, d, e: colours carry a 2 and set nothing;
        // f: SGR 2 survives a colour whose components are 0; g: 39 is a
        // colour reset, not a DIM reset; h: 0 clears.
        assert_eq!(dims, [true, false, false, false, false, true, true, false]);
    }

    #[test]
    fn zero_or_huge_sides_are_clamped_not_a_panic() {
        for (c, l) in [(0, 0), (0, 5), (5, 0), (usize::MAX, 3)] {
            let mut s = Screen::new(c, l, true);
            s.feed(b"\x1b[2Jab\r\ncd\x1b[5;5H\x1b[K").expect("renders");
            let d = s.display().expect("displays");
            assert!(!d.is_empty() && d.len() <= MAX_SIDE);
            assert!(s.columns() >= 1 && s.columns() <= MAX_SIDE);
        }
    }

    #[test]
    fn a_private_sgr_aborts_the_render() {
        let mut s = Screen::new(10, 2, true);
        assert_eq!(s.feed(b"\x1b[?1m"), Err(TYPE_ERROR));
    }

    #[test]
    fn an_unprintable_character_drops_the_rest_of_its_run() {
        let s = render(b"ab\x01cd\rx", 10, 1);
        assert_eq!(s.display().unwrap()[0], "xb        ");
    }

    #[test]
    fn wide_characters_take_a_stub_and_display_skips_it() {
        let s = render("\u{4e2d}a".as_bytes(), 6, 1);
        assert_eq!(s.cell(1, 0).data, CellData::Empty);
        assert_eq!(s.display().unwrap()[0], "\u{4e2d}a   ");
    }

    #[test]
    fn scroll_region_scrolls_only_inside_its_margins() {
        let s = render(b"top\x1b[2;3r\x1b[2;1Ha\r\nb\r\nc", 5, 4);
        let d = s.display().unwrap();
        assert_eq!(d[0], "top  ");
        assert_eq!(d[1], "b    ");
        assert_eq!(d[2], "c    ");
    }

    #[test]
    fn cursor_visibility_and_1049_are_as_pyte_reads_them() {
        let s = render(b"\x1b[?1049h\x1b[?25l", 5, 2);
        assert!(s.cursor_hidden());
        let s = render(b"\x1b[?25l\x1b[?25h", 5, 2);
        assert!(!s.cursor_hidden());
    }
}
