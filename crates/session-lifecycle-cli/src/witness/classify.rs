//! The composer witness: a 1:1 port of E-DR1's `witness.py` `classify_bytes`
//! (dev-notes `investigation-results/2026-10-28-agentic-process-session-lifecycle/experiments/E-DR1/witness.py`,
//! blob `04aa9ed0`, vendored at `fixtures/edr1/witness.py`).
//!
//! A POSITIVE witness only:
//!
//! - **Clear** — exactly one Claude Code composer is on screen (a prompt-glyph
//!   row directly under a horizontal rule, closed by a rule below), every cell
//!   after the glyph is blank or DIM (Claude Code's placeholder hint), and the
//!   visible cursor sits at the composer's first input cell.
//! - **Draft** — that composer holds at least one non-blank, non-dim cell.
//! - **Unknown** — anything else: no composer, more than one, a hidden or
//!   misplaced cursor over a blank composer, an empty or unrenderable buffer,
//!   or a truncated buffer with no full-redraw anchor in what was retained.
//!
//! Unknown is never Clear and never Draft. Nothing here writes to a pane.

use serde::Serialize;
use session_lifecycle::ComposerWitness;

use super::screen::{py_isspace, Screen};

/// Claude Code 2.1.x draws U+276F; `>` on older builds.
const PROMPT_GLYPHS: [char; 2] = ['\u{276f}', '>'];
const RULE: char = '\u{2500}';
/// Byte sequences after which Claude Code redraws the screen below the cursor
/// in full: alt-screen enter (the fullscreen renderer), full clear, reset.
const ANCHORS: [&[u8]; 3] = [b"\x1b[?1049h", b"\x1b[2J", b"\x1bc"];
/// How far below the prompt row the composer's closing rule may sit.
const MAX_COMPOSER_ROWS: usize = 60;
/// Geometry caps: over any of them the reading is Unknown, never a render.
pub const MAX_COLS: usize = 1000;
pub const MAX_ROWS: usize = 1000;
pub const MAX_CELLS: usize = 500_000;

/// The witness's rules. [`Rules::SHIPPED`] is the only value production code
/// uses; each `false` field is one of witness.py's five selftest mutations,
/// and the cells in `super::tests` must turn red under every one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rules {
    /// SGR 2 (dim) is tracked, so the placeholder hint is not a draft
    /// (mutation `no_dim` when false).
    pub keep_dim: bool,
    /// A truncated buffer is replayed only from its last full-redraw anchor
    /// (mutation `no_anchor_rule` when false).
    pub anchor_rule: bool,
    /// A composer's prompt row must sit directly under a rule (mutation
    /// `no_rule_above` when false).
    pub rule_above: bool,
    /// More than one composer reads Unknown (mutation `first_candidate` when
    /// false: the first one is used).
    pub ambiguous_is_unknown: bool,
    /// A blank composer reads Clear only with the visible cursor at its first
    /// input cell (mutation `no_cursor_rule` when false).
    pub cursor_rule: bool,
}

impl Rules {
    pub const SHIPPED: Rules = Rules {
        keep_dim: true,
        anchor_rule: true,
        rule_above: true,
        ambiguous_is_unknown: true,
        cursor_rule: true,
    };
}

/// witness.py's five selftest mutations, by their witness.py names.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mutation {
    NoDim,
    NoAnchorRule,
    NoRuleAbove,
    FirstCandidate,
    NoCursorRule,
}

#[cfg(test)]
impl Mutation {
    pub(crate) const ALL: [Mutation; 5] = [
        Mutation::NoDim,
        Mutation::NoAnchorRule,
        Mutation::NoRuleAbove,
        Mutation::FirstCandidate,
        Mutation::NoCursorRule,
    ];
}

#[cfg(test)]
impl Rules {
    /// The shipped rules with one witness.py mutation applied.
    pub(crate) fn mutant(m: Mutation) -> Rules {
        let mut r = Rules::SHIPPED;
        match m {
            Mutation::NoDim => r.keep_dim = false,
            Mutation::NoAnchorRule => r.anchor_rule = false,
            Mutation::NoRuleAbove => r.rule_above = false,
            Mutation::FirstCandidate => r.ambiguous_is_unknown = false,
            Mutation::NoCursorRule => r.cursor_rule = false,
        }
        r
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum State {
    Clear,
    Draft,
    Unknown,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Clear => "Clear",
            State::Draft => "Draft",
            State::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Detail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<[i64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_hidden: Option<bool>,
    /// `(prompt row, closing-rule row)` of every composer found.
    pub candidates: Vec<[usize; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchored_at: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<[usize; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dim_cells: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_offset: Option<u64>,
}

/// One witness reading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reading {
    pub state: State,
    pub reason: String,
    /// The composer rows' text after the glyph column (dim cells included),
    /// as witness.py reports it. Set on Draft only.
    pub text: String,
    /// The composer's NON-dim text: dim cells read as blanks, each row
    /// right-trimmed, the whole trimmed. Set on Draft only; this is what the
    /// echo check compares.
    pub input_text: String,
    pub detail: Detail,
}

impl Reading {
    fn unknown(reason: impl Into<String>, detail: Detail) -> Reading {
        Reading {
            state: State::Unknown,
            reason: reason.into(),
            text: String::new(),
            input_text: String::new(),
            detail,
        }
    }

    /// The kernel's input-axis witness (`session_lifecycle::input_from`).
    pub fn composer_witness(&self) -> ComposerWitness {
        match self.state {
            State::Clear => ComposerWitness::Empty,
            State::Draft => ComposerWitness::Text {
                bytes: u32::try_from(self.input_text.len()).unwrap_or(u32::MAX),
            },
            State::Unknown => ComposerWitness::Unreadable,
        }
    }
}

/// Python's `bytes.rfind`.
fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len())
        .rev()
        .find(|&i| hay.get(i..i + needle.len()) == Some(needle))
}

/// `_is_rule`: at least 20 characters once stripped, at least 90% of them `─`.
fn is_rule(line: &str) -> bool {
    let s = line.trim_matches(py_isspace);
    let len = s.chars().count();
    let rules = s.chars().filter(|&c| c == RULE).count();
    // Python compares `count >= 0.9 * len` in floating point; so does this.
    len >= 20 && rules as f64 >= 0.9 * len as f64
}

/// The prompt-glyph test: the line's first character is a prompt glyph (so it
/// is not indented: witness.py's `lstrip(" ")` length check).
fn is_prompt_row(line: &str) -> bool {
    line.chars()
        .next()
        .is_some_and(|c| PROMPT_GLYPHS.contains(&c))
}

/// Python `line[:1].strip()` is non-empty.
fn starts_with_non_space(line: &str) -> bool {
    line.chars().next().is_some_and(|c| !py_isspace(c))
}

/// Python `line[2:]`.
fn after_glyph_column(line: &str) -> &str {
    match line.char_indices().nth(2) {
        Some((i, _)) => line.get(i..).unwrap_or_default(),
        None => "",
    }
}

/// Classify a pane buffer (`GET /terminals/{id}/buffer`'s decoded bytes) at
/// the pane's `cols` x `rows`. `start_offset > 0` means the ring dropped the
/// stream's head.
pub fn classify_bytes(
    data: &[u8],
    cols: usize,
    rows: usize,
    start_offset: u64,
    rules: Rules,
) -> Reading {
    if data.is_empty() {
        return Reading::unknown("empty_buffer", Detail::default());
    }
    if cols == 0 || rows == 0 {
        return Reading::unknown("invalid_geometry", Detail::default());
    }
    if cols > MAX_COLS || rows > MAX_ROWS || cols * rows > MAX_CELLS {
        // A pane geometry no real pane has: refuse it rather than allocate
        // for it.
        return Reading::unknown("geometry_over_cap", Detail::default());
    }
    let mut replay = data;
    let mut anchored = None;
    if start_offset > 0 && rules.anchor_rule {
        // The emulator's starting state is unknown unless the retained bytes
        // hold a full redraw; replay only from the last one.
        let idx = ANCHORS.iter().filter_map(|a| rfind(data, a)).max();
        match idx {
            None => {
                return Reading::unknown(
                    "truncated_without_anchor",
                    Detail {
                        start_offset: Some(start_offset),
                        ..Detail::default()
                    },
                )
            }
            Some(i) => {
                // LIMIT (A4, inherited from witness.py, follow-up): the replay
                // starts on a FRESH screen at the anchor, so state set before
                // it in the dropped head (scroll margins, DECAWM/DECOM, SGR,
                // cursor visibility) is assumed default, and `ESC c` / `ESC[2J`
                // are trusted to be full redraws without checking what follows.
                replay = data.get(i..).unwrap_or_default();
                anchored = Some(i);
            }
        }
    }
    let mut sc = Screen::new(cols, rows, rules.keep_dim);
    if let Err(e) = sc.feed(replay) {
        return Reading::unknown(format!("render_error:{}", e.0), Detail::default());
    }
    // pyte's `display` raising here would escape witness.py's try block; an
    // unreadable render is Unknown either way.
    let lines = match sc.display() {
        Ok(l) => l,
        Err(e) => return Reading::unknown(format!("render_error:{}", e.0), Detail::default()),
    };
    classify_screen(&sc, &lines, cols, rows, anchored, rules)
}

/// What an UNKNOWN reading's composer rows still render as, for the at-stop
/// verdict's draft snapshot (lifecycle plan Phase 40 item 7a): the text after
/// the glyph column of every composer candidate the reading located (an
/// `ambiguous_composer`, say), re-rendered exactly as [`classify_bytes`]
/// rendered it (same anchor, same `keep_dim`). `None` when the reading found
/// no candidate, the render fails, or every candidate row is blank: nothing
/// renderable is never an empty string.
pub fn renderable_input(
    data: &[u8],
    cols: usize,
    rows: usize,
    reading: &Reading,
    rules: Rules,
) -> Option<String> {
    if reading.detail.candidates.is_empty()
        || cols == 0
        || rows == 0
        || cols > MAX_COLS
        || rows > MAX_ROWS
        || cols * rows > MAX_CELLS
    {
        return None;
    }
    let replay = match reading.detail.anchored_at {
        Some(i) => data.get(i..)?,
        None => data,
    };
    let mut sc = Screen::new(cols, rows, rules.keep_dim);
    sc.feed(replay).ok()?;
    let lines = sc.display().ok()?;
    let mut out: Vec<&str> = Vec::new();
    for &[y0, y1] in &reading.detail.candidates {
        for y in y0..y1 {
            let l = lines.get(y).map_or("", |l| after_glyph_column(l));
            out.push(l.trim_end_matches(py_isspace));
        }
    }
    let text = out.join("\n");
    let text = text.trim_matches('\n');
    (!text.trim_matches(py_isspace).is_empty()).then(|| text.to_string())
}

fn classify_screen(
    sc: &Screen,
    lines: &[String],
    cols: usize,
    rows: usize,
    anchored: Option<usize>,
    rules: Rules,
) -> Reading {
    let mut cands: Vec<[usize; 2]> = Vec::new();
    for (y, line) in lines.iter().enumerate() {
        if !is_prompt_row(line) {
            continue;
        }
        // A composer: a rule directly above, and a rule below its block.
        if rules.rule_above && (y == 0 || !lines.get(y - 1).is_some_and(|l| is_rule(l))) {
            continue;
        }
        let mut end = None;
        for yy in (y + 1)..rows.min(y + MAX_COMPOSER_ROWS) {
            let Some(below) = lines.get(yy) else { break };
            if is_rule(below) {
                end = Some(yy);
                break;
            }
            // Continuation rows of a multi-line draft are indented, never
            // another prompt.
            if starts_with_non_space(below) {
                end = None;
                break;
            }
        }
        if let Some(end) = end {
            cands.push([y, end]);
        }
    }
    let (cx, cy) = sc.cursor();
    let mut detail = Detail {
        cursor: Some([cx, cy]),
        cursor_hidden: Some(sc.cursor_hidden()),
        candidates: cands.clone(),
        anchored_at: anchored,
        ..Detail::default()
    };
    let Some(&[y0, y1]) = cands.first() else {
        return Reading::unknown("no_composer", detail);
    };
    if cands.len() > 1 && rules.ambiguous_is_unknown {
        return Reading::unknown("ambiguous_composer", detail);
    }
    let mut normal = 0usize;
    let mut dim = 0usize;
    let mut input_rows: Vec<String> = Vec::new();
    for y in y0..y1 {
        let mut row = String::new();
        for x in 2..cols {
            let cell = sc.cell(x, y);
            let counts = cell.data.has_non_space() && !cell.data.is_nbsp();
            if counts {
                if cell.dim {
                    dim += 1;
                } else {
                    normal += 1;
                }
            }
            if cell.dim {
                row.push(' ');
            } else {
                row.push_str(&cell.data.as_string());
            }
        }
        input_rows.push(row.trim_end_matches(py_isspace).to_string());
    }
    detail.rows = Some([y0, y1]);
    if normal > 0 {
        let text = (y0..y1)
            .map(|y| {
                lines
                    .get(y)
                    .map(|l| after_glyph_column(l).trim_end_matches(py_isspace))
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Reading {
            state: State::Draft,
            reason: "text_on_input_row".into(),
            text: text.trim_matches('\n').to_string(),
            input_text: input_rows.join("\n").trim_matches(py_isspace).to_string(),
            detail,
        };
    }
    let at_start = !rules.cursor_rule || (!sc.cursor_hidden() && cy == y0 as i64 && cx == 2);
    if at_start {
        detail.dim_cells = Some(dim);
        return Reading {
            state: State::Clear,
            reason: if dim == 0 {
                "blank_input_cursor_at_start"
            } else {
                "placeholder_only_cursor_at_start"
            }
            .into(),
            text: String::new(),
            input_text: String::new(),
            detail,
        };
    }
    Reading::unknown("blank_input_cursor_not_at_start", detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfind_matches_python() {
        assert_eq!(rfind(b"abcabc", b"bc"), Some(4));
        assert_eq!(rfind(b"ab", b"abc"), None);
        assert_eq!(rfind(b"xx", b"y"), None);
    }

    #[test]
    fn rule_needs_twenty_stripped_chars_at_ninety_percent() {
        assert!(is_rule(&"\u{2500}".repeat(20)));
        assert!(!is_rule(&"\u{2500}".repeat(19)));
        assert!(is_rule(&format!("  {}x  ", "\u{2500}".repeat(9 * 3))));
        assert!(!is_rule(&format!("{}xxxx", "\u{2500}".repeat(20))));
    }

    #[test]
    fn composer_witness_maps_to_the_kernel_axis() {
        let mut r = Reading::unknown("x", Detail::default());
        assert_eq!(r.composer_witness(), ComposerWitness::Unreadable);
        r.state = State::Clear;
        assert_eq!(r.composer_witness(), ComposerWitness::Empty);
        r.state = State::Draft;
        r.input_text = "/exit".into();
        assert_eq!(r.composer_witness(), ComposerWitness::Text { bytes: 5 });
    }
}
