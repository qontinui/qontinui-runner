//! Graceful exit of a terminal-hosted `claude` — type `/exit` at an empty
//! prompt, wait for the process to leave, only then close the tab (plan
//! `2026-09-13-drained-runner-never-reaches-idle`, design decision D5).
//!
//! ## Why not `close`
//!
//! Every close in the runner ends in `TerminalSession::close_with_deadline`,
//! which kills the pane's process (an in-process tree kill on Windows, a `SIGTERM` to
//! the single shell pid on Unix) and releases the pty — a kill of a live agent
//! that can drop its transcript tail. Wind-down must never do that to a live
//! `claude`.
//!
//! ## The protocol ([`drive_graceful_exit`])
//!
//! 1. **Probe the pane's process subtree.** No `claude` → `NoLiveClaude`, and
//!    nothing is typed (typing into a bare shell is not a no-op). An
//!    unreadable table → `ProbeUnavailable`.
//!
//!    A pid is a `claude` on either of two witnesses: its image name, or a
//!    Claude Code registry record (`<CLAUDE_CONFIG_DIR>/sessions/<pid>.json`)
//!    that names it, whatever its image — the one an npm-installed Claude
//!    Code, which runs as `node … cli.js`, is seen by ([`RegistryWitness`]).
//!    A registry that cannot settle a pid whose image could be a JS-runtime
//!    Claude Code (`node`, `bun`; a `sessions/` dir that exists and cannot be
//!    listed, a record that does not parse) is an unreadable probe —
//!    `ProbeUnavailable` — never `NoLiveClaude`.
//!
//!    **Then check the close authority.** A live `claude` has been found and
//!    nothing has been typed yet. A caller that presents no
//!    [`CloseAuthority`] is refused `NoCloseAuthority` here (plan
//!    `2026-10-28-one-session-lifecycle-authority`, Phase 14 / R0a). There are
//!    two production minters: the wind-down executor's `finished_close` arm,
//!    from a guard `Close`, and a person's order about one tab
//!    ([`crate::session::closing::anyway`]). Every other production call that
//!    finds a live `claude` ends here — see
//!    [`crate::terminal::close_authority`].
//!
//!    Past the authority: more than one `claude` (a nested one would not
//!    leave with `/exit`), or a `claude` with child processes attached →
//!    `Refused`. A direct child the caller's [`ChildExemptions`] admits is not
//!    counted: a [`ChildExemption::ProvenStray`] the close recorded,
//!    re-proven stray at this probe (`stray_wait::reprove_strays`: same pid,
//!    start ticks and argv, and a fresh verdict of the same class), and a
//!    [`ChildExemption::ShimOrPump`] child `classify_child` proves to be the
//!    session's own MCP shim at this probe (plan
//!    `2026-11-04-runner-finished-close-closes-nothing-on-any-box`, Phase 2b;
//!    only the `finished_close` arm asks for it). It fails closed, and the refusal names any child it left out (plan
//!    `2026-11-08-wind-down-exempts-proven-strays-from-graceful-exit-child-refusal`).
//!    Only the FIRST probe applies exemptions; it is the one whose child count
//!    this gate reads.
//!
//!    A finished tab's close asks for more ([`ChildExemption::OfAnIdleSession`]):
//!    what a session leaves running while it is idle is no work, so once Claude
//!    Code's own status record reads `idle` AT this probe, no child of the
//!    `claude` counts, and a further process with the image `claude` counts
//!    only when Claude Code keeps a session record for it ([`PaneSession`]).
//!    Claude Code starts processes of its own beside every session (its MCP
//!    shims, and since 2.1.353 a search helper that runs from the `claude`
//!    image), and counting those refused nearly every close.
//! 2. **Check the screen** ([`exit_prompt_ready`]): the cursor sits at the
//!    start of an empty `❯` input line, the screen looks idle, and no dialog is
//!    showing. Otherwise `Refused` — typing `\r` into a permission dialog would
//!    APPROVE a tool call, and typing `/exit` after an unsent draft would
//!    submit `draft/exit`. When the probe has just read the session as idle,
//!    the screen is asked only for an empty input box without a dialog
//!    ([`idle_session_prompt`]).
//! 3. **Type `/exit`, confirm the echo** ([`exit_echoed`]) on the input line,
//!    then submit with `\r`. No echo within [`ECHO_TIMEOUT`] → clear the line
//!    (Ctrl-U) and `Refused`.
//! 4. **Wait** up to the deadline, probing every [`POLL_INTERVAL`]. The
//!    `claude` counts as gone only when [`GONE_PROBES_REQUIRED`] consecutive
//!    probes find no `claude` in the subtree AND every `claude` identity ever
//!    seen (pid plus start time, so a reused pid is not mistaken for it) is
//!    absent from the WHOLE process table — a process re-parented out of the
//!    subtree while still attached to the pty is still alive.
//! 5. **Gone → close the tab → `Exited`.** Still there at the deadline →
//!    `ExitStuck`, the process LEFT RUNNING and the tab left open.
//!
//! There is no kill anywhere in this module; the tab-closing callback is
//! reachable only from the gone arm, and the tests below pin that. The one
//! public entry point is `TerminalManager::graceful_exit`, which takes the
//! caller's `Option<CloseAuthority>` and hands it to [`drive_graceful_exit`]. Its close skips
//! the kill entirely when the pane's own process (the `claude`, when it is the
//! pane root) has already exited.
//!
//! ## Evidence
//!
//! Measured 2026-09-13 against Claude Code 2.1.270 in a pty harness (`claude
//! --dangerously-skip-permissions`, no prompt ever sent, 120×40):
//!
//! - `/exit` + `\r` ended the process with exit code 0 in every trial,
//!   0.85–0.93 s after the `\r` (6 of 6 across one-write and split shapes, and
//!   again in the echo-confirmed shape this module uses: 0.895 s).
//! - An EMPTY prompt is not blank: it renders a placeholder
//!   (`❯ Try "write a test for <filepath>"`) with the cursor at the input
//!   start (column 2). An unsent draft renders the same way as text, but
//!   leaves the cursor after the draft (column 21 for a 19-character draft).
//!   The cursor column is therefore the discriminator, with the placeholder's
//!   `Try "` prefix as a second check.
//! - After typing `/exit` the input line reads `❯ /exit` with the cursor at
//!   column 7, while a slash-command menu opens above the input box.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::Serialize;

use crate::process_capture::process_tree::{
    inclusive_subtree_pids, is_countable_claude, may_be_js_runtime_claude, ProcessSnapshot,
    PID_REUSE_SKEW_MS,
};
use crate::session::claude_activity::{self, LivePid, RecordDepth, RecordReading};
use crate::terminal::close_authority::CloseAuthority;
use qontinui_runner_lib::looping_agent::idle::{
    snapshot_looks_idle, DIALOG_CHROME_MARKERS, DIALOG_SCAN_ROWS,
};

/// The command typed at the prompt. Submitted separately ([`SUBMIT`]) once it
/// has echoed on the input line.
pub const EXIT_TEXT: &[u8] = b"/exit";

/// Enter.
pub const SUBMIT: &[u8] = b"\r";

/// Ctrl-U: clears the input line when `/exit` did not echo as expected.
pub const CLEAR_INPUT_LINE: &[u8] = b"\x15";

/// How long to wait for `claude` to leave before reporting `ExitStuck`.
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(60);

/// Spacing between process-table probes while waiting. Each probe is a fresh
/// in-process walk of the whole table (`process_table::snapshot_fresh` — never
/// the memo, so two consecutive "gone" probes are two observations); on
/// Windows that walk opens every process, so Windows probes at most once a
/// second.
#[cfg(windows)]
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Spacing between process-table probes while waiting (see the Windows twin).
#[cfg(not(windows))]
pub const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// How long typed `/exit` may take to appear on the input line.
pub const ECHO_TIMEOUT: Duration = Duration::from_secs(2);

/// Spacing between screen reads while waiting for the echo.
pub const ECHO_POLL: Duration = Duration::from_millis(50);

/// Consecutive "gone" probes required before the tab is closed.
pub const GONE_PROBES_REQUIRED: u32 = 2;

/// The placeholder Claude Code renders on an empty input line.
const PLACEHOLDER_PREFIX: &str = "Try \"";

// `DIALOG_SCAN_ROWS` — rows above the cursor scanned for a dialog when no
// input-box edge bounds the scan. Shared with the looping-agent supervisor's
// dialog guard (`looping_agent::idle::snapshot_shows_dialog`).

/// Case-insensitive text that marks a dialog rather than the input prompt.
const DIALOG_MARKERS: &[&str] = &["do you want", "allow", "esc to cancel", "enter to confirm"];

/// Timing knobs for [`drive_graceful_exit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitTiming {
    pub deadline: Duration,
    pub poll: Duration,
    pub echo_timeout: Duration,
    pub echo_poll: Duration,
}

impl ExitTiming {
    /// Production timing with the given deadline.
    pub fn with_deadline(deadline: Duration) -> Self {
        Self {
            deadline,
            poll: POLL_INTERVAL,
            echo_timeout: ECHO_TIMEOUT,
            echo_poll: ECHO_POLL,
        }
    }
}

// ---------------------------------------------------------------------------
// Screen checks
// ---------------------------------------------------------------------------

/// The rendered grid as the screen checks read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenText {
    pub lines: Vec<String>,
    pub cursor_row: u16,
    pub cursor_col: u16,
    /// The DIM attribute of each character of `lines[cursor_row]`, indexed
    /// as that row's `chars()` are (the grid's own cells, wide-glyph right
    /// halves skipped; it may run past the trimmed text). `None` when the
    /// attributes were not read — a text-only screen — which makes every
    /// non-placeholder input read as a draft, as before.
    pub cursor_row_dim: Option<Vec<bool>>,
}

/// The `❯` input line on the cursor row: the marker's column and the text
/// after it, trimmed (including a non-breaking space and a box edge `│`).
struct PromptLine {
    marker_col: usize,
    input: String,
    /// Every visible character after the marker is painted DIM — Claude
    /// Code's ghost text (a prompt suggestion such as `run the tests now`, or
    /// `_(No suggestion.)_`), never typed input, which is painted normal.
    /// `false` whenever the attributes are unknown.
    input_dim_only: bool,
}

fn prompt_line(screen: &ScreenText) -> Option<PromptLine> {
    let row = screen.lines.get(usize::from(screen.cursor_row))?;
    let mut line = prompt_row(row)?;
    line.input_dim_only = screen.cursor_row_dim.as_ref().is_some_and(|dim| {
        row.chars()
            .enumerate()
            .skip(line.marker_col + 1)
            .filter(|(_, c)| !c.is_whitespace() && *c != '│')
            .all(|(i, _)| dim.get(i).copied().unwrap_or(false))
    });
    Some(line)
}

/// The `❯` marker's column on `row` and the text after it, trimmed
/// (including a non-breaking space and a box edge `│`); `None` without one.
/// Reads text only, so `input_dim_only` is `false` (attributes unknown);
/// [`prompt_line`] fills it from the screen's cursor-row attributes.
fn prompt_row(row: &str) -> Option<PromptLine> {
    let chars: Vec<char> = row.chars().collect();
    let marker_col = chars.iter().position(|&c| c == '❯')?;
    let rest: String = chars[marker_col + 1..].iter().collect();
    let input = rest.trim().trim_end_matches('│').trim().to_string();
    Some(PromptLine {
        marker_col,
        input,
        input_dim_only: false,
    })
}

/// The ONE draft rule: input-line text that is neither empty nor the CLI's
/// empty-prompt placeholder is something the operator typed and has not sent.
fn is_unsent_draft(input: &str) -> bool {
    !input.is_empty() && !input.starts_with(PLACEHOLDER_PREFIX)
}

/// Whether the `❯` input marker OPENS `row` (after indentation or a box
/// edge), draft or not. A status line that merely ends in `❯`, the shape of a
/// starship-style shell prompt, is not an input row.
pub(crate) fn is_prompt_row(row: &str) -> bool {
    row.trim_start_matches(|c: char| c.is_whitespace() || c == '│')
        .starts_with('❯')
}

/// Whether `row`, the cursor's row with the cursor at `cursor_col`, is an
/// EMPTY `❯` input line by the rules [`input_prompt_ready`] applies: the
/// marker opens the row, the cursor sits at the input start, and nothing but
/// the placeholder follows the marker. The cursor is what tells the
/// placeholder from a typed draft that begins `Try "`, which leaves the
/// cursor after its text. For the migration follow-up's limit-wait gate.
pub(crate) fn row_is_idle_input_at(row: &str, cursor_col: u16) -> bool {
    is_prompt_row(row)
        && prompt_row(row).is_some_and(|line| {
            usize::from(cursor_col) == input_start(&line) && !is_unsent_draft(&line.input)
        })
}

/// The column typed input starts at: the marker, one separator, then input.
fn input_start(line: &PromptLine) -> usize {
    line.marker_col + 2
}

/// `1. Yes`-shaped: a numbered choice, after any leading marker or box edge.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub(crate) fn is_numbered_option(text: &str) -> bool {
    let body = text.trim_start_matches(|c: char| c.is_whitespace() || c == '│' || c == '❯');
    let digits = body.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && body[digits..].starts_with(". ")
}

/// Only box-drawing characters: the input box's top edge.
pub(crate) fn is_box_edge(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && t.chars().all(|c| "─━╭╮╰╯┌┐└┘│".contains(c))
}

// `DIALOG_CHROME_MARKERS` — dialog text that is Claude Code's own CHROME rather
// than prose: the key hints a dialog prints under its choices. Unlike `do you
// want` / `allow`, these do not turn up in an ordinary finished turn ("Do you
// want me to run the tests?", "the allowlist"), so a check that must ADMIT the
// common idle screen can scan for them without refusing it. The one list lives
// beside the idle predicate, which the looping-agent supervisor's dialog guard
// (`snapshot_shows_dialog`) reads too.

/// May `/exit` be typed now? `Ok` only for an idle screen whose cursor sits at
/// the start of an empty `❯` input line with no dialog showing. The `Err`
/// names what was seen.
///
/// Scans for the full [`DIALOG_MARKERS`] list, including prose-shaped
/// phrases. That errs toward refusing, which is right for `/exit`: a refusal
/// only postpones a wind-down.
///
/// Unlike [`input_prompt_ready`], this one also takes a line of wholly DIM ghost text
/// (a prompt suggestion) as empty. That is safe here without a trade-off: `/exit`
/// is submitted only after [`exit_echoed`] reads the line as exactly `/exit`,
/// so if the DIM reading were ever wrong and the line held a draft, the echo
/// would read `/exit<draft>`, nothing would be submitted, and the Ctrl-U
/// recovery would leave the draft alone ([`input_is_only_our_exit_text`]).
pub fn exit_prompt_ready(screen: &ScreenText) -> Result<(), String> {
    prompt_ready_with(screen, DIALOG_MARKERS, true, GhostText::Empty).map_err(|seen| seen.why)
}

/// Is the input box of a session KNOWN TO BE IDLE empty, and what is in the
/// way when it is not? The one screen check of a finished tab's close: it
/// answers the closing rule's prompt row, and it is asked again right before
/// `/exit` is typed ([`SessionReading::Idle`]).
///
/// It differs from [`exit_prompt_ready`] in two things, both because Claude
/// Code's own status record (or an ended transcript) has already said that no
/// turn is running:
///
/// - the screen need not LOOK idle. A completed turn's own line, a banner or a
///   status line that moves has been read as a running turn before, and then
///   the tab stayed open for good;
/// - only the key hints a dialog prints ([`DIALOG_CHROME_MARKERS`]) mean a
///   dialog. "Do you want" and "allow" stand in ordinary last answers.
///
/// What a real dialog shows is still refused: its selected choice sits under
/// the cursor as a numbered option, and it prints its key hints.
pub fn idle_session_prompt(screen: &ScreenText) -> Result<(), NotReady> {
    prompt_ready_with(screen, DIALOG_CHROME_MARKERS, false, GhostText::Empty)
}

/// May a message be PASTED into the input box now? The same checks as
/// [`exit_prompt_ready`] — cursor-row `❯`, the shared turn-complete predicate,
/// cursor at the input start, nothing typed but the placeholder, no numbered
/// choice in the box region — but the dialog-text scan looks only for
/// [`DIALOG_CHROME_MARKERS`].
///
/// The difference is deliberate. The session message poller re-checks every
/// 10 s for as long as a message is pending, and an idle screen does not
/// change, so a check that refuses a common idle screen (a turn that ended
/// "Do you want me to …?") would hold every message to that session until
/// the operator next typed. A real permission dialog is still refused: its
/// selected choice sits on the cursor row as a numbered option, and it prints
/// the chrome hints.
///
/// A prompt suggestion (DIM ghost text) is NOT taken as empty here: a paste is
/// submitted with a bare CR and no echo check, and a CR into a box whose paste
/// was lost could submit the suggestion instead.
pub fn input_prompt_ready(screen: &ScreenText) -> Result<(), String> {
    prompt_ready_with(screen, DIALOG_CHROME_MARKERS, true, GhostText::Draft)
        .map_err(|seen| seen.why)
}

/// May the looping-agent supervisor's nudge be pasted now?
/// [`input_prompt_ready`], except that a wholly DIM prompt suggestion counts
/// as empty.
///
/// An idle Claude Code pane paints such a suggestion routinely and keeps it
/// until someone types, so refusing it would hold every later cycle of an
/// unattended agent. The cost is the one [`input_prompt_ready`] names: were the
/// paste lost, the submitting CR could send the suggestion. In a looping
/// agent's own pane that is one stray turn; an operator's session, which the
/// message poller writes to, does not get that trade.
pub fn nudge_prompt_ready(screen: &ScreenText) -> Result<(), String> {
    prompt_ready_with(screen, DIALOG_CHROME_MARKERS, true, GhostText::Empty)
        .map_err(|seen| seen.why)
}

/// Is the input area clear — an empty `❯` input line under the cursor with no
/// numbered choice and no dialog text — WITHOUT the turn-complete predicate?
/// Everything [`exit_prompt_ready`] checks except "the screen looks idle", so
/// it answers "would a close destroy a draft or answer a dialog?" on its own.
/// The wind-down verdict reads it as the grid's veto (plan
/// `2026-10-23-wind-down-idle-check-mistakes-the-completed-turn-line-for-a-spinner`,
/// D3), where whether the session is WORKING comes from Claude Code's record
/// instead. Scans the full [`DIALOG_MARKERS`] list, like [`exit_prompt_ready`]:
/// for a close, erring toward refusing is right. It types nothing, so it is
/// not an arm of the busy/idle typing pair below.
pub fn exit_input_area_clear(screen: &ScreenText) -> Result<(), String> {
    prompt_ready_with(screen, DIALOG_MARKERS, false, GhostText::Empty).map_err(|seen| seen.why)
}

/// May a message be typed into the input box of a BUSY turn? (plan
/// `2026-10-21-operator-prepare-for-restart-and-progressive-restore`, D2.)
///
/// [`input_prompt_ready`] minus the turn-complete predicate, plus the busy
/// marker ([`crate::terminal::account_migration::BUSY_MARKER`]): Claude is
/// mid-turn, AND its input box is the thing under the cursor, empty, with no
/// numbered choice selected and no dialog chrome showing. Every screen check
/// [`input_prompt_ready`] makes except "the screen looks idle" is kept, so a
/// permission dialog that opens during a turn is refused here exactly as it
/// is there.
///
/// Requiring the busy marker keeps the two arms disjoint: an idle screen is
/// [`input_prompt_ready`]'s, never this one's, so a caller cannot reach an
/// idle pane through the arm that skips the idle check.
///
/// Whether Claude Code QUEUES text typed into a busy turn's prompt box, and
/// delivers it at the next input point, is the plan's Phase 1 probe 2 — this
/// predicate only says the box is safe to type into.
pub fn busy_prompt_accepts_input(screen: &ScreenText) -> Result<(), String> {
    if !shows_busy_marker(screen) {
        return Err(format!(
            "no busy marker (`{}`) on screen — not a busy turn",
            super::account_migration::BUSY_MARKER
        ));
    }
    prompt_ready_with(screen, DIALOG_CHROME_MARKERS, false, GhostText::Draft)
        .map_err(|seen| seen.why)
}

/// Whether Claude's busy marker
/// ([`crate::terminal::account_migration::BUSY_MARKER`], `esc to interrupt`) is
/// painted anywhere on `screen`. Claude Code 2.1.306 paints it on the BOTTOM
/// status line of a running turn (`⏵⏵ bypass permissions on … · esc to
/// interrupt`), not on the spinner line, so the whole grid is scanned.
pub fn shows_busy_marker(screen: &ScreenText) -> bool {
    super::output_scan::normalize(&screen.lines.join("\n"))
        .contains(super::account_migration::BUSY_MARKER)
}

/// Why the input box may not be typed into now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotReady {
    pub because: InTheWay,
    /// What was seen, for a log line or a refusal.
    pub why: String,
}

/// What stands in the way of typing into the input box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InTheWay {
    /// The cursor is in no input box, or a choice or a dialog's key hints show:
    /// the tab waits for a person.
    Dialog,
    /// The input box holds text nobody has sent.
    UnsentText,
    /// The screen shows a running turn.
    RunningTurn,
}

impl NotReady {
    fn new(because: InTheWay, why: impl Into<String>) -> Self {
        Self {
            because,
            why: why.into(),
        }
    }
}

/// How [`prompt_ready_with`] reads an input line painted wholly DIM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GhostText {
    /// As empty — Claude Code's prompt suggestion. The `/exit` and nudge arms.
    Empty,
    /// As text that is not the placeholder: refused.
    Draft,
}

/// The shared screen check behind [`exit_prompt_ready`],
/// [`input_prompt_ready`], [`busy_prompt_accepts_input`],
/// [`exit_input_area_clear`] and [`idle_session_prompt`].
///
/// `require_idle` adds the shared turn-complete predicate
/// ([`snapshot_looks_idle`]). It is `false` for the busy arm, which checks the
/// opposite (the busy marker) itself, for the wind-down veto, which types
/// nothing, and for a finished tab's close; those two take "is it working?"
/// from Claude Code's record. Every other check — the cursor-row `❯`, an empty
/// input line, no numbered choice, no dialog text — applies to all of them.
fn prompt_ready_with(
    screen: &ScreenText,
    dialog_markers: &[&str],
    require_idle: bool,
    ghost_text: GhostText,
) -> Result<(), NotReady> {
    let Some(line) = prompt_line(screen) else {
        return Err(NotReady::new(
            InTheWay::Dialog,
            "no `❯` input prompt on the cursor row",
        ));
    };
    if require_idle && !snapshot_looks_idle(&screen.lines, screen.cursor_row) {
        return Err(NotReady::new(
            InTheWay::RunningTurn,
            "the screen does not look idle",
        ));
    }
    // The idle predicate reads row by row; the busy arm reads the whole grid
    // normalized, so a marker wrapped across two rows (or painted with a
    // non-breaking space) is seen by the busy arm only. Refusing it here too
    // keeps the two arms disjoint by construction, not by hope.
    if require_idle && shows_busy_marker(screen) {
        return Err(NotReady::new(
            InTheWay::RunningTurn,
            format!(
                "the busy marker (`{}`) is on screen — a busy turn",
                super::account_migration::BUSY_MARKER
            ),
        ));
    }
    if is_numbered_option(&line.input) {
        return Err(NotReady::new(
            InTheWay::Dialog,
            "a numbered choice is selected — a dialog, not the input prompt",
        ));
    }
    let start = input_start(&line);
    if usize::from(screen.cursor_col) != start {
        return Err(NotReady::new(
            InTheWay::UnsentText,
            format!(
                "the input line holds unsent text (cursor at column {}, input starts at column \
                 {start})",
                screen.cursor_col
            ),
        ));
    }
    // Empty, the placeholder, or — for the `/exit` and nudge arms — ghost text
    // painted wholly DIM (a prompt suggestion): nothing the operator typed. A
    // typed draft is painted normal, so even with the cursor at the input
    // start it is refused here.
    let ghost_is_empty = ghost_text == GhostText::Empty && line.input_dim_only;
    if is_unsent_draft(&line.input) && !ghost_is_empty {
        return Err(NotReady::new(
            InTheWay::UnsentText,
            "the input line holds text that is not the empty-prompt placeholder",
        ));
    }

    // TWO scan regions, because the two signals do not have the same
    // false-positive profile.
    //
    // `marker_first` — always at least DIALOG_SCAN_ROWS above the cursor, and
    // the input box's top edge too when that sits higher. Taking the box edge
    // ALONE was the bug: the edge is found within two rows of the cursor,
    // which is the normal input-box rendering, so the scan began one or two
    // rows above the cursor and everything above it — dialog included — went
    // unscanned. That made the guard's reach a property of a two-row layout
    // heuristic rather than of the dialog markers, so a TUI layout change
    // could silently delete the check.
    //
    // `option_first` — the box region only. A numbered line ABOVE the box is
    // ordinary transcript ("1. First, run the tests" in an agent's own
    // output), so scanning for numbered options up there would refuse constantly.
    // The DIALOG_MARKERS phrases do not have that problem: they are specific
    // enough to mean a dialog wherever they appear near the cursor.
    //
    // Erring toward refusing is correct here either way: a false positive is a
    // `Refused`, which leaves the pane untouched, while a false negative types
    // `\r` into a live agent's terminal.
    let cursor_row = usize::from(screen.cursor_row);
    let box_edge = (cursor_row.saturating_sub(2)..cursor_row)
        .rev()
        .find(|&r| screen.lines.get(r).is_some_and(|l| is_box_edge(l)));
    let option_first = box_edge.unwrap_or_else(|| cursor_row.saturating_sub(DIALOG_SCAN_ROWS));
    let marker_first = option_first.min(cursor_row.saturating_sub(DIALOG_SCAN_ROWS));
    for (r, text) in screen.lines.iter().enumerate().skip(marker_first) {
        if r == cursor_row {
            continue;
        }
        if r >= option_first && is_numbered_option(text) {
            return Err(NotReady::new(
                InTheWay::Dialog,
                format!("a numbered choice is showing on row {r} — a dialog"),
            ));
        }
        let lower = text.to_lowercase();
        if let Some(marker) = dialog_markers.iter().find(|m| lower.contains(*m)) {
            return Err(NotReady::new(
                InTheWay::Dialog,
                format!("dialog marker `{marker}` on row {r}"),
            ));
        }
    }
    Ok(())
}

/// Has typed `/exit` echoed? The input line reads exactly `/exit` and the
/// cursor sits right after it.
pub fn exit_echoed(screen: &ScreenText) -> bool {
    let Some(line) = prompt_line(screen) else {
        return false;
    };
    let typed = std::str::from_utf8(EXIT_TEXT).unwrap_or_default();
    line.input == typed && usize::from(screen.cursor_col) == input_start(&line) + typed.len()
}

/// Does the input line hold ONLY (a prefix of) the `/exit` we just wrote?
///
/// This gates the Ctrl-U recovery. Ctrl-U clears the WHOLE input line, not
/// just our bytes, so firing it blindly when the echo failed to arrive can
/// destroy something the operator typed into the pane during the echo window —
/// the pane is live, and that window is whole seconds long.
///
/// `true` only when what is on the line is a prefix of `/exit` (our own text,
/// possibly partially rendered). Anything else — the operator's own draft, or
/// our text with theirs appended — is NOT ours to clear, and the caller leaves
/// the line alone and says so instead. An empty line has nothing to clear, so
/// it is false too: the recovery is pointless there.
pub fn input_is_only_our_exit_text(screen: &ScreenText) -> bool {
    let Some(line) = prompt_line(screen) else {
        return false;
    };
    let typed = std::str::from_utf8(EXIT_TEXT).unwrap_or_default();
    !line.input.is_empty() && typed.starts_with(line.input.as_str())
}

// ---------------------------------------------------------------------------
// Process probe
// ---------------------------------------------------------------------------

/// A process as the probe identifies it: pid plus start time, so a reused pid
/// is not mistaken for the original. `started_at` is epoch seconds, `0` when
/// the platform could not resolve it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct ProcIdentity {
    pub pid: u32,
    pub started_at: i64,
}

/// One readable look at the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneProcesses {
    /// `claude` processes in the pane's subtree, top-level first.
    pub subtree_claude: Vec<ProcIdentity>,
    /// Child processes of the top-level `claude` that COUNT against the close
    /// (0 when there is none): every direct child except those in
    /// [`Self::exempted_children`].
    pub top_level_children: usize,
    /// Direct children of the top-level `claude` an exemption admitted, sorted.
    /// Empty unless the probe was given [`ChildExemptions`].
    pub exempted_children: Vec<u32>,
    /// Of the identities asked about, those alive ANYWHERE in the table.
    pub tracked_alive: Vec<ProcIdentity>,
    /// The pane's root process itself, read from the SAME snapshot.
    pub root: PaneRoot,
    /// Whether the pane's session is idle. `None` unless the probe was asked
    /// ([`ChildExemption::OfAnIdleSession`]) and the pane holds a `claude`.
    pub session: Option<SessionReading>,
}

/// Whether the session in a pane is idle, read when a probe asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionReading {
    /// No turn is running, no command of it runs in the background, and it is
    /// not waiting for an answer.
    Idle,
    /// Its transcript says so, because its status record could not be read. A
    /// turn that began since would not be seen, so the screen has a say too.
    IdleByItsTranscript,
    /// It is not idle, or nothing shows that it is. Says what was read.
    NotIdle(String),
}

impl SessionReading {
    fn is_idle(&self) -> bool {
        !matches!(self, SessionReading::NotIdle(_))
    }
}

/// The pane's root process (the PTY child) as one snapshot shows it.
///
/// This is what tells a bare idle shell from a pane with work in it: a shell
/// pane's root is the shell, and the shell has no descendant at all while it
/// sits at its prompt. Whether `image` is a shell is the caller's question
/// (`terminal_probe_claude` answers it against the runner's shell list); the
/// probe only reports what the table holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaneRoot {
    /// The root's image name as the table records it (`bash`, `pwsh.exe`, …);
    /// `None` when the root pid is not in the table.
    pub image: Option<String>,
    /// How many processes descend from the root, at any depth.
    pub descendants: usize,
}

/// The pane's root process in `snapshot`. PURE.
pub fn pane_root_in(root_pid: u32, snapshot: &ProcessSnapshot) -> PaneRoot {
    PaneRoot {
        image: snapshot.names.get(&root_pid).cloned(),
        descendants: crate::process_capture::process_tree::descendant_count(root_pid, snapshot),
    }
}

/// What a probe saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeProbe {
    Readable(PaneProcesses),
    /// The table could not be read; says nothing either way.
    Unreadable(String),
}

/// Is `id` alive anywhere in `snapshot`? A pid absent from the table is not.
/// A present pid whose start time differs from the recorded one is a reuse and
/// is not. When either start time is unknown the process cannot be ruled out,
/// so it counts as alive.
pub fn alive_in(snapshot: &ProcessSnapshot, id: ProcIdentity) -> bool {
    let present =
        snapshot.creation_times.contains_key(&id.pid) || snapshot.names.contains_key(&id.pid);
    if !present {
        return false;
    }
    let now_start = snapshot.creation_times.get(&id.pid).copied().unwrap_or(0);
    id.started_at <= 0 || now_start <= 0 || now_start == id.started_at
}

// ---------------------------------------------------------------------------
// The registry witness
// ---------------------------------------------------------------------------

/// How long one registry read may take before the witness reads UNKNOWN. The
/// read lists each account's `sessions/` dir and opens only the records of the
/// pids asked about. Its duration has not been measured; the budget matches
/// restart-readiness's record read (`RECORD_READ_TIMEOUT`, 3 s), which does
/// the same work.
pub const REGISTRY_READ_TIMEOUT: Duration = Duration::from_secs(3);

/// At most this many registry reads run at once. A read that overran
/// [`REGISTRY_READ_TIMEOUT`] is abandoned but cannot be cancelled — it holds a
/// blocking-pool thread until the filesystem answers — and a graceful exit
/// probes every [`POLL_INTERVAL`] for up to a minute, so on a hung filesystem
/// an uncapped probe would leak a thread on every poll. Past the cap a probe
/// reads UNKNOWN instead. The cap is generous because concurrent probes are
/// ordinary (the steward, the message poller and a wind-down can all probe at
/// once).
pub const MAX_REGISTRY_READS_IN_FLIGHT: usize = 16;

static REGISTRY_READS_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Which `sessions/` dirs the probe has reported unlistable.
static UNLISTABLE_SESSIONS_LOG: claude_activity::UnlistableLog = claude_activity::UnlistableLog::new(
    "graceful-exit probe",
    "a pane process whose image could be a JS-runtime Claude Code (node, nodejs, bun) and whose \
     record is not found elsewhere reads UNKNOWN until it is listable, in every pane on this box",
);

/// Claude Code's own session registry, read for one look at the process
/// table: the probe's SECOND witness that a pid is a live `claude` (plan
/// `2026-10-28-one-session-lifecycle-authority`, Phase 15 / R0c-2).
///
/// The first witness is the image name, and it cannot see an npm-installed
/// Claude Code, which runs as `node … cli.js`: `is_claude_image` reads that
/// `absent` (runner#2398's own recorded limit). Every consumer of the probe
/// therefore read such a pane as a bare shell — `NoLiveClaude`, which the
/// relay's end and the remote-create reaper answer with an ordinary
/// kill-close. Claude Code writes `<CLAUDE_CONFIG_DIR>/sessions/<pid>.json`
/// whatever binary it runs as, so a pid such a record names counts as a live
/// `claude` too, WHATEVER its image. The records are read through
/// [`claude_activity::read_records`] over the runner's known config dirs
/// ([`crate::terminal::transcript::find_claude_config_dirs`]), plus the
/// default config home (`<home>/.claude`) when it holds a `sessions/` dir, plus the own
/// `CLAUDE_CONFIG_DIR` of each candidate whose image could be a JS runtime
/// ([`crate::process_capture::process_tree::config_dir_of_pid`]).
///
/// What each reading of a pid's record makes of the pid:
///
/// | reading | the pid |
/// |---|---|
/// | `Parsed`, `Ambiguous` | a live `claude`, whatever its image: a record names it as the SAME process |
/// | `PidReused` (every dir listed) | judged by its image: `procStart` disagrees with the kernel, or `startedAt` predates the process — an earlier holder's record |
/// | `Missing` | judged by its image (see the residual below) |
/// | `LateStamp`, `Unparseable` | UNDECIDED: either may be the live process's own record |
/// | `Unlisted` (no record of THIS process — none, or only an earlier holder's — in any dir that listed, and some dir did not) | UNDECIDED |
/// | the read failed or overran its budget | UNDECIDED, for every pid |
///
/// A record OF THE LIVE PROCESS found in a dir that DID list still decides
/// while another dir cannot be listed; a pid with none there — no record, or
/// only an earlier holder's — is `Unlisted`. An UNDECIDED pid makes the probe
/// `Unreadable` only when
/// its image could BE a JS-runtime Claude Code — `node`, `nodejs`, `bun`, or
/// an image the snapshot could not read
/// ([`crate::process_capture::process_tree::may_be_js_runtime_claude`]) — and
/// no image-proven `claude` is its ancestor in the pane: under a native
/// `claude` (an `npx` MCP server, `npm test` from its Bash tool) the pane is
/// live either way, and any descendant already counts as that `claude`'s
/// child. Every other undecided pid is judged by its image, so a shell running
/// a native `claude` stays readable. What an unlistable dir still blinds:
/// every `node`/`bun` process outside a native `claude`, with no record in a
/// listed dir, in EVERY pane on the box while it lasts — box-wide for
/// npm-installed sessions whose record sits in that dir. It is logged once
/// each time a dir turns unlistable and once when it lists again.
///
/// "The same process" is `read_records`' own start-time check: `procStart`
/// against the kernel's start time on Linux, else `startedAt` against the
/// creation time the snapshot gives the pid. A record neither check can reach
/// is accepted on its pid. That errs toward `live`: every consumer that
/// closes, reaps or replaces a pane does so only on `absent`, and the two that
/// WRITE on `live` (a graceful exit holding an authority, the message poller)
/// each check the screen for Claude Code's own prompt between the probe and
/// the write.
///
/// **Residual `absent`.** A record under a config dir the runner never found
/// reads `Missing`. Discovery keeps only a home with a `projects/` dir, and on
/// Linux finds a `~/.claude-*` home only through the account roster (the
/// directory scan is `C:/claude/.claude-*`). The two extra dirs narrow that:
/// the default config home covers a first session there before it has a
/// `projects/` dir, and on Linux a candidate's own `CLAUDE_CONFIG_DIR` covers
/// any home it names. A `node` claude whose record sits under a home that is
/// neither — off Linux, under an undiscovered non-default home, or with an
/// environment the runner cannot read — still reads `absent`.
///
/// Opaque on purpose, and only [`PaneLook`] hands one out: the probe itself
/// ([`probe_from_snapshot`]) and the read ([`read_registry_witness`]) are
/// private to this module. So the only witness that names nothing comes from a
/// real read, and no caller can hand the probe an empty-but-"complete"
/// registry and quietly restore npm-reads-`absent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryWitness(Witness);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Witness {
    /// The registry was read.
    Read {
        /// Pids a record names as the same live process.
        named: BTreeSet<u32>,
        /// Pids whose record is UNDECIDED, and why.
        undecided: BTreeMap<u32, String>,
        /// The `sessions/` dirs that could not be listed, when any; every pid
        /// with no record in a listed dir is then in `undecided`.
        unlistable: Option<String>,
    },
    /// The registry could not be read at all: the read failed or overran its
    /// budget.
    Unreadable(String),
}

/// What the registry says about one pid.
enum RegistryAnswer {
    /// A record names it as the same live process.
    Named,
    /// No record names it (or only an earlier holder's does).
    NotNamed,
    /// The registry cannot say, and why.
    Undecided(String),
}

impl Default for RegistryWitness {
    /// No read taken is UNKNOWN — never "the registry named nothing".
    fn default() -> Self {
        Self::unreadable("Claude Code's session registry was not read")
    }
}

impl RegistryWitness {
    /// A registry that could not be read — the safe direction, so anyone may
    /// build one.
    pub fn unreadable(why: impl Into<String>) -> Self {
        Self(Witness::Unreadable(why.into()))
    }

    /// Why the registry could not answer in full — a `sessions/` dir that
    /// could not be listed, or a read that failed — or `None` when it could.
    pub fn incomplete_reason(&self) -> Option<&str> {
        match &self.0 {
            Witness::Unreadable(why) => Some(why.as_str()),
            Witness::Read { unlistable, .. } => unlistable.as_deref(),
        }
    }

    /// A look whose subtrees hold only `claude` images leaves the registry
    /// nothing to decide. Private: see the type's docs.
    fn nothing_to_decide() -> Self {
        Self(Witness::Read {
            named: BTreeSet::new(),
            undecided: BTreeMap::new(),
            unlistable: None,
        })
    }

    /// A complete read that named exactly `pids`. Test builds only.
    #[cfg(test)]
    pub(crate) fn naming(pids: &[u32]) -> Self {
        Self(Witness::Read {
            named: pids.iter().copied().collect(),
            undecided: BTreeMap::new(),
            unlistable: None,
        })
    }

    /// What the registry says about `pid`.
    fn answer_for(&self, pid: u32) -> RegistryAnswer {
        match &self.0 {
            Witness::Read {
                named, undecided, ..
            } => {
                if named.contains(&pid) {
                    RegistryAnswer::Named
                } else if let Some(why) = undecided.get(&pid) {
                    RegistryAnswer::Undecided(format!(
                        "pid {pid}'s Claude Code session record {why}, so whether that \
                         process is a JS-runtime `claude` is unknown"
                    ))
                } else {
                    RegistryAnswer::NotNamed
                }
            }
            Witness::Unreadable(why) => RegistryAnswer::Undecided(format!(
                "{why}, so whether pid {pid} in the pane is a JS-runtime `claude` is unknown"
            )),
        }
    }
}

/// The pids of `roots`' subtrees that the image does not already prove a
/// `claude`, and that no image-proven `claude` is an ancestor of — every one
/// the registry may name and the verdict can turn on — each with the start
/// time the snapshot gives it, for the record's identity check.
///
/// A descendant of a native `claude` is left out BEFORE any read: every
/// subtree reading judges such a pid by its image
/// ([`under_native_claude`]), so its record can never change a verdict. A
/// look rooted at the runner would otherwise read the environment of every
/// `npx` MCP server under every native `claude` on every pass.
///
/// **Decided trade-off (plan 2026-11-05 review round 2):** an npm-installed
/// `claude` NESTED under a native `claude` is therefore never named, and is
/// not counted as a live process of its own. Its native ancestor is, and it
/// still blocks a restart unless its session is `finished` (a nested process
/// is never discounted, but here it is simply not seen); the skip is kept so
/// that no `npx` server under any native `claude` costs an environ read. The
/// census BOUNDARY (`mcp::restart_readiness::BOUNDARY`) says the same.
fn registry_candidates(roots: &[u32], snapshot: &ProcessSnapshot) -> Vec<LivePid> {
    let parents = parent_index(snapshot);
    let read_roots: BTreeSet<u32> = roots.iter().copied().collect();
    let mut seen = BTreeSet::new();
    roots
        .iter()
        .flat_map(|&root| {
            let subtree = inclusive_subtree_pids(root, snapshot);
            let native = under_native_claude(root, &subtree, snapshot, &parents, &read_roots);
            subtree.into_iter().filter(move |pid| !native.contains(pid))
        })
        .filter(|&pid| !is_countable_claude(pid, snapshot) && seen.insert(pid))
        .map(|pid| LivePid {
            pid,
            process_started_ms: snapshot
                .creation_times
                .get(&pid)
                .copied()
                .filter(|&secs| secs > 0)
                .map(|secs| secs * 1000),
        })
        .collect()
}

/// The candidates whose image could be a JS-runtime Claude Code — the only
/// ones whose own `CLAUDE_CONFIG_DIR` is worth reading. A graceful exit probes
/// every half second, and a shell or a compiler is never the record's writer,
/// so reading every subtree pid's environment would be pure cost.
fn js_runtime_pids(candidates: &[LivePid], snapshot: &ProcessSnapshot) -> Vec<u32> {
    candidates
        .iter()
        .map(|candidate| candidate.pid)
        .filter(|&pid| may_be_js_runtime_claude(pid, snapshot))
        .collect()
}

/// The config dirs to read the registry from: the discovered ones, then each
/// of `pids`' own `CLAUDE_CONFIG_DIR` as `pid_config_dir` reports it, first
/// seen first and without repeats.
fn with_pid_config_dirs(
    discovered: Vec<PathBuf>,
    pids: &[u32],
    pid_config_dir: impl Fn(u32) -> Option<String>,
) -> Vec<PathBuf> {
    let mut dirs = discovered;
    for &pid in pids {
        if let Some(dir) = pid_config_dir(pid).map(PathBuf::from) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// `dirs` plus the DEFAULT Claude config home (`<home>/.claude`) when it holds
/// a `sessions/` dir and is not already listed. Discovery keeps only a home
/// with a `projects/` dir, so the default home's FIRST session — whose
/// `projects/` may not exist yet, and which carries no `CLAUDE_CONFIG_DIR` to
/// name it — would otherwise be read nowhere. Blocking file I/O (one
/// `is_dir`).
fn with_default_home(mut dirs: Vec<PathBuf>, default_home: Option<PathBuf>) -> Vec<PathBuf> {
    if let Some(default_home) = default_home {
        if !dirs.contains(&default_home) && default_home.join("sessions").is_dir() {
            dirs.push(default_home);
        }
    }
    dirs
}

/// The default Claude config home, through the runner's one resolver for it
/// (`commands::terminal::claude_default_config_home`, whose read of the user's
/// home has a row in `ambient`'s `USER_GLOBAL_DIRS_ALLOWLIST`).
fn default_config_home() -> Option<PathBuf> {
    crate::commands::terminal::claude_default_config_home().map(PathBuf::from)
}

/// Read the witness for `candidates` from `config_dirs`. Blocking file I/O.
fn registry_witness_from(
    config_dirs: &[PathBuf],
    candidates: &[LivePid],
    proc_start: &dyn Fn(u32) -> Option<String>,
) -> RegistryWitness {
    let readings =
        claude_activity::read_records(config_dirs, candidates, proc_start, RecordDepth::Identity);
    UNLISTABLE_SESSIONS_LOG.observe(config_dirs, &readings.unlistable);
    // NO early return on an unlistable dir: a record of the live process found
    // in a dir that DID list is still a positive witness, and `read_records`
    // has already turned every would-be `Missing` or `PidReused` into
    // `Unlisted`, which lands in `undecided`.
    let unlistable = (!readings.unlistable.is_empty()).then(|| {
        let dirs: Vec<String> = readings
            .unlistable
            .iter()
            .map(ToString::to_string)
            .collect();
        format!(
            "Claude Code's session registry could not be listed in full ({})",
            dirs.join("; ")
        )
    });
    let mut named = BTreeSet::new();
    let mut undecided = BTreeMap::new();
    for (pid, reading) in readings.by_pid {
        // Exhaustive on purpose: a new reading must be placed in the table on
        // `RegistryWitness`, not fall through to "not a claude".
        match reading {
            RecordReading::Parsed(_) | RecordReading::Ambiguous => {
                named.insert(pid);
            }
            RecordReading::Unparseable => {
                undecided.insert(pid, "could not be read or parsed".to_string());
            }
            RecordReading::LateStamp => {
                undecided.insert(
                    pid,
                    "is stamped later than its process's start allows".to_string(),
                );
            }
            RecordReading::Unlisted => {
                undecided.insert(
                    pid,
                    "is missing from every dir that listed (none there, or only an earlier \
                     holder's), and may sit in a sessions dir that could not be listed"
                        .to_string(),
                );
            }
            RecordReading::Missing | RecordReading::PidReused => {}
        }
    }
    RegistryWitness(Witness::Read {
        named,
        undecided,
        unlistable,
    })
}

/// The registry witness for `roots`' subtrees in `snapshot`, over the runner's
/// known config dirs plus the extra ones [`RegistryWitness`] names: off the
/// async executor, bounded by [`REGISTRY_READ_TIMEOUT`] and
/// [`MAX_REGISTRY_READS_IN_FLIGHT`]. A look whose subtrees hold only `claude`
/// images needs no read and takes none. Private: [`PaneLook::take`] is the
/// door. A thin wrapper naming production's sources for
/// [`read_registry_witness_over`].
async fn read_registry_witness(roots: &[u32], snapshot: &ProcessSnapshot) -> RegistryWitness {
    read_registry_witness_over(
        roots,
        snapshot,
        crate::terminal::transcript::find_claude_config_dirs,
        default_config_home,
        crate::process_capture::process_tree::config_dir_of_pid,
        claude_activity::proc_start_ticks,
    )
    .await
}

/// [`read_registry_witness`] with where it looks injected: the discovered
/// config dirs, the default config home (read when it holds a `sessions/`
/// dir) and a pid's own `CLAUDE_CONFIG_DIR` (asked only of the candidates
/// whose image could be a JS runtime).
async fn read_registry_witness_over<F, H, E>(
    roots: &[u32],
    snapshot: &ProcessSnapshot,
    discovered: F,
    default_home: H,
    pid_config_dir: E,
    proc_start: fn(u32) -> Option<String>,
) -> RegistryWitness
where
    F: FnOnce() -> Vec<PathBuf> + Send + 'static,
    H: FnOnce() -> Option<PathBuf> + Send + 'static,
    E: Fn(u32) -> Option<String> + Send + 'static,
{
    read_registry_witness_with(
        roots,
        snapshot,
        move |js_runtime_pids: &[u32]| {
            with_pid_config_dirs(
                with_default_home(discovered(), default_home()),
                js_runtime_pids,
                pid_config_dir,
            )
        },
        proc_start,
        REGISTRY_READ_TIMEOUT,
        &REGISTRY_READS_IN_FLIGHT,
    )
    .await
}

/// [`read_registry_witness`] with every input injected. `config_dirs` is
/// handed the candidates whose image could be a JS runtime, and is resolved
/// INSIDE the blocking read, because finding the dirs reads the filesystem
/// too.
async fn read_registry_witness_with<D>(
    roots: &[u32],
    snapshot: &ProcessSnapshot,
    config_dirs: D,
    proc_start: fn(u32) -> Option<String>,
    timeout: Duration,
    in_flight: &'static AtomicUsize,
) -> RegistryWitness
where
    D: FnOnce(&[u32]) -> Vec<PathBuf> + Send + 'static,
{
    let candidates = registry_candidates(roots, snapshot);
    if candidates.is_empty() {
        return RegistryWitness::nothing_to_decide();
    }
    let js_runtime = js_runtime_pids(&candidates, snapshot);
    let Some(slot) = InFlightRead::claim(in_flight) else {
        return RegistryWitness::unreadable(format!(
            "{MAX_REGISTRY_READS_IN_FLIGHT} earlier Claude Code session-registry reads are still \
             in flight"
        ));
    };
    let read = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        // Released when the read ENDS (or unwinds), not when the caller stops
        // waiting for it.
        let _slot = slot;
        registry_witness_from(
            &config_dirs(js_runtime.as_slice()),
            &candidates,
            &proc_start,
        )
    });
    match tokio::time::timeout(timeout, read).await {
        Ok(Ok(witness)) => witness,
        Ok(Err(e)) => RegistryWitness::unreadable(format!(
            "the Claude Code session-registry read failed ({e})"
        )),
        Err(_) => RegistryWitness::unreadable(format!(
            "the Claude Code session-registry read exceeded {timeout:?}"
        )),
    }
}

/// One of [`MAX_REGISTRY_READS_IN_FLIGHT`] read slots, given back on drop.
/// `pub(crate)` so another bounded blocking read (the message poller's
/// transcript read) caps itself the same way, over its own counter.
pub(crate) struct InFlightRead(&'static AtomicUsize);

impl InFlightRead {
    /// A slot of `counter`, or `None` when [`MAX_REGISTRY_READS_IN_FLIGHT`]
    /// reads on it are still running (a read that overran its budget keeps
    /// its slot until it really ends).
    pub(crate) fn claim(counter: &'static AtomicUsize) -> Option<Self> {
        counter
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_REGISTRY_READS_IN_FLIGHT).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(counter))
    }
}

impl Drop for InFlightRead {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

// ---------------------------------------------------------------------------
// One pid's raw registry status
// ---------------------------------------------------------------------------

/// The raw `status` Claude Code wrote in `claude`'s OWN session record
/// (`<CLAUDE_CONFIG_DIR>/sessions/<pid>.json`) — `idle`, `waiting`, `busy`,
/// `shell`, or whatever a later Claude Code writes — read through the same
/// [`claude_activity::read_records`] the [`RegistryWitness`] uses
/// ([`RecordDepth::Identity`]), over the same dirs: the discovered config
/// dirs, the default config home, and the pid's own `CLAUDE_CONFIG_DIR`.
/// Off the async executor, bounded by [`REGISTRY_READ_TIMEOUT`] and
/// [`MAX_REGISTRY_READS_IN_FLIGHT`], exactly like the witness.
///
/// The status is handed back RAW on purpose. [`claude_activity::classify_from_record`]
/// folds `waiting` into `Idle`, and the witness keeps only "is this a live
/// `claude`", so neither can say "the record reads exactly `idle`", which is
/// what the message poller's paste gate admits on (plan
/// `2026-10-28-one-session-lifecycle-authority`, Phase 81).
///
/// The record's `sessionId` comes back beside the status: a `/clear` or a
/// `/resume` moves a live process to another session, so a caller that reads
/// that session's transcript keys it on this, not on an older binding.
///
/// `Err` names why there is no status: any reading but `Parsed` (no record,
/// an unlisted dir, a reused pid, an unparseable or late-stamped record, two
/// records disagreeing), a read that failed, overran its budget, or found the
/// in-flight cap full. Every one of those is UNKNOWN, never a status.
pub(crate) async fn registry_status_for(claude: ProcIdentity) -> Result<RegistryRecord, String> {
    registry_status_with(
        claude,
        move |pid: u32| {
            with_pid_config_dirs(
                with_default_home(
                    crate::terminal::transcript::find_claude_config_dirs(),
                    default_config_home(),
                ),
                &[pid],
                crate::process_capture::process_tree::config_dir_of_pid,
            )
        },
        claude_activity::proc_start_ticks,
        REGISTRY_READ_TIMEOUT,
        &REGISTRY_READS_IN_FLIGHT,
    )
    .await
}

/// [`registry_status_for`] with every input injected. `config_dirs` is
/// resolved INSIDE the blocking read, because finding the dirs reads the
/// filesystem too.
async fn registry_status_with<D>(
    claude: ProcIdentity,
    config_dirs: D,
    proc_start: fn(u32) -> Option<String>,
    timeout: Duration,
    in_flight: &'static AtomicUsize,
) -> Result<RegistryRecord, String>
where
    D: FnOnce(u32) -> Vec<PathBuf> + Send + 'static,
{
    let Some(slot) = InFlightRead::claim(in_flight) else {
        return Err(format!(
            "{MAX_REGISTRY_READS_IN_FLIGHT} earlier Claude Code session-registry reads are still \
             in flight"
        ));
    };
    let live = LivePid {
        pid: claude.pid,
        process_started_ms: (claude.started_at > 0).then(|| claude.started_at * 1000),
    };
    let read = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        let _slot = slot;
        let dirs = config_dirs(live.pid);
        let readings =
            claude_activity::read_records(&dirs, &[live], &proc_start, RecordDepth::Identity);
        UNLISTABLE_SESSIONS_LOG.observe(&dirs, &readings.unlistable);
        status_from_reading(live.pid, readings.by_pid.get(&live.pid))
    });
    match tokio::time::timeout(timeout, read).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => Err(format!(
            "the Claude Code session-registry read failed ({e})"
        )),
        Err(_) => Err(format!(
            "the Claude Code session-registry read exceeded {timeout:?}"
        )),
    }
}

/// Each of `claudes`' OWN session record, in one read: what
/// [`registry_status_for`] reads for one process, for all the panes of one
/// look, over the same dirs and under the same bounds.
///
/// A record that does not parse is read once more after [`TORN_RECORD_PAUSE`]:
/// Claude Code rewrites the file in place whenever the status changes, so one
/// in some sixty is caught half written at any moment.
///
/// `Err` when the read as a whole produced nothing (it failed, overran its
/// budget, or found no free slot). A single process without a usable record is
/// a reading, not an `Err`.
async fn session_records_of(
    claudes: Vec<ProcIdentity>,
) -> Result<HashMap<u32, RecordReading>, String> {
    session_records_with(
        claudes,
        |pids: &[u32]| {
            with_pid_config_dirs(
                with_default_home(
                    crate::terminal::transcript::find_claude_config_dirs(),
                    default_config_home(),
                ),
                pids,
                crate::process_capture::process_tree::config_dir_of_pid,
            )
        },
        claude_activity::proc_start_ticks,
        REGISTRY_READ_TIMEOUT,
        &REGISTRY_READS_IN_FLIGHT,
    )
    .await
}

/// How long a half-written session record is given before it is read again.
const TORN_RECORD_PAUSE: Duration = Duration::from_millis(100);

/// [`session_records_of`] with every input injected. `config_dirs` is resolved
/// INSIDE the blocking read, because finding the dirs reads the filesystem too.
async fn session_records_with<D>(
    claudes: Vec<ProcIdentity>,
    config_dirs: D,
    proc_start: fn(u32) -> Option<String>,
    timeout: Duration,
    in_flight: &'static AtomicUsize,
) -> Result<HashMap<u32, RecordReading>, String>
where
    D: FnOnce(&[u32]) -> Vec<PathBuf> + Send + 'static,
{
    if claudes.is_empty() {
        return Ok(HashMap::new());
    }
    let Some(slot) = InFlightRead::claim(in_flight) else {
        return Err(format!(
            "{MAX_REGISTRY_READS_IN_FLIGHT} earlier Claude Code session-registry reads are still \
             in flight"
        ));
    };
    let live: Vec<LivePid> = claudes
        .iter()
        .map(|claude| LivePid {
            pid: claude.pid,
            process_started_ms: (claude.started_at > 0).then(|| claude.started_at * 1000),
        })
        .collect();
    let read = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        let _slot = slot;
        let pids: Vec<u32> = live.iter().map(|live| live.pid).collect();
        let dirs = config_dirs(&pids);
        let read = |live: &[LivePid]| {
            claude_activity::read_records(&dirs, live, &proc_start, RecordDepth::Identity)
        };
        let mut readings = read(&live);
        UNLISTABLE_SESSIONS_LOG.observe(&dirs, &readings.unlistable);
        let torn: Vec<LivePid> = live
            .iter()
            .copied()
            .filter(|live| readings.by_pid.get(&live.pid) == Some(&RecordReading::Unparseable))
            .collect();
        if !torn.is_empty() {
            std::thread::sleep(TORN_RECORD_PAUSE);
            readings.by_pid.extend(read(&torn).by_pid);
        }
        readings.by_pid
    });
    match tokio::time::timeout(timeout, read).await {
        Ok(Ok(records)) => Ok(records),
        Ok(Err(e)) => Err(format!(
            "the Claude Code session-registry read failed ({e})"
        )),
        Err(_) => Err(format!(
            "the Claude Code session-registry read exceeded {timeout:?}"
        )),
    }
}

/// What runs in one pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PaneHolds {
    Claude(PaneSession),
    /// No `claude`. `program` is the image of something else that still runs
    /// there: anything but a shell and the console it runs in.
    NoClaude {
        program: Option<String>,
    },
}

/// The `claude` processes of one pane, told apart by Claude Code's own session
/// records.
///
/// Claude Code keeps a record for every SESSION, not for every process that
/// runs its image: the search helper it starts beside a session is a `claude`
/// by its image and has no record. So in a pane, the first `claude` is the
/// tab's own, and a further one is a session of its own exactly when it has a
/// record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaneSession {
    /// The tab's own `claude`.
    pub own: ProcIdentity,
    /// What its record says, or why there is nothing to go by.
    pub record: Result<RegistryRecord, String>,
    /// Further processes that are sessions of their own, or may be: they have
    /// a record, or one that cannot be read.
    pub further: Vec<u32>,
    /// Further processes without a record: helpers of this session.
    pub helpers: Vec<u32>,
}

impl PaneSession {
    /// The status word Claude Code writes while a session does nothing and
    /// waits for its next prompt.
    pub(crate) const IDLE: &'static str = "idle";

    /// Tell the pane's `claude` processes apart by `records`: its own, and the
    /// others in it. Pure.
    fn of(
        own: ProcIdentity,
        others: &[ProcIdentity],
        records: &HashMap<u32, RecordReading>,
    ) -> Self {
        let (helpers, further) = others.iter().map(|claude| claude.pid).partition(|pid| {
            matches!(
                records.get(pid),
                Some(RecordReading::Missing | RecordReading::PidReused)
            )
        });
        Self {
            own,
            record: status_from_reading(own.pid, records.get(&own.pid)),
            further,
            helpers,
        }
    }

    /// Is the session idle? `transcript_ended`: the caller has just read its
    /// transcript, and the last turn there has ended. That decides only where
    /// the record cannot.
    fn reading(&self, transcript_ended: bool) -> SessionReading {
        match &self.record {
            Ok(record) if record.status == Self::IDLE => SessionReading::Idle,
            Ok(record) => {
                SessionReading::NotIdle(format!("its status record reads `{}`", record.status))
            }
            Err(_) if transcript_ended => SessionReading::IdleByItsTranscript,
            Err(why) => SessionReading::NotIdle(format!(
                "{why}, and its transcript does not end with an ended turn"
            )),
        }
    }
}

/// One pid's own registry record, as the paste gate reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegistryRecord {
    /// The raw `status`, unfolded.
    pub status: String,
    /// The record's `sessionId`, when it names one.
    pub session_id: Option<String>,
}

/// The raw status a reading carries, or why it carries none. Pure.
fn status_from_reading(
    pid: u32,
    reading: Option<&RecordReading>,
) -> Result<RegistryRecord, String> {
    // Exhaustive on purpose: a new reading must be placed here, not fall
    // through to a status.
    match reading {
        Some(RecordReading::Parsed(evidence)) => Ok(RegistryRecord {
            status: evidence.status.clone(),
            session_id: evidence.session_id.clone(),
        }),
        Some(RecordReading::Missing) => Err(format!("pid {pid} has no session record")),
        Some(RecordReading::Unlisted) => Err(format!(
            "pid {pid}'s session record is in no dir that listed, and a sessions dir could not \
             be listed"
        )),
        Some(RecordReading::Unparseable) => Err(format!(
            "pid {pid}'s session record could not be read or parsed"
        )),
        Some(RecordReading::Ambiguous) => Err(format!(
            "two config dirs hold a session record for pid {pid} naming different sessions"
        )),
        Some(RecordReading::PidReused) => Err(format!(
            "pid {pid}'s session record was written by an earlier holder of the pid"
        )),
        Some(RecordReading::LateStamp) => Err(format!(
            "pid {pid}'s session record is stamped later than its process's start allows"
        )),
        None => Err(format!(
            "the registry read returned no reading for pid {pid}"
        )),
    }
}

/// One look at the panes: a snapshot of the whole process table and the
/// registry witness read for the subtrees it will judge. The one public door
/// to the probe AND to every subtree liveness read in the runner (plan
/// `2026-11-05-npm-installed-claude-is-invisible-to-the-image-only-liveness-checks-outside-the-pane-probe`):
/// [`Self::probe`] for a pane, [`Self::claude_pids`] / [`Self::claude_present`]
/// / [`Self::claude_anchor`] / [`Self::claude_reading`] for a subtree. There is
/// no image-only subtree read left to call: an npm-installed Claude Code runs
/// as `node … cli.js`, and only this look's registry witness can see it.
/// [`probe_claude_under`] is the probe's one-pane form, and a caller judging
/// several panes or subtrees against one snapshot (the steward roster, the
/// census, the lifecycle poll) takes one look for all of them.
#[derive(Debug, Default, Clone)]
pub struct PaneLook {
    snapshot: ProcessSnapshot,
    registry: RegistryWitness,
    /// Every pid the registry was read for: the roots the look was taken for
    /// and their inclusive subtrees in `snapshot`. A root outside them was
    /// never asked about, so a reading of it is undecided — a registry read
    /// for OTHER subtrees says nothing about this one's `node` processes. A
    /// root INSIDE them is answered, so one look rooted at the runner answers
    /// every terminal under it.
    covered: BTreeSet<u32>,
    /// The roots the look was taken for: a native `claude` above every one
    /// of them exempts nothing ([`under_native_claude`]).
    roots: BTreeSet<u32>,
    /// Test builds only: where a scripted table's session records are, for
    /// [`Self::panes`].
    #[cfg(test)]
    scripted_records: Option<ScriptedRecords>,
}

/// Test builds only: the config dirs a scripted table's session records are
/// read from, and the kernel start-time read they are checked against.
#[cfg(test)]
#[derive(Debug, Clone)]
struct ScriptedRecords {
    config_dirs: Vec<PathBuf>,
    proc_start: fn(u32) -> Option<String>,
}

/// One subtree's live `claude` processes as a [`PaneLook`] reads them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubtreeClaudes {
    /// Every live `claude` — an image-proven one, or a pid the registry names
    /// whatever its image — root first, then breadth-first.
    pub live: Vec<u32>,
    /// Every pid whose image could be a JS-runtime Claude Code that the
    /// registry could not settle, with why: it may be a live `claude` and may
    /// not. Never a descendant of an image-proven `claude` (that pid is judged
    /// by its image, see [`RegistryWitness`]). Disjoint from `live`.
    pub undecided: Vec<(u32, String)>,
}

impl SubtreeClaudes {
    /// `live`, or `Err` with the first undecided pid's reason: a reader that
    /// needs the WHOLE set cannot use a partial one.
    pub fn decided(self) -> Result<Vec<u32>, String> {
        match self.undecided.into_iter().next() {
            Some((_, why)) => Err(why),
            None => Ok(self.live),
        }
    }
}

impl PaneLook {
    /// Snapshot the whole process table, then read the registry for the
    /// subtrees of `roots`. The table may be the shared provider's memo (at
    /// most `process_table::MEMO_TTL` old): for a caller that closes, reaps
    /// or admits nothing on what is absent from it. One that does reads
    /// [`Self::take_fresh`].
    pub async fn take(roots: &[u32]) -> Self {
        let snapshot = crate::process_capture::process_tree::snapshot_process_table_public().await;
        Self::read_for(roots, snapshot).await
    }

    /// [`Self::take`] over a table whose read began after this call, never
    /// the memo — for a caller that closes, kills, reaps or admits because a
    /// `claude` is ABSENT, and for the graceful exit's wait, whose two
    /// consecutive "gone" probes must be two observations.
    pub async fn take_fresh(roots: &[u32]) -> Self {
        let snapshot = crate::process_capture::process_tree::snapshot_process_table_fresh().await;
        Self::read_for(roots, snapshot).await
    }

    /// The registry read for `roots` against `snapshot`, as one look.
    async fn read_for(roots: &[u32], snapshot: ProcessSnapshot) -> Self {
        let registry = read_registry_witness(roots, &snapshot).await;
        Self::assemble(roots, snapshot, registry)
    }

    /// A look over `snapshot` and `registry`, covering `roots`' subtrees.
    fn assemble(roots: &[u32], snapshot: ProcessSnapshot, registry: RegistryWitness) -> Self {
        let mut covered: BTreeSet<u32> = roots.iter().copied().collect();
        for &root in roots {
            covered.extend(inclusive_subtree_pids(root, &snapshot));
        }
        Self {
            snapshot,
            registry,
            covered,
            roots: roots.iter().copied().collect(),
            #[cfg(test)]
            scripted_records: None,
        }
    }

    /// A look assembled from its parts.
    #[cfg(test)]
    pub(crate) fn from_parts(
        roots: &[u32],
        snapshot: ProcessSnapshot,
        registry: RegistryWitness,
    ) -> Self {
        Self::assemble(roots, snapshot, registry)
    }

    /// A look over `snapshot` covering every pid in it — for a consumer's
    /// tests, which judge one synthetic table whole.
    #[cfg(test)]
    pub(crate) fn over_whole_table(snapshot: ProcessSnapshot, registry: RegistryWitness) -> Self {
        let roots: Vec<u32> = snapshot
            .names
            .keys()
            .chain(snapshot.creation_times.keys())
            .chain(snapshot.parent_map.keys())
            .chain(snapshot.parent_map.values().flatten())
            .copied()
            .collect();
        Self::assemble(&roots, snapshot, registry)
    }

    /// [`Self::over_whole_table`] with a complete registry read that named
    /// nothing — the IMAGE arm alone, which is what every subtree read was
    /// before the registry witness reached it.
    #[cfg(test)]
    pub(crate) fn image_only(snapshot: &ProcessSnapshot) -> Self {
        Self::over_whole_table(snapshot.clone(), RegistryWitness::naming(&[]))
    }

    /// The process table this look took.
    pub fn snapshot(&self) -> &ProcessSnapshot {
        &self.snapshot
    }

    /// The registry witness this look read.
    pub fn registry(&self) -> &RegistryWitness {
        &self.registry
    }

    /// [`probe_from_snapshot`] for the pane rooted at `root_pid`.
    pub fn probe(&self, root_pid: u32, tracked: &[ProcIdentity]) -> ClaudeProbe {
        if let Some(unread) = self.unread_root(root_pid) {
            return ClaudeProbe::Unreadable(unread);
        }
        probe_within(
            root_pid,
            &self.snapshot,
            tracked,
            &self.registry,
            &BTreeSet::new(),
            &self.roots,
        )
    }

    /// What each pane of `roots` holds, told by the records of the panes' own
    /// `claude` processes, all read at once ([`session_records_of`]). `Err`:
    /// this look cannot say (the process table or the registry does not settle
    /// the pane), or the records could not be read.
    pub(crate) async fn panes(&self, roots: &[u32]) -> BTreeMap<u32, Result<PaneHolds, String>> {
        let claudes: BTreeMap<u32, Result<Vec<ProcIdentity>, String>> = roots
            .iter()
            .map(|&root| (root, self.pane_claudes(root)))
            .collect();
        let asked = claudes.values().flatten().flatten().copied().collect();
        let records = self.records_of(asked).await;
        claudes
            .into_iter()
            .map(|(root, claudes)| {
                let holds = claudes.and_then(|claudes| match claudes.split_first() {
                    None => Ok(PaneHolds::NoClaude {
                        program: self.program_in(root),
                    }),
                    Some((own, others)) => match &records {
                        Ok(records) => {
                            Ok(PaneHolds::Claude(PaneSession::of(*own, others, records)))
                        }
                        Err(why) => Err(why.clone()),
                    },
                });
                (root, holds)
            })
            .collect()
    }

    /// The live `claude` processes of the pane rooted at `root_pid`, the tab's
    /// own first, or why this look cannot say.
    fn pane_claudes(&self, root_pid: u32) -> Result<Vec<ProcIdentity>, String> {
        if let Some(unread) = self.unread_root(root_pid) {
            return Err(unread);
        }
        if let Some(why) = unreadable_table(&self.snapshot) {
            return Err(why);
        }
        let pids = subtree_claude_pids(root_pid, &self.snapshot, &self.registry, &self.roots)?;
        let started_at = |pid| self.snapshot.creation_times.get(&pid).copied().unwrap_or(0);
        Ok(pids
            .into_iter()
            .map(|pid| ProcIdentity {
                pid,
                started_at: started_at(pid),
            })
            .collect())
    }

    /// The image of a program in the pane rooted at `root_pid` that is neither
    /// a shell nor the console of one. A process without a readable image is
    /// taken for a program.
    fn program_in(&self, root_pid: u32) -> Option<String> {
        const CONSOLES: [&str; 2] = ["conhost.exe", "openconsole.exe"];
        inclusive_subtree_pids(root_pid, &self.snapshot)
            .into_iter()
            .map(|pid| match self.snapshot.names.get(&pid) {
                Some(image) => image.clone(),
                None => format!("process {pid}"),
            })
            .find(|image| {
                !crate::session::claude_hook::is_shell_program(image.trim_start_matches('-'))
                    && !CONSOLES.iter().any(|c| c.eq_ignore_ascii_case(image))
            })
    }

    /// [`session_records_of`], or in a test over a scripted table that table's
    /// own records.
    async fn records_of(
        &self,
        claudes: Vec<ProcIdentity>,
    ) -> Result<HashMap<u32, RecordReading>, String> {
        #[cfg(test)]
        if let Some(scripted) = &self.scripted_records {
            let config_dirs = scripted.config_dirs.clone();
            return session_records_with(
                claudes,
                move |_| config_dirs,
                scripted.proc_start,
                REGISTRY_READ_TIMEOUT,
                &REGISTRY_READS_IN_FLIGHT,
            )
            .await;
        }
        session_records_of(claudes).await
    }

    /// [`Self::probe`], leaving out each direct child of the top-level
    /// `claude` that `exempt` admits on this look. The top-level `claude` is
    /// the probe's own — an image-proven `claude` or a registry-named pid —
    /// so an npm-installed `claude`'s children are the ones asked about. With
    /// no exemptions it is exactly [`Self::probe`].
    ///
    /// Asked for an idle session ([`ChildExemption::OfAnIdleSession`]) it also
    /// says whether the session IS idle, leaves out the session's helpers, and
    /// admits every child when it is.
    pub async fn probe_exempting(
        &self,
        root_pid: u32,
        tracked: &[ProcIdentity],
        exempt: &ChildExemptions,
    ) -> ClaudeProbe {
        if exempt.is_empty() {
            return self.probe(root_pid, tracked);
        }
        if let Some(unread) = self.unread_root(root_pid) {
            return ClaudeProbe::Unreadable(unread);
        }
        let session = match exempt.idle_session() {
            None => None,
            Some(transcript_ended) => match self.panes(&[root_pid]).await.remove(&root_pid) {
                Some(Ok(PaneHolds::Claude(session))) => {
                    Some((session.reading(transcript_ended), session))
                }
                // No `claude` in the pane: nothing to judge.
                Some(Ok(PaneHolds::NoClaude { .. })) | None => None,
                Some(Err(why)) => return ClaudeProbe::Unreadable(why),
            },
        };
        // A registry that cannot settle the pane leaves no children to ask
        // about; the probe below then reads `Unreadable` whatever is admitted.
        let claude_pids =
            subtree_claude_pids(root_pid, &self.snapshot, &self.registry, &self.roots);
        let top_claude = claude_pids
            .as_ref()
            .ok()
            .and_then(|pids| pids.first().copied());
        let children = claude_pids
            .map(|pids| top_claude_children(&pids, &self.snapshot))
            .unwrap_or_default();
        let mut admitted = exempt.admitted(top_claude, &children).await;
        let idle = SessionReading::is_idle;
        if session.as_ref().is_some_and(|(reading, _)| idle(reading)) {
            admitted.extend(children);
        }
        let probe = probe_within(
            root_pid,
            &self.snapshot,
            tracked,
            &self.registry,
            &admitted,
            &self.roots,
        );
        match (probe, session) {
            (ClaudeProbe::Readable(mut view), Some((reading, session))) => {
                view.subtree_claude
                    .retain(|id| !session.helpers.contains(&id.pid));
                view.session = Some(reading);
                ClaudeProbe::Readable(view)
            }
            (probe, _) => probe,
        }
    }

    /// Every live `claude` in the inclusive subtree rooted at `root_pid`, and
    /// every pid there the registry could not settle (see [`SubtreeClaudes`]).
    /// `Err` when this look did not read the registry for that subtree. Like
    /// the image-only walk it replaces, it does not judge the table: a caller
    /// that acts on an absence checks [`ProcessSnapshot::is_unknown`] itself.
    pub fn claude_reading(&self, root_pid: u32) -> Result<SubtreeClaudes, String> {
        if let Some(unread) = self.unread_root(root_pid) {
            return Err(unread);
        }
        Ok(subtree_claudes(
            root_pid,
            &self.snapshot,
            &self.registry,
            &self.roots,
        ))
    }

    /// Every live `claude` in the inclusive subtree rooted at `root_pid`, root
    /// first then breadth-first. `Err` (undecided) when the registry cannot
    /// settle a pid there whose image could be a JS-runtime Claude Code, or
    /// when this look did not read the registry for that subtree.
    pub fn claude_pids(&self, root_pid: u32) -> Result<Vec<u32>, String> {
        self.claude_reading(root_pid)?.decided()
    }

    /// Is a live `claude` present in the inclusive subtree rooted at
    /// `root_pid`? `None` is undecided: no `claude` was proven there and some
    /// pid could still be one ([`Self::claude_reading`]), or the subtree was
    /// not read.
    ///
    /// `reference_unix_millis` guards PID reuse exactly as the image-only
    /// check it replaces did: when `root_pid`'s creation time predates the
    /// reference by more than [`PID_REUSE_SKEW_MS`], the pid cannot belong to
    /// anything this reference instant's tree spawned, so the subtree reads
    /// `Some(false)` whatever runs in it. **Pass the runner primary's own
    /// boot time — NEVER a per-record timestamp like `opened_at`:** a later
    /// record can legitimately reuse an already-running terminal whose pid
    /// predates it, and an `opened_at` reference falsely read such live, idle
    /// sessions as dead (measured live 2026-07-03, Phase 1 verification of
    /// PR #630). A reference of `0` disables the guard. Creation times are
    /// epoch SECONDS; the reference is epoch MILLIS.
    pub fn claude_present(&self, root_pid: u32, reference_unix_millis: i64) -> Option<bool> {
        if let Some(&created_secs) = self.snapshot.creation_times.get(&root_pid) {
            if created_secs > 0 && created_secs * 1000 + PID_REUSE_SKEW_MS < reference_unix_millis {
                return Some(false);
            }
        }
        let reading = self.claude_reading(root_pid).ok()?;
        if !reading.live.is_empty() {
            Some(true)
        } else if reading.undecided.is_empty() {
            Some(false)
        } else {
            None
        }
    }

    /// The live `claude` in the inclusive subtree rooted at `root_pid` with
    /// the EARLIEST KNOWN creation time, as `(pid, creation_secs)` — the
    /// correlation anchor the session binder and account migration use. When
    /// several live there (a resume relaunched `claude` under the same
    /// shell), the oldest is the session that has been running. A known
    /// (`> 0`) time sorts before an unknown one. `Ok(None)` when the subtree
    /// hosts no `claude`; `Err` (undecided) when [`Self::claude_pids`] is, since
    /// an unsettled pid may be the older `claude`.
    pub fn claude_anchor(&self, root_pid: u32) -> Result<Option<(u32, i64)>, String> {
        Ok(self
            .claude_pids(root_pid)?
            .into_iter()
            .map(|pid| {
                (
                    pid,
                    self.snapshot.creation_times.get(&pid).copied().unwrap_or(0),
                )
            })
            .min_by_key(|&(_, created)| if created > 0 { created } else { i64::MAX }))
    }

    /// Why this look cannot answer for the subtree rooted at `root_pid`, when
    /// it did not read the registry for it — a registry read for OTHER
    /// subtrees says nothing about this one's `node` processes.
    fn unread_root(&self, root_pid: u32) -> Option<String> {
        (!self.covered.contains(&root_pid)).then(|| {
            format!(
                "Claude Code's session registry was not read for the pane rooted at pid \
                 {root_pid}"
            )
        })
    }
}

/// Child → parent, inverted once from the snapshot's parent → children index.
/// A table read from the OS lists each pid under one parent; should a
/// malformed one list a pid under several, the LOWEST parent pid wins, so the
/// answer never depends on `HashMap` iteration order.
fn parent_index(snapshot: &ProcessSnapshot) -> std::collections::HashMap<u32, u32> {
    crate::session::tracking_health::child_to_min_parent(&snapshot.parent_map)
}

/// The pids of `subtree` (the inclusive subtree of `root`) that descend from
/// an image-proven `claude` INSIDE what the look read: one inside the
/// subtree, or one between `root` and the nearest read root at or above it
/// (then the whole subtree). Such a pid cannot change a verdict: whatever
/// subtree it sits in is live through that ancestor, and it already counts
/// among that `claude`'s children. Every reading therefore judges it by its
/// image, so a registry that cannot answer for it does not leave it undecided.
///
/// **The walk never passes a read root.** A native `claude` ABOVE every root
/// the look read — the runner's own ancestor, when the runner was launched
/// from a Claude Code Bash tool — says nothing about the panes below: they
/// are not live through it, and exempting them would read every npm `claude`
/// in every pane as absent. A root that is no read root's descendant walks
/// nothing and is exempted by nothing.
fn under_native_claude(
    root: u32,
    subtree: &[u32],
    snapshot: &ProcessSnapshot,
    parents: &std::collections::HashMap<u32, u32>,
    read_roots: &BTreeSet<u32>,
) -> BTreeSet<u32> {
    // The ancestors strictly above `root`, up to and including the nearest
    // read root; empty when `root` is itself a read root or reaches none.
    let mut between: Vec<u32> = Vec::new();
    let mut seen = BTreeSet::from([root]);
    let mut current = root;
    let reaches_a_read_root = loop {
        if read_roots.contains(&current) {
            break true;
        }
        let Some(&parent) = parents.get(&current) else {
            break false;
        };
        if !seen.insert(parent) {
            break false;
        }
        between.push(parent);
        current = parent;
    };
    if reaches_a_read_root
        && between
            .iter()
            .any(|&ancestor| is_countable_claude(ancestor, snapshot))
    {
        return subtree.iter().copied().collect();
    }
    subtree
        .iter()
        .copied()
        .filter(|&pid| is_countable_claude(pid, snapshot))
        .flat_map(|claude| {
            inclusive_subtree_pids(claude, snapshot)
                .into_iter()
                .filter(move |&pid| pid != claude)
        })
        .collect()
}

/// Every pid of the inclusive subtree, root first then breadth-first, sorted
/// into live `claude` (a pid whose image is a `claude`, or one `registry`
/// names, whatever its image), undecided (the registry cannot settle a pid
/// whose image could be a JS-runtime Claude Code, and which no image-proven
/// `claude` is an ancestor of), and neither. Any other undecided pid is judged
/// by its image (see [`RegistryWitness`]).
///
/// `read_roots` are the roots the look read the registry for
/// ([`under_native_claude`] never walks above them).
fn subtree_claudes(
    root_pid: u32,
    snapshot: &ProcessSnapshot,
    registry: &RegistryWitness,
    read_roots: &BTreeSet<u32>,
) -> SubtreeClaudes {
    let subtree = inclusive_subtree_pids(root_pid, snapshot);
    let under_native = under_native_claude(
        root_pid,
        &subtree,
        snapshot,
        &parent_index(snapshot),
        read_roots,
    );
    let mut reading = SubtreeClaudes::default();
    for pid in subtree {
        if is_countable_claude(pid, snapshot) {
            reading.live.push(pid);
            continue;
        }
        match registry.answer_for(pid) {
            RegistryAnswer::Named => reading.live.push(pid),
            RegistryAnswer::NotNamed => {}
            RegistryAnswer::Undecided(why)
                if may_be_js_runtime_claude(pid, snapshot) && !under_native.contains(&pid) =>
            {
                reading.undecided.push((pid, why));
            }
            RegistryAnswer::Undecided(_) => {}
        }
    }
    reading
}

/// [`subtree_claudes`]' live `claude`s, `Err` on the first undecided pid —
/// what the pane probe judges by.
fn subtree_claude_pids(
    root_pid: u32,
    snapshot: &ProcessSnapshot,
    registry: &RegistryWitness,
    read_roots: &BTreeSet<u32>,
) -> Result<Vec<u32>, String> {
    subtree_claudes(root_pid, snapshot, registry, read_roots).decided()
}

/// Pure probe over one snapshot of the whole process table and the registry
/// witness read for it ([`read_registry_witness`]).
///
/// A `claude` is a pid whose image is `claude`, or one a Claude Code registry
/// record names ([`RegistryWitness`]). When the registry cannot settle a pid
/// in the subtree that the image leaves open, the probe is `Unreadable` —
/// never a reading that silently leaves that pid out. Every child is
/// counted: [`probe_from_snapshot_exempting`] with nothing admitted.
#[cfg(test)]
fn probe_from_snapshot(
    root_pid: u32,
    snapshot: &ProcessSnapshot,
    tracked: &[ProcIdentity],
    registry: &RegistryWitness,
) -> ClaudeProbe {
    probe_from_snapshot_exempting(root_pid, snapshot, tracked, registry, &BTreeSet::new())
}

/// Why nothing may be concluded from `snapshot`, or `None` when it can be.
fn unreadable_table(snapshot: &ProcessSnapshot) -> Option<String> {
    if snapshot.parent_map.is_empty() {
        return Some("the process table is unreadable (empty parent map)".to_string());
    }
    snapshot.stale.then(|| {
        "the process table is stale (the last good table, served after a failed read)".to_string()
    })
}

/// [`probe_from_snapshot_exempting`] for a pane the registry was read for as
/// one root of `read_roots` (one look's roots), rather than as its own.
fn probe_within(
    root_pid: u32,
    snapshot: &ProcessSnapshot,
    tracked: &[ProcIdentity],
    registry: &RegistryWitness,
    admitted: &BTreeSet<u32>,
    read_roots: &BTreeSet<u32>,
) -> ClaudeProbe {
    if let Some(why) = unreadable_table(snapshot) {
        return ClaudeProbe::Unreadable(why);
    }
    let pids = match subtree_claude_pids(root_pid, snapshot, registry, read_roots) {
        Ok(pids) => pids,
        Err(detail) => return ClaudeProbe::Unreadable(detail),
    };
    let subtree_claude: Vec<ProcIdentity> = pids
        .iter()
        .map(|&pid| ProcIdentity {
            pid,
            started_at: snapshot.creation_times.get(&pid).copied().unwrap_or(0),
        })
        .collect();
    // Inclusive-subtree order is root first, then breadth-first, so the first
    // `claude` has no `claude` ancestor inside the pane.
    let children = top_claude_children(&pids, snapshot);
    let mut exempted_children: Vec<u32> = children
        .iter()
        .copied()
        .filter(|pid| admitted.contains(pid))
        .collect();
    exempted_children.sort_unstable();
    exempted_children.dedup();
    let top_level_children = children
        .iter()
        .filter(|pid| !admitted.contains(pid))
        .count();
    let tracked_alive = tracked
        .iter()
        .copied()
        .filter(|&id| alive_in(snapshot, id))
        .collect();
    ClaudeProbe::Readable(PaneProcesses {
        subtree_claude,
        top_level_children,
        exempted_children,
        tracked_alive,
        root: pane_root_in(root_pid, snapshot),
        session: None,
    })
}

/// [`probe_from_snapshot`], except that a DIRECT child of the top-level
/// `claude` whose pid is in `admitted` is left out of `top_level_children` and
/// listed in `exempted_children` instead. A pid in `admitted` that is not such
/// a child (a grandchild, an unrelated process) changes nothing. Private like
/// [`probe_from_snapshot`]: [`PaneLook::probe_exempting`] is the door.
#[cfg(test)]
fn probe_from_snapshot_exempting(
    root_pid: u32,
    snapshot: &ProcessSnapshot,
    tracked: &[ProcIdentity],
    registry: &RegistryWitness,
    admitted: &BTreeSet<u32>,
) -> ClaudeProbe {
    probe_within(
        root_pid,
        snapshot,
        tracked,
        registry,
        admitted,
        &BTreeSet::from([root_pid]),
    )
}

/// The direct children of the first (top-level) `claude` in `claude_pids`,
/// which is in inclusive-subtree order. Empty when there is no `claude`.
fn top_claude_children(claude_pids: &[u32], snapshot: &ProcessSnapshot) -> Vec<u32> {
    claude_pids
        .first()
        .and_then(|pid| snapshot.parent_map.get(pid))
        .cloned()
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Child exemptions
// ---------------------------------------------------------------------------

/// One reason a direct child of the top-level `claude` may be left out of the
/// child gate's count. Each variant must be RE-PROVEN at the probe; holding one
/// is a claim, not an admission.
///
/// Plan `2026-11-04-runner-finished-close-closes-nothing-on-any-box` Phase 2b
/// put its shim / pump class here, beside the stray.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildExemption {
    /// A child `session_lifecycle::classify_child` positively identifies as the
    /// session's own MCP shim or message pump (served `finished-criteria`
    /// condition 2, v11). Carries no pid: the class is re-judged AT the probe,
    /// from two fresh process tables and the raw command lines of the child's
    /// whole subtree ([`crate::session::classify_finished::shim_children`]),
    /// so what is admitted is what is there now, never what an earlier census
    /// saw. Anything the judgement cannot read is counted.
    ShimOrPump,
    /// A stray wait loop the close recorded on its own pass
    /// ([`crate::session::stray_wait::record_strays`]). Admitted only while
    /// [`crate::session::stray_wait::reprove_strays`] keeps it.
    ProvenStray(crate::session::stray_wait::RecordedStray),
    /// Any child of a session that is idle: whatever runs there is not work
    /// (served `finished-criteria`, the rule for closing a finished tab).
    /// Claude Code's own status record is read AT the probe; only `idle`
    /// admits. The same reading leaves this session's helper processes out of
    /// the pane's `claude` count ([`PaneSession`]).
    OfAnIdleSession {
        /// The caller has just read the session's transcript, and its last
        /// turn there has ended. Decides only where the record cannot be read.
        transcript_ended: bool,
    },
    /// Test-only: admits this pid, unproven, when it is a direct child. Lets a
    /// wiring test prove the exemptions reach the probe with no real process.
    #[cfg(test)]
    AdmitForTest(u32),
    /// Test-only: admits nothing, and counts each [`ChildExemptions::admitted`]
    /// call it is consulted in. Lets a test pin WHICH probes apply exemptions.
    #[cfg(test)]
    CountAdmissions(AdmissionCounter),
}

/// Test-only: a shared count of [`ChildExemptions::admitted`] calls. Two
/// counters are equal only when they are the same counter.
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct AdmissionCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[cfg(test)]
impl AdmissionCounter {
    pub(crate) fn count(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
impl PartialEq for AdmissionCounter {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

#[cfg(test)]
impl Eq for AdmissionCounter {}

/// The child-gate policy a graceful-exit caller presents. [`Self::none`] is
/// every child counted, which is what every caller passes but the two that may
/// type into a live `claude`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildExemptions(Vec<ChildExemption>);

impl ChildExemptions {
    /// No exemption: every child counts.
    pub fn none() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Test-only: admit `pid`, unproven, when it is a direct child.
    #[cfg(test)]
    pub(crate) fn admit_for_test(pid: u32) -> Self {
        Self(vec![ChildExemption::AdmitForTest(pid)])
    }

    /// Test-only: exactly these exemptions.
    #[cfg(test)]
    pub(crate) fn for_test(exemptions: Vec<ChildExemption>) -> Self {
        Self(exemptions)
    }

    /// This policy with the [`ChildExemption::ShimOrPump`] class added: the
    /// children `classify_child` proves to be the session's own MCP shim.
    pub fn with_shim_or_pump(mut self) -> Self {
        if !self.0.contains(&ChildExemption::ShimOrPump) {
            self.0.push(ChildExemption::ShimOrPump);
        }
        self
    }

    /// One [`ChildExemption::ProvenStray`] per recorded stray.
    pub fn from_strays(strays: Vec<crate::session::stray_wait::RecordedStray>) -> Self {
        Self(
            strays
                .into_iter()
                .map(ChildExemption::ProvenStray)
                .collect(),
        )
    }

    /// The policy of a finished tab's close: the session must read idle at the
    /// probe, and then nothing it left running counts
    /// ([`ChildExemption::OfAnIdleSession`]).
    pub fn of_an_idle_session(transcript_ended: bool) -> Self {
        Self(vec![ChildExemption::OfAnIdleSession { transcript_ended }])
    }

    /// Is the probe asked for an idle session, and did the caller see its
    /// transcript end?
    fn idle_session(&self) -> Option<bool> {
        self.0.iter().find_map(|exemption| match exemption {
            ChildExemption::OfAnIdleSession { transcript_ended } => Some(*transcript_ended),
            _ => None,
        })
    }

    /// Of `children` (the direct children of the top-level `claude`,
    /// `top_claude`), the pids an exemption admits NOW. A `ProvenStray` is
    /// re-proven only when its pid is among `children`, and admitted only when
    /// the re-proof keeps it; a `ShimOrPump` is judged afresh for `top_claude`
    /// and admits only a child whose whole subtree matched a measured chain. So
    /// anything unprovable (an unreadable table, a reused pid, a changed argv,
    /// a re-proof past its budget, a non-Linux host, no top-level `claude`) is
    /// counted.
    pub async fn admitted(&self, top_claude: Option<u32>, children: &[u32]) -> BTreeSet<u32> {
        let mut admitted = BTreeSet::new();
        let mut strays = Vec::new();
        for exemption in &self.0 {
            match exemption {
                ChildExemption::ShimOrPump => {
                    if let Some(claude) = top_claude {
                        admitted.extend(
                            crate::session::classify_finished::shim_children(claude, children)
                                .await,
                        );
                    }
                }
                ChildExemption::ProvenStray(stray) => {
                    if children.contains(&stray.pid) {
                        strays.push(stray.clone());
                    }
                }
                // Judged for the whole pane, by the probe itself
                // ([`PaneLook::probe_exempting`]).
                ChildExemption::OfAnIdleSession { .. } => {}
                #[cfg(test)]
                ChildExemption::AdmitForTest(pid) => {
                    if children.contains(pid) {
                        admitted.insert(*pid);
                    }
                }
                #[cfg(test)]
                ChildExemption::CountAdmissions(counter) => {
                    counter.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        if !strays.is_empty() {
            admitted.extend(
                crate::session::stray_wait::reprove_strays(strays)
                    .await
                    .into_iter()
                    .map(|stray| stray.pid)
                    .filter(|pid| children.contains(pid)),
            );
        }
        admitted
    }
}

/// Probe the pane rooted at `root_pid` against a fresh snapshot of the whole
/// process table and the Claude Code registry read for that pane's subtree
/// ([`PaneLook::take_fresh`]), every child counted.
pub async fn probe_claude_under(root_pid: Option<u32>, tracked: Vec<ProcIdentity>) -> ClaudeProbe {
    probe_claude_under_exempting(root_pid, tracked, &ChildExemptions::none()).await
}

/// [`probe_claude_under`], leaving out each direct child of the top-level
/// `claude` that `exempt` admits on this snapshot. With no exemptions it reads
/// the table exactly as `probe_claude_under` always has.
pub async fn probe_claude_under_exempting(
    root_pid: Option<u32>,
    tracked: Vec<ProcIdentity>,
    exempt: &ChildExemptions,
) -> ClaudeProbe {
    let Some(root) = root_pid else {
        return ClaudeProbe::Unreadable(
            "the pane has no local process id (a remote pane), so its subtree cannot be observed"
                .to_string(),
        );
    };
    // Test builds only: a pane registered with [`fake_process_table`] under a
    // pid no real process can hold reads its scripted view, or hands back a
    // look over its scripted table, instead of the OS table. That look is
    // judged by the SAME `probe_exempting` call below as a real one. Every
    // real pid falls through to a fresh look.
    #[cfg(test)]
    let look = match fake_process_table::probe(root, &tracked, exempt).await {
        Some(fake_process_table::Scripted::View(probe)) => return probe,
        Some(fake_process_table::Scripted::Table(look)) => look,
        None => PaneLook::take_fresh(&[root]).await,
    };
    // Never the memo: two consecutive "gone" probes must be two observations.
    #[cfg(not(test))]
    let look = PaneLook::take_fresh(&[root]).await;
    look.probe_exempting(root, &tracked, exempt).await
}

/// What the pane rooted at `root_pid` holds now ([`PaneLook::panes`]), over a
/// process table read after this call.
pub(crate) async fn pane_holds(root_pid: u32) -> Result<PaneHolds, String> {
    #[cfg(test)]
    let look = match fake_process_table::probe(root_pid, &[], &ChildExemptions::none()).await {
        Some(fake_process_table::Scripted::View(_)) => {
            return Err("a scripted view has no session records".to_string());
        }
        Some(fake_process_table::Scripted::Table(look)) => look,
        None => PaneLook::take_fresh(&[root_pid]).await,
    };
    #[cfg(not(test))]
    let look = PaneLook::take_fresh(&[root_pid]).await;
    let mut panes = look.panes(&[root_pid]).await;
    let holds = panes.remove(&root_pid);
    holds.unwrap_or_else(|| Err("this look does not cover the pane".to_string()))
}

// ---------------------------------------------------------------------------
// Outcome + driver
// ---------------------------------------------------------------------------

/// What a graceful exit did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum GracefulExitOutcome {
    /// `claude` left within the deadline and the tab was closed.
    Exited {
        waited_ms: u64,
        /// The `claude` pids present when `/exit` was typed.
        claude_pids: Vec<u32>,
    },
    /// `claude` was still alive at the deadline. NOTHING was killed and the
    /// tab was not closed.
    ExitStuck {
        waited_ms: u64,
        /// The `claude` pids alive at the last readable probe.
        claude_pids: Vec<u32>,
        last_probe_unreadable: bool,
    },
    /// The pane was not in a state where `/exit` is safe to type. Nothing was
    /// submitted (no `\r`) and nothing was closed.
    ///
    /// The pane may still have been WRITTEN TO, and `reason` says exactly what
    /// happened: when the readiness check refused, nothing was typed at all;
    /// when `/exit` was typed but never echoed, the recovery either cleared
    /// the line with Ctrl-U or deliberately left it alone. That Ctrl-U clears
    /// the WHOLE input line, so where it fired it also removed anything the
    /// operator had typed into the pane during the echo window — which is why
    /// it now fires only while the line holds nothing but our own `/exit`
    /// ([`input_is_only_our_exit_text`]), and `reason` states which of the two
    /// it did.
    Refused {
        reason: String,
        claude_pids: Vec<u32>,
    },
    /// No `claude` in the pane's subtree; nothing was typed or closed.
    NoLiveClaude,
    /// A live `claude` IS in the pane, and the caller presented no
    /// [`CloseAuthority`]. Nothing was typed and nothing was closed (plan
    /// `2026-10-28-one-session-lifecycle-authority`, Phase 14 / R0a).
    ///
    /// Every caller that finds a live `claude` gets this answer except the two
    /// production minters: the `finished_close` arm acting on a guard `Close`, and
    /// a person's order about the tab.
    NoCloseAuthority {
        /// The `claude` pids the probe found.
        claude_pids: Vec<u32>,
    },
    /// The process table could not be read before starting; nothing was typed
    /// or closed.
    ProbeUnavailable { detail: String },
    /// Writing to the pane failed; nothing was closed.
    WriteFailed {
        error: String,
        claude_pids: Vec<u32>,
    },
    /// `claude` left, but the pane could NOT be proven clear at the moment of
    /// the close, so nothing was killed and the tab was not closed. See
    /// [`CloseTabResult`].
    CloseRefused {
        waited_ms: u64,
        /// The `claude` pids present when `/exit` was typed.
        claude_pids: Vec<u32>,
        reason: String,
    },
    /// `claude` left and the close was ATTEMPTED, but what it achieved is not
    /// known — the closing task panicked or was cancelled, or the pane was
    /// already gone from the manager. Distinct from [`Self::CloseRefused`],
    /// which is the positive statement that the pane was left untouched: this
    /// one asserts nothing about the pane either way.
    CloseOutcomeUnknown {
        waited_ms: u64,
        claude_pids: Vec<u32>,
        detail: String,
    },
}

impl GracefulExitOutcome {
    /// The outcome's wire word — exactly the `outcome` tag it serializes
    /// with — for log lines and refusal reasons, so a log reader greps the same
    /// word a JSON reader sees (`no_close_authority`, `exit_stuck`, …).
    ///
    /// An exhaustive `match`, so a new variant cannot ship unnamed.
    pub fn word(&self) -> &'static str {
        match self {
            Self::Exited { .. } => "exited",
            Self::ExitStuck { .. } => "exit_stuck",
            Self::Refused { .. } => "refused",
            Self::NoLiveClaude => "no_live_claude",
            Self::NoCloseAuthority { .. } => "no_close_authority",
            Self::ProbeUnavailable { .. } => "probe_unavailable",
            Self::WriteFailed { .. } => "write_failed",
            Self::CloseRefused { .. } => "close_refused",
            Self::CloseOutcomeUnknown { .. } => "close_outcome_unknown",
        }
    }
}

/// What the close step did — the answer to the ONE question `drive_graceful_exit` cannot ask
/// itself, because the pane is reached only through the injected effects.
///
/// ## Why the close is allowed to refuse (Phase 1 review, hazard 2)
///
/// Between the last "gone" probe and the close there is a real window in which
/// something can start a NEW `claude` in the pane. `TerminalSession::
/// close_after_graceful_exit` decides whether to kill from `is_alive()`, which
/// is a coarse proxy — it answers "is the pane's own shell running", not "is a
/// live `claude` in this pane". Phase 1 could tolerate the window because
/// nothing drove this primitive; the Phase 4 wind-down executor drives it on
/// looping and steward panes, which are exactly the kinds with an external
/// relauncher. The closer therefore re-proves the pane clear immediately before
/// closing and REFUSES otherwise, and this type carries that refusal back so
/// the outcome is honest rather than a false `Exited`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseTabResult {
    /// The pane was closed.
    Closed,
    /// The pane was left exactly as it was — a POSITIVE statement, only
    /// returnable by a closer that decided not to act before acting.
    Refused { reason: String },
    /// The close was attempted and its result is not known. Never say
    /// [`Self::Refused`] here: a closer that got as far as removing the pane
    /// and then lost its task cannot claim the pane is untouched.
    Unknown { detail: String },
}

fn pids_of(ids: &[ProcIdentity]) -> Vec<u32> {
    ids.iter().map(|id| id.pid).collect()
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Drive the protocol over injected effects. `write` types into the pane,
/// `screen` reads its rendered grid, `probe` looks at its processes (given the
/// identities to check for anywhere in the table), `close_tab` closes it. The
/// pane is reached no other way.
///
/// `authority` is the caller's [`CloseAuthority`]. It is checked once the first
/// probe has found a live `claude`, and before any byte reaches it. `None`
/// there answers [`GracefulExitOutcome::NoCloseAuthority`] with nothing typed
/// and nothing closed. A pane with no live `claude` answers `NoLiveClaude`, and
/// an unreadable table answers `ProbeUnavailable`, whatever was presented.
///
/// `pub(super)`: only `crate::terminal` may drive the protocol, and everything
/// else goes through `TerminalManager::graceful_exit`. The close-authority scan
/// (`runner_close_sites.rs`) checks the authority every caller passes. It reads
/// a call of this fn in every file, by a name no other fn in the crate uses, so
/// a macro defined elsewhere that expands to a call is read where it is
/// written.
pub(super) async fn drive_graceful_exit<W, S, P, PF, C, CF>(
    mut write: W,
    mut screen: S,
    mut probe: P,
    close_tab: C,
    timing: ExitTiming,
    authority: Option<CloseAuthority>,
) -> GracefulExitOutcome
where
    W: FnMut(&[u8]) -> Result<(), String>,
    S: FnMut() -> ScreenText,
    P: FnMut(Vec<ProcIdentity>) -> PF,
    PF: Future<Output = ClaudeProbe>,
    C: FnOnce() -> CF,
    CF: Future<Output = CloseTabResult>,
{
    // (1) The pane's processes.
    let initial = match probe(Vec::new()).await {
        ClaudeProbe::Unreadable(detail) => return GracefulExitOutcome::ProbeUnavailable { detail },
        ClaudeProbe::Readable(view) => view,
    };
    let claude_pids = pids_of(&initial.subtree_claude);
    if initial.subtree_claude.is_empty() {
        return GracefulExitOutcome::NoLiveClaude;
    }

    // (1b) The close authority (R0a). A live `claude` has just been found and
    // nothing has been typed, so this is the last point at which a refusal
    // touches nothing. It sits BEFORE the nested-claude and child refusals on
    // purpose. The refusal must not depend on any predicate a later change can
    // relax: a caller without an authority is refused here however few
    // children its `claude` has. And this is the refusal a box that restarts
    // into this build logs, so it shows up as `no_close_authority` in the
    // wind-down log. The binding is held to the end of the protocol, because
    // the authority covers this one close attempt and no other.
    let Some(_authority) = authority else {
        return GracefulExitOutcome::NoCloseAuthority { claude_pids };
    };

    if let Some(SessionReading::NotIdle(why)) = &initial.session {
        return GracefulExitOutcome::Refused {
            reason: format!("the session is not idle: {why}"),
            claude_pids,
        };
    }
    let n = initial.subtree_claude.len();
    if n > 1 {
        return GracefulExitOutcome::Refused {
            reason: format!(
                "{n} claude processes in the pane — a nested claude does not leave with /exit"
            ),
            claude_pids,
        };
    }
    if initial.top_level_children > 0 {
        let exempted = if initial.exempted_children.is_empty() {
            String::new()
        } else {
            format!(
                "; {} proven stray wait loop(s) not counted: {:?}",
                initial.exempted_children.len(),
                initial.exempted_children
            )
        };
        return GracefulExitOutcome::Refused {
            reason: format!(
                "the claude process has {} child process(es) attached{exempted}",
                initial.top_level_children
            ),
            claude_pids,
        };
    }

    // (2) The screen. A probe that read the session as idle has answered
    // whether a turn is running; the screen then only has to show an empty
    // input box.
    let prompt = match initial.session {
        Some(SessionReading::Idle) => idle_session_prompt(&screen()).map_err(|seen| seen.why),
        Some(SessionReading::IdleByItsTranscript) if shows_busy_marker(&screen()) => {
            Err("a turn is running".to_string())
        }
        Some(SessionReading::IdleByItsTranscript) => {
            idle_session_prompt(&screen()).map_err(|seen| seen.why)
        }
        _ => exit_prompt_ready(&screen()),
    };
    if let Err(why) = prompt {
        return GracefulExitOutcome::Refused {
            reason: format!("not at an empty prompt: {why}"),
            claude_pids,
        };
    }

    // (3) Type, confirm the echo, submit.
    if let Err(error) = write(EXIT_TEXT) {
        return GracefulExitOutcome::WriteFailed { error, claude_pids };
    }
    let echo_started = tokio::time::Instant::now();
    while !exit_echoed(&screen()) {
        if echo_started.elapsed() >= timing.echo_timeout {
            // Ctrl-U clears the WHOLE line. Only do it when the line still
            // holds nothing but our own (possibly partial) `/exit` — never
            // when the operator has typed into the pane during the echo
            // window, where clearing would destroy their text.
            let cleared = if input_is_only_our_exit_text(&screen()) {
                match write(CLEAR_INPUT_LINE) {
                    Ok(()) => "the partially-typed /exit was cleared".to_string(),
                    Err(e) => format!("clearing the line failed: {e}"),
                }
            } else {
                "the line was LEFT AS IS — it no longer holds only our /exit, so \
                 clearing it could have destroyed text typed in the pane; any \
                 leftover /exit characters are still on the input line"
                    .to_string()
            };
            return GracefulExitOutcome::Refused {
                reason: format!(
                    "typed /exit did not echo on the input line within {} ms; {cleared}",
                    millis(timing.echo_timeout)
                ),
                claude_pids,
            };
        }
        tokio::time::sleep(timing.echo_poll).await;
    }
    if let Err(error) = write(SUBMIT) {
        return GracefulExitOutcome::WriteFailed { error, claude_pids };
    }

    // (4) Wait for every claude ever seen to be gone from the whole table.
    let mut tracked: BTreeSet<ProcIdentity> = initial.subtree_claude.iter().copied().collect();
    let mut last_alive = claude_pids.clone();
    let mut last_probe_unreadable = false;
    let mut gone_streak = 0u32;
    let started = tokio::time::Instant::now();
    loop {
        let elapsed = started.elapsed();
        if elapsed >= timing.deadline {
            return GracefulExitOutcome::ExitStuck {
                waited_ms: millis(elapsed),
                claude_pids: last_alive,
                last_probe_unreadable,
            };
        }
        tokio::time::sleep(timing.poll.min(timing.deadline - elapsed)).await;
        match probe(tracked.iter().copied().collect()).await {
            ClaudeProbe::Readable(view) => {
                last_probe_unreadable = false;
                if view.subtree_claude.is_empty() && view.tracked_alive.is_empty() {
                    gone_streak += 1;
                    if gone_streak >= GONE_PROBES_REQUIRED {
                        // (5) Gone. The closer re-proves the pane clear at the
                        // moment of the close and may refuse — see
                        // [`CloseTabResult`].
                        return match close_tab().await {
                            CloseTabResult::Closed => GracefulExitOutcome::Exited {
                                waited_ms: millis(started.elapsed()),
                                claude_pids,
                            },
                            CloseTabResult::Refused { reason } => {
                                GracefulExitOutcome::CloseRefused {
                                    waited_ms: millis(started.elapsed()),
                                    claude_pids,
                                    reason,
                                }
                            }
                            CloseTabResult::Unknown { detail } => {
                                GracefulExitOutcome::CloseOutcomeUnknown {
                                    waited_ms: millis(started.elapsed()),
                                    claude_pids,
                                    detail,
                                }
                            }
                        };
                    }
                } else {
                    gone_streak = 0;
                    tracked.extend(view.subtree_claude.iter().copied());
                    let alive: BTreeSet<u32> = view
                        .subtree_claude
                        .iter()
                        .chain(view.tracked_alive.iter())
                        .map(|id| id.pid)
                        .collect();
                    last_alive = alive.into_iter().collect();
                }
            }
            ClaudeProbe::Unreadable(_) => {
                gone_streak = 0;
                last_probe_unreadable = true;
            }
        }
    }
}

/// Test-only scripted process tables, keyed by a pane root pid that no real
/// process can hold.
///
/// [`drive_graceful_exit`]'s own tests script `probe` directly. A test that must enter
/// through a CALLER of the primitive cannot: the wind-down arms, the steward
/// stop, the relay's end and the debug door all reach `probe_claude_under`
/// through `TerminalManager::graceful_exit`, which reads the real OS table.
/// Registering a pane here gives that path either the same `PaneProcesses`
/// view the driver tests use ([`register`](fake_process_table::register)), or
/// a raw process table and registry dirs that the PRODUCTION derivation —
/// the registry read and [`probe_from_snapshot`] — runs over
/// ([`register_table`](fake_process_table::register_table)). Everything
/// between the caller and the probe stays production code.
#[cfg(test)]
pub(crate) mod fake_process_table {
    use super::{ChildExemptions, ClaudeProbe, PaneLook, PaneProcesses, ProcIdentity};
    use crate::process_capture::process_tree::ProcessSnapshot;
    use std::collections::{BTreeSet, HashMap};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};

    /// First fake root pid, above Linux's `pid_max` ceiling (2^22). The table
    /// answers only for a pid a test registered, so it can shadow a real
    /// process only if a test also probes a real pane holding that same pid.
    const FAKE_PID_BASE: u32 = 4_000_000_000;

    static NEXT_PID: AtomicU32 = AtomicU32::new(FAKE_PID_BASE);

    /// What a registered pane was registered with.
    #[derive(Clone)]
    enum Registered {
        /// A finished view: the derivation is skipped.
        View {
            view: PaneProcesses,
            /// `None`: the view's own `top_level_children` stands, exemptions
            /// admit nothing. `Some`: the child count is derived from these
            /// pids (the top-level `claude`'s direct children), less those an
            /// exemption admits.
            children: Option<Vec<u32>>,
        },
        /// A raw table the production derivation runs over.
        Table(Arc<ScriptedTable>),
    }

    /// A scripted process table, plus the Claude Code config dirs whose
    /// registry the probe reads and the kernel start-time read it checks a
    /// record's identity against.
    pub(crate) struct ScriptedTable {
        pub(crate) snapshot: ProcessSnapshot,
        pub(crate) config_dirs: Vec<PathBuf>,
        pub(crate) proc_start: fn(u32) -> Option<String>,
    }

    fn table() -> &'static Mutex<HashMap<u32, Registered>> {
        static TABLE: OnceLock<Mutex<HashMap<u32, Registered>>> = OnceLock::new();
        TABLE.get_or_init(Mutex::default)
    }

    fn insert(root_pid: u32, scripted: Registered) -> FakePane {
        table()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(root_pid, scripted);
        FakePane { root_pid }
    }

    /// A registered pane. Unregistered when dropped, so tests running in
    /// parallel never see each other's panes (each has its own pid).
    #[derive(Debug)]
    pub(crate) struct FakePane {
        pub(crate) root_pid: u32,
    }

    impl Drop for FakePane {
        fn drop(&mut self) {
            table()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.root_pid);
        }
    }

    impl FakePane {
        /// The pane's `claude` exits: every later probe finds no `claude` in it,
        /// as it does once a real `/exit` has been honoured. Only a registered
        /// view can leave; a scripted table's `claude` is its snapshot's.
        pub(crate) fn claude_leaves(&self) {
            let mut table = table().lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(Registered::View { view, .. }) = table.get_mut(&self.root_pid) {
                view.subtree_claude.clear();
                view.tracked_alive.clear();
            }
        }
    }

    /// Register a pane whose every probe reads `view`, under a fresh fake root
    /// pid.
    pub(crate) fn register(view: PaneProcesses) -> FakePane {
        let root_pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
        insert(
            root_pid,
            Registered::View {
                view,
                children: None,
            },
        )
    }

    /// Register a pane whose top-level `claude` has exactly the direct
    /// children `children`. Each probe counts those an exemption does not
    /// admit, and lists the admitted ones as `exempted_children`; the view's
    /// own `top_level_children` and `exempted_children` are ignored.
    pub(crate) fn register_with_children(view: PaneProcesses, children: Vec<u32>) -> FakePane {
        let root_pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
        insert(
            root_pid,
            Registered::View {
                view,
                children: Some(children),
            },
        )
    }

    /// Register a pane whose every probe runs the PRODUCTION derivation over
    /// the table `build` returns for the fresh fake root pid it is handed: the
    /// registry read over the table's config dirs, then
    /// [`super::probe_from_snapshot`] (with any exemptions, through
    /// [`PaneLook::probe_exempting`]).
    pub(crate) fn register_table(build: impl FnOnce(u32) -> ScriptedTable) -> FakePane {
        let root_pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
        let scripted = Registered::Table(Arc::new(build(root_pid)));
        insert(root_pid, scripted)
    }

    /// The registered direct children of `root_pid`'s top-level `claude`
    /// (empty when the pane registered none, or registered a table, whose
    /// children the derivation finds), or `None` for any pid nobody
    /// registered (every real one).
    pub(super) fn children(root_pid: u32) -> Option<Vec<u32>> {
        table()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&root_pid)
            .map(|scripted| match scripted {
                Registered::View { children, .. } => children.clone().unwrap_or_default(),
                Registered::Table(_) => Vec::new(),
            })
    }

    /// What a registered pane answers a probe with.
    pub(super) enum Scripted {
        /// A view's finished probe.
        View(ClaudeProbe),
        /// A look over a scripted table, with its registry read, for the
        /// caller to judge exactly as it judges a real look.
        Table(PaneLook),
    }

    /// The scripted answer for `root_pid`, or `None` for any pid nobody
    /// registered (every real one).
    ///
    /// For a view: of the identities asked about, those the view holds (in its
    /// subtree or as alive elsewhere) read alive, and for a pane registered
    /// with children, what `exempt` admits of them is applied as the pure
    /// probe applies it to a real table. `exempt` is consulted exactly when a
    /// real probe would consult it: whenever it is not empty. For a table: a
    /// look the production derivation then runs over.
    pub(super) async fn probe(
        root_pid: u32,
        tracked: &[ProcIdentity],
        exempt: &ChildExemptions,
    ) -> Option<Scripted> {
        let scripted = table()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&root_pid)?
            .clone();
        Some(match scripted {
            Registered::View { view, children } => {
                let admitted = if exempt.is_empty() {
                    BTreeSet::new()
                } else {
                    exempt
                        .admitted(None, children.as_deref().unwrap_or_default())
                        .await
                };
                let tracked_alive = tracked
                    .iter()
                    .copied()
                    .filter(|id| {
                        view.subtree_claude.contains(id) || view.tracked_alive.contains(id)
                    })
                    .collect();
                let (top_level_children, exempted_children) = match children {
                    None => (view.top_level_children, view.exempted_children.clone()),
                    Some(children) => {
                        let mut exempted: Vec<u32> = children
                            .iter()
                            .copied()
                            .filter(|pid| admitted.contains(pid))
                            .collect();
                        exempted.sort_unstable();
                        exempted.dedup();
                        let counted = children
                            .iter()
                            .filter(|pid| !admitted.contains(pid))
                            .count();
                        (counted, exempted)
                    }
                };
                Scripted::View(ClaudeProbe::Readable(PaneProcesses {
                    tracked_alive,
                    top_level_children,
                    exempted_children,
                    ..view
                }))
            }
            Registered::Table(scripted) => {
                let config_dirs = scripted.config_dirs.clone();
                let registry = super::read_registry_witness_with(
                    &[root_pid],
                    &scripted.snapshot,
                    move |_| config_dirs,
                    scripted.proc_start,
                    super::REGISTRY_READ_TIMEOUT,
                    &super::REGISTRY_READS_IN_FLIGHT,
                )
                .await;
                Scripted::Table(PaneLook {
                    scripted_records: Some(super::ScriptedRecords {
                        config_dirs: scripted.config_dirs.clone(),
                        proc_start: scripted.proc_start,
                    }),
                    ..PaneLook::from_parts(&[root_pid], scripted.snapshot.clone(), registry)
                })
            }
        })
    }
}

/// Real Claude Code 2.1.306 screens captured by the plan's Phase 1 probe 2
/// (plan `2026-10-21-operator-prepare-for-restart-and-progressive-restore`),
/// verbatim except the banner's working-directory path. Each is a 71-row grid
/// whose cursor sat at column 2 of row 68, the `❯` input row.
#[cfg(test)]
pub(crate) mod probe_fixtures {
    use super::ScreenText;

    /// A busy turn inside a tool call: `esc to interrupt` sits on the BOTTOM
    /// status line (`⏵⏵ bypass permissions on · 1 shell · esc to interrupt ·
    /// ↓ to manage`), not the spinner line; the input row is an empty `❯`.
    pub(crate) const BUSY_TOOL_CALL: &str =
        include_str!("fixtures/claude-2.1.306-busy-tool-call.txt");
    /// A busy turn streaming its answer; the marker on the status line again.
    pub(crate) const BUSY_STREAMING: &str =
        include_str!("fixtures/claude-2.1.306-busy-streaming.txt");
    /// The same busy turn after a message was typed and queued: the input row
    /// reads `❯ Press up to edit queued messages`.
    pub(crate) const BUSY_QUEUED: &str = include_str!("fixtures/claude-2.1.306-busy-queued.txt");

    /// The cursor as the probe read it: column 2, row 68.
    pub(crate) fn screen(raw: &str) -> ScreenText {
        ScreenText {
            lines: raw.lines().map(str::to_string).collect(),
            cursor_row: 68,
            cursor_col: 2,
            cursor_row_dim: None,
        }
    }
}

#[cfg(test)]
mod tests {
    /// A probe with the pane-root half cleared. The marks tests below assert
    /// the claude half of an answer; the root half has its own test
    /// (`probe_reports_the_root_image_and_every_descendant`).
    fn sans_root(p: ClaudeProbe) -> ClaudeProbe {
        match p {
            ClaudeProbe::Readable(mut v) => {
                v.root = PaneRoot::default();
                ClaudeProbe::Readable(v)
            }
            other => other,
        }
    }

    macro_rules! assert_probe_eq {
        ($l:expr, $r:expr $(, $($m:tt)+)?) => {
            assert_eq!(sans_root($l), sans_root($r) $(, $($m)+)?)
        };
    }

    use super::*;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    // ---- screen fixtures (rows 35-39 of a real 120x40 Claude Code 2.1.270
    //      capture; see module docs) ---------------------------------------

    fn edge() -> String {
        "─".repeat(120)
    }

    fn screen(rows: Vec<String>, cursor_row: u16, cursor_col: u16) -> ScreenText {
        ScreenText {
            lines: rows,
            cursor_row,
            cursor_col,
            cursor_row_dim: None,
        }
    }

    /// An empty prompt showing its placeholder, cursor at the input start.
    fn empty_prompt() -> ScreenText {
        screen(
            vec![
                format!("{}● high · /effort", " ".repeat(102)),
                edge(),
                "❯\u{a0}Try \"write a test for <filepath>\"".to_string(),
                edge(),
                "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents".to_string(),
            ],
            2,
            2,
        )
    }

    /// An idle screen whose finished turn ended with a question to the
    /// operator, directly above the empty input box.
    fn turn_ending_in_a_question() -> ScreenText {
        screen(
            vec![
                "● Done. The build is green. Do you want me to run the tests?".to_string(),
                "  (the allowlist was left unchanged)".to_string(),
                edge(),
                "❯\u{a0}Try \"write a test for <filepath>\"".to_string(),
                edge(),
                "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents".to_string(),
            ],
            3,
            2,
        )
    }

    #[test]
    fn input_prompt_ready_admits_a_turn_that_ended_in_a_question() {
        // The two checks differ ONLY in the dialog-text scan: `/exit` refuses
        // prose-shaped markers (a postponed wind-down is cheap), a message
        // paste must not (the idle screen would refuse every retry).
        let s = turn_ending_in_a_question();
        assert!(exit_prompt_ready(&s).is_err());
        assert_eq!(input_prompt_ready(&s), Ok(()));
        // Everything else is shared: the empty prompt passes both, and a
        // draft, a real permission dialog and a chrome hint refuse both.
        assert_eq!(input_prompt_ready(&empty_prompt()), Ok(()));
        assert!(input_prompt_ready(&draft_prompt()).is_err());
        assert!(input_prompt_ready(&permission_dialog()).is_err());
        let mut hinted = empty_prompt();
        hinted.lines[0] = "  Enter to confirm · Esc to cancel".to_string();
        assert!(input_prompt_ready(&hinted).is_err());
    }

    /// Plan `2026-10-23-wind-down-idle-check-mistakes-the-completed-turn-line-
    /// for-a-spinner` fixtures E and F — SYNTHESIZED, modelling Claude Code
    /// 2.1.309. The completed-turn line no longer makes the screen read busy,
    /// so these two pin that the draft and dialog refusals stand on their own:
    /// `Err` from both checks, before the predicate fix (busy screen) and
    /// after it (draft / dialog).
    #[test]
    fn fixture_e_unsent_draft_under_a_completed_turn_is_refused() {
        let s = screen(
            vec![
                "✻ Cooked for 5m 33s · done 8:55 PM".to_string(),
                edge(),
                "❯\u{a0}draft text not sent".to_string(),
                edge(),
                "  new task? /clear to save 399.4k tokens · Auto-updating…".to_string(),
            ],
            2,
            21,
        );
        // The turn-complete predicate reads this screen IDLE, so the refusal
        // below is the draft check's alone.
        assert!(snapshot_looks_idle(&s.lines, s.cursor_row));
        for why in [exit_prompt_ready(&s), input_prompt_ready(&s)] {
            let why = why.unwrap_err();
            assert!(why.contains("unsent text"), "{why}");
        }
        assert!(exit_input_area_clear(&s).is_err());
    }

    #[test]
    fn fixture_f_permission_dialog_under_a_completed_turn_is_refused() {
        let s = screen(
            vec![
                "✻ Cooked for 5m 33s · done 8:55 PM".to_string(),
                " Bash command".to_string(),
                "   rm -rf build".to_string(),
                " Do you want to proceed?".to_string(),
                " ❯ 1. Yes".to_string(),
                "   2. Yes, and don't ask again for rm commands in this project".to_string(),
                "   3. No, and tell Claude what to do differently (esc)".to_string(),
            ],
            4,
            3,
        );
        // The turn-complete predicate reads both shapes IDLE, so every refusal
        // below is the numbered-choice check's alone.
        assert!(snapshot_looks_idle(&s.lines, s.cursor_row));
        for why in [
            exit_prompt_ready(&s),
            input_prompt_ready(&s),
            nudge_prompt_ready(&s),
            exit_input_area_clear(&s),
        ] {
            let why = why.unwrap_err();
            assert!(why.contains("numbered choice"), "{why}");
        }

        // The options directly under the completed-turn line.
        let s = screen(
            vec![
                "✻ Cooked for 5m 33s · done 8:55 PM".to_string(),
                String::new(),
                " ❯ 1. Yes".to_string(),
                "   2. Yes, and don't ask again for rm commands in this project".to_string(),
                "   3. No, and tell Claude what to do differently (esc)".to_string(),
            ],
            2,
            3,
        );
        assert!(snapshot_looks_idle(&s.lines, s.cursor_row));
        for why in [exit_prompt_ready(&s), input_prompt_ready(&s)] {
            let why = why.unwrap_err();
            assert!(why.contains("numbered choice"), "{why}");
        }
        assert!(exit_input_area_clear(&s).is_err());
    }

    /// The wind-down veto is the input-area half of `exit_prompt_ready` alone:
    /// a screen the turn-complete heuristic reads BUSY (an unrecognised
    /// completed-turn wording) but whose input line is empty is clear, while
    /// `exit_prompt_ready` — which types `/exit` — still refuses it.
    #[test]
    fn the_input_area_check_ignores_the_turn_complete_heuristic_only() {
        let mut s = empty_prompt();
        s.lines[0] = "✻ Cooked for about 5 minutes".to_string();
        assert!(exit_prompt_ready(&s).is_err());
        assert_eq!(exit_input_area_clear(&s), Ok(()));
        assert_eq!(exit_input_area_clear(&empty_prompt()), Ok(()));
        assert!(exit_input_area_clear(&draft_prompt()).is_err());
        assert!(exit_input_area_clear(&permission_dialog()).is_err());
        assert!(exit_input_area_clear(&turn_ending_in_a_question()).is_err());
        let streaming = screen(vec!["output".into(), "❯ ".into()], 0, 0);
        assert!(exit_input_area_clear(&streaming).is_err());
    }

    /// A finished tab's own check: with the session known to be idle, neither
    /// a screen that does not look idle nor an answer that asks "Do you want
    /// …" keeps the tab open. A draft and a dialog do, each by its kind.
    #[test]
    fn an_idle_sessions_prompt_is_held_only_by_a_draft_or_a_dialog() {
        let because = |s: &ScreenText| idle_session_prompt(s).map_err(|seen| seen.because);
        assert_eq!(because(&empty_prompt()), Ok(()));
        let mut moving = empty_prompt();
        moving.lines[0] = "✻ Cooked for about 5 minutes".to_string();
        assert!(exit_prompt_ready(&moving).is_err());
        assert_eq!(because(&moving), Ok(()));
        assert!(exit_prompt_ready(&turn_ending_in_a_question()).is_err());
        assert_eq!(because(&turn_ending_in_a_question()), Ok(()));

        assert_eq!(because(&draft_prompt()), Err(InTheWay::UnsentText));
        assert_eq!(because(&permission_dialog()), Err(InTheWay::Dialog));
        let mut hinted = empty_prompt();
        hinted.lines[0] = "  Enter to confirm · Esc to cancel".to_string();
        assert_eq!(because(&hinted), Err(InTheWay::Dialog));
        // The cursor stands in no input box at all.
        let elsewhere = screen(vec!["output".into(), "❯ ".into()], 0, 0);
        assert_eq!(because(&elsewhere), Err(InTheWay::Dialog));
    }

    /// Only the checks that ask whether the screen looks idle name a running
    /// turn.
    #[test]
    fn a_running_turn_is_named_only_by_a_check_that_asks_for_one() {
        let mut busy = empty_prompt();
        busy.lines[4] = "  ⏵⏵ bypass permissions on · esc to interrupt".to_string();
        assert_eq!(
            prompt_ready_with(&busy, DIALOG_MARKERS, true, GhostText::Empty)
                .map_err(|seen| seen.because),
            Err(InTheWay::RunningTurn)
        );
        assert_eq!(idle_session_prompt(&busy), Ok(()));
    }

    fn draft_prompt() -> ScreenText {
        screen(
            vec![
                format!("{}● high · /effort", " ".repeat(102)),
                edge(),
                "❯\u{a0}draft text not sent".to_string(),
                edge(),
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
            ],
            2,
            21,
        )
    }

    fn echoed_prompt() -> ScreenText {
        screen(
            vec![
                "  /exit                         Exit the CLI".to_string(),
                "  /usage-credits                Configure usage credits".to_string(),
                edge(),
                "❯\u{a0}/exit".to_string(),
                edge(),
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
            ],
            3,
            7,
        )
    }

    fn permission_dialog() -> ScreenText {
        screen(
            vec![
                " Bash command".to_string(),
                "   rm -rf build".to_string(),
                " Do you want to proceed?".to_string(),
                " ❯ 1. Yes".to_string(),
                "   2. Yes, and don't ask again for rm commands in this project".to_string(),
                "   3. No, and tell Claude what to do differently (esc)".to_string(),
            ],
            3,
            3,
        )
    }

    /// A turn in progress: the spinner line carries the busy marker, and the
    /// input box below it is empty with the cursor at the input start — the
    /// shape Claude Code paints while it works and the operator has typed
    /// nothing.
    fn busy_turn() -> ScreenText {
        screen(
            vec![
                "✻ Churning… (12s · ↓ 310 tokens · esc to interrupt)".to_string(),
                format!("{}● high · /effort", " ".repeat(102)),
                edge(),
                "❯\u{a0}".to_string(),
                edge(),
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
            ],
            3,
            2,
        )
    }

    /// A permission dialog opened mid-turn: the busy marker is still painted,
    /// and the cursor row holds the dialog's selected numbered choice.
    fn busy_turn_with_a_selected_choice() -> ScreenText {
        screen(
            vec![
                "✻ Churning… (40s · esc to interrupt)".to_string(),
                " Bash command".to_string(),
                "   rm -rf build".to_string(),
                " Do you want to proceed?".to_string(),
                " ❯ 1. Yes".to_string(),
                "   2. No, and tell Claude what to do differently (esc)".to_string(),
            ],
            4,
            3,
        )
    }

    #[test]
    fn a_busy_screen_passes_the_busy_arm_and_fails_input_prompt_ready() {
        let s = busy_turn();
        assert_eq!(busy_prompt_accepts_input(&s), Ok(()));
        let why = input_prompt_ready(&s).unwrap_err();
        assert!(why.contains("idle"), "refused for the idle check: {why}");
    }

    /// The REAL busy shape (Claude Code 2.1.306): the marker on the bottom
    /// status line, not the spinner line, and the cursor on an empty `❯` row.
    #[test]
    fn the_real_2_1_306_busy_screens_pass_the_busy_arm_and_fail_the_idle_one() {
        use super::probe_fixtures::{screen, BUSY_STREAMING, BUSY_TOOL_CALL};
        for (name, raw) in [("tool call", BUSY_TOOL_CALL), ("streaming", BUSY_STREAMING)] {
            let s = screen(raw);
            assert_eq!(s.lines.len(), 71, "{name}: the probe's 71-row grid");
            assert!(
                s.lines[68].starts_with('❯'),
                "{name}: the cursor row is the input row"
            );
            let marker_rows: Vec<usize> = s
                .lines
                .iter()
                .enumerate()
                .filter(|(_, l)| l.contains("esc to interrupt"))
                .map(|(i, _)| i)
                .collect();
            assert_eq!(
                marker_rows,
                [70],
                "{name}: the busy marker is on the bottom status line only"
            );
            let spinner = s
                .lines
                .iter()
                .find(|l| l.contains('…'))
                .expect("a spinner line");
            assert!(!spinner.contains("esc to interrupt"), "{name}: {spinner}");
            assert!(shows_busy_marker(&s), "{name}");
            assert_eq!(busy_prompt_accepts_input(&s), Ok(()), "{name}");
            assert!(input_prompt_ready(&s).is_err(), "{name}: not idle");
            assert!(
                exit_prompt_ready(&s).is_err(),
                "{name}: never /exit a busy turn"
            );
        }
    }

    /// After one message is queued the input row reads `Press up to edit
    /// queued messages`: the busy arm refuses a second paste until the turn
    /// ends.
    #[test]
    fn a_queued_message_line_refuses_a_second_busy_paste() {
        use super::probe_fixtures::{screen, BUSY_QUEUED};
        let s = screen(BUSY_QUEUED);
        assert!(s.lines[68].contains("Press up to edit queued messages"));
        assert!(shows_busy_marker(&s));
        let why = busy_prompt_accepts_input(&s).unwrap_err();
        assert!(
            why.contains("not the empty-prompt placeholder"),
            "refused for the queued line: {why}"
        );
        // Wherever the cursor sits on that row, it is refused.
        let mut end = s.clone();
        end.cursor_col = 34;
        assert!(busy_prompt_accepts_input(&end).is_err());
        assert!(input_prompt_ready(&s).is_err());
    }

    /// A marker the idle predicate cannot see row by row — wrapped across two
    /// rows on a narrow pane, or painted with a non-breaking space — is still
    /// the busy arm's alone: the idle arms refuse it, so the arms never overlap.
    #[test]
    fn a_marker_only_the_busy_arm_can_see_is_refused_by_the_idle_arms() {
        let wrapped = {
            let mut s = empty_prompt();
            s.lines
                .push("  ⏵⏵ bypass permissions on · 1 shell · esc to".to_string());
            s.lines.push("  interrupt · ↓ to manage".to_string());
            s
        };
        let nbsp = {
            let mut s = empty_prompt();
            s.lines
                .push("  ⏵⏵ bypass permissions on · esc\u{a0}to interrupt".to_string());
            s
        };
        for (name, s) in [("wrapped", wrapped), ("nbsp", nbsp)] {
            assert!(shows_busy_marker(&s), "{name}: the busy arm sees it");
            let why = input_prompt_ready(&s).unwrap_err();
            assert!(why.contains("busy marker"), "{name}: {why}");
            assert!(exit_prompt_ready(&s).is_err(), "{name}: never /exit");
        }
    }

    #[test]
    fn a_busy_screen_with_a_selected_numbered_choice_fails_both_arms() {
        let s = busy_turn_with_a_selected_choice();
        let busy = busy_prompt_accepts_input(&s).unwrap_err();
        assert!(busy.contains("numbered choice"), "busy arm: {busy}");
        assert!(input_prompt_ready(&s).is_err());
    }

    #[test]
    fn the_busy_arm_keeps_every_screen_check_but_the_idle_one() {
        // An idle screen is NOT the busy arm's: no busy marker.
        let idle = busy_prompt_accepts_input(&empty_prompt()).unwrap_err();
        assert!(idle.contains("busy marker"), "{idle}");
        // A half-typed prompt during a turn: the operator's draft.
        let mut draft = busy_turn();
        draft.lines[3] = "❯\u{a0}half a thought".to_string();
        draft.cursor_col = 16;
        assert!(busy_prompt_accepts_input(&draft).is_err());
        // Cursor parked at the input start over typed text is refused too.
        draft.cursor_col = 2;
        assert!(busy_prompt_accepts_input(&draft).is_err());
        // Dialog chrome above the cursor during a turn.
        let mut chrome = busy_turn();
        chrome.lines[1] = "  Enter to confirm · Esc to cancel".to_string();
        assert!(busy_prompt_accepts_input(&chrome).is_err());
        // No `❯` on the cursor row: the cursor is up in streaming output.
        let mut streaming = busy_turn();
        streaming.cursor_row = 0;
        assert!(busy_prompt_accepts_input(&streaming).is_err());
    }

    #[test]
    fn the_empty_prompt_placeholder_is_ready() {
        assert_eq!(exit_prompt_ready(&empty_prompt()), Ok(()));
        // A bare prompt with no placeholder, as older builds render it.
        let bare = screen(vec!["done.".into(), "❯ ".into()], 1, 2);
        assert_eq!(exit_prompt_ready(&bare), Ok(()));
        // After Ctrl-U the transcript row above the box reads a hint; it is
        // above the input box, so it is not scanned.
        let mut cleared = empty_prompt();
        cleared.lines[0] = format!("{}Ctrl+Y to paste deleted text", " ".repeat(90));
        assert_eq!(exit_prompt_ready(&cleared), Ok(()));
    }

    #[test]
    fn an_unsent_draft_is_refused() {
        let why = exit_prompt_ready(&draft_prompt()).unwrap_err();
        assert!(why.contains("unsent text"), "{why}");
        // Even with the cursor moved back to the input start, draft text that
        // is not the placeholder is refused.
        let mut home = draft_prompt();
        home.cursor_col = 2;
        let why = exit_prompt_ready(&home).unwrap_err();
        assert!(why.contains("not the empty-prompt placeholder"), "{why}");
    }

    /// An idle prompt holding Claude Code's ghost text — a prompt suggestion
    /// — with each character's DIM attribute as `dim` says, cursor at the
    /// input start.
    fn suggestion_prompt(text: &str, dim: impl Fn(usize, char) -> bool) -> ScreenText {
        let row = format!("❯\u{a0}{text}");
        let mask = row.chars().enumerate().map(|(i, c)| dim(i, c)).collect();
        let mut s = screen(
            vec![
                "● Compacted while idle, before the prompt cache expired · turn off with \"idleCompaction\": false in settings.json".to_string(),
                edge(),
                row,
                edge(),
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
            ],
            2,
            2,
        );
        s.cursor_row_dim = Some(mask);
        s
    }

    #[test]
    fn dim_ghost_text_on_the_input_line_is_empty() {
        // Wholly dim after the marker: a suggestion, not a draft.
        for text in ["_(No suggestion.)_", "run the land_seam tests now"] {
            let s = suggestion_prompt(text, |i, _| i >= 2);
            assert_eq!(exit_prompt_ready(&s), Ok(()), "{text}");
            // A paste is submitted with no echo check, so the paste arm keeps
            // treating a suggestion as text: a lost paste must not let its CR
            // submit the suggestion.
            assert!(input_prompt_ready(&s).is_err(), "{text}");
        }
        // The marker and separator need not be dim; trailing blank cells past
        // the trimmed text are ignored.
        let mut s = suggestion_prompt("run the tests", |i, _| i >= 2);
        s.cursor_row_dim.as_mut().unwrap().extend([false; 20]);
        assert_eq!(exit_prompt_ready(&s), Ok(()));
    }

    #[test]
    fn typed_text_on_the_input_line_is_a_draft_whatever_else_is_dim() {
        // Typed input is painted normal: refused, even at the input start.
        let typed = suggestion_prompt("run the tests now", |_, _| false);
        let why = exit_prompt_ready(&typed).unwrap_err();
        assert!(why.contains("not the empty-prompt placeholder"), "{why}");
        assert!(input_prompt_ready(&typed).is_err());
        // A typed prefix followed by dim completion ghost text: one normal
        // character is enough to refuse.
        let mixed = suggestion_prompt("run the tests now", |i, _| i >= 5);
        assert!(exit_prompt_ready(&mixed).is_err());
        // Attributes unknown (a text-only screen): refused, as before.
        let mut unknown = suggestion_prompt("run the tests now", |_, _| true);
        unknown.cursor_row_dim = None;
        assert!(exit_prompt_ready(&unknown).is_err());
        // A mask shorter than the text leaves the tail unknown: refused.
        let mut short = suggestion_prompt("run the tests now", |_, _| true);
        short.cursor_row_dim.as_mut().unwrap().truncate(6);
        assert!(exit_prompt_ready(&short).is_err());
    }

    #[test]
    fn a_permission_dialog_is_refused() {
        let why = exit_prompt_ready(&permission_dialog()).unwrap_err();
        assert!(why.contains("numbered choice"), "{why}");
        // The same dialog with the cursor parked on a plain `❯` row below it.
        let mut parked = permission_dialog();
        parked.lines.push("❯ ".to_string());
        parked.cursor_row = 6;
        parked.cursor_col = 2;
        assert!(exit_prompt_ready(&parked).is_err());
    }

    #[test]
    fn dialog_markers_inside_the_input_box_region_are_refused() {
        let mut s = empty_prompt();
        s.lines[4] = "  Enter to confirm · Esc to cancel".to_string();
        let why = exit_prompt_ready(&s).unwrap_err();
        assert!(why.contains("dialog marker"), "{why}");
    }

    #[test]
    fn numbered_output_above_the_input_box_is_not_a_dialog() {
        let mut s = empty_prompt();
        s.lines[0] = "1. First, run the tests".to_string();
        assert_eq!(exit_prompt_ready(&s), Ok(()));
    }

    /// A dialog marker ABOVE the input box's top edge is still caught.
    ///
    /// The box edge renders one or two rows above the cursor, so keying the
    /// scan's start on it alone truncated the scan to almost nothing and left
    /// anything higher unread. The marker scan now always reaches
    /// `DIALOG_SCAN_ROWS` above the cursor as well, so the guard depends on the
    /// dialog markers rather than on a two-row layout assumption.
    #[test]
    fn a_dialog_marker_above_the_box_edge_is_still_caught() {
        let mut s = empty_prompt();
        // row 1 is the box edge, row 2 the prompt/cursor — so row 0 is above
        // the edge and was previously never scanned.
        s.lines[0] = " Do you want to proceed?".to_string();
        let why = exit_prompt_ready(&s).unwrap_err();
        assert!(why.contains("dialog marker"), "{why}");
        assert!(why.contains("row 0"), "{why}");
    }

    /// The Ctrl-U recovery only fires while the line holds our own text.
    #[test]
    fn only_our_own_exit_text_may_be_cleared() {
        // Fully echoed, and partially echoed — both ours.
        assert!(input_is_only_our_exit_text(&echoed_prompt()));
        let mut partial = echoed_prompt();
        partial.lines[3] = "❯\u{a0}/exi".to_string();
        assert!(input_is_only_our_exit_text(&partial));

        // The operator's own draft is NOT ours to clear.
        assert!(!input_is_only_our_exit_text(&draft_prompt()));

        // Our text with theirs appended is not ours either — Ctrl-U would take
        // both.
        let mut mixed = echoed_prompt();
        mixed.lines[3] = "❯\u{a0}/exit and then some".to_string();
        assert!(!input_is_only_our_exit_text(&mixed));

        // An empty prompt has nothing of ours to clear.
        assert!(!input_is_only_our_exit_text(&empty_prompt()));
    }

    #[test]
    fn a_working_screen_or_a_missing_prompt_is_refused() {
        let mut working = empty_prompt();
        working.lines[0] = "✻ Compiling… (esc to interrupt)".to_string();
        assert!(exit_prompt_ready(&working).is_err());
        let mut elsewhere = empty_prompt();
        elsewhere.cursor_row = 4;
        let why = exit_prompt_ready(&elsewhere).unwrap_err();
        assert!(why.contains("no `❯` input prompt"), "{why}");
    }

    /// Claude Code's idle `/clear to save N tokens · …` footer carries the
    /// `tokens ·` working-indicator text. A finished pane showing it is ready
    /// for `/exit`; a dialog showing it is still refused.
    #[test]
    fn the_clear_hint_footer_is_ready_and_a_dialog_under_it_is_not() {
        let hint = "  new task? /clear to save 320.4k tokens · Checking for updates";
        let mut above_box = empty_prompt();
        above_box.lines[0] = hint.to_string();
        assert_eq!(exit_prompt_ready(&above_box), Ok(()));
        let mut below_box = empty_prompt();
        below_box.lines[4] = hint.to_string();
        assert_eq!(exit_prompt_ready(&below_box), Ok(()));
        assert_eq!(input_prompt_ready(&below_box), Ok(()));

        let mut dialog = permission_dialog();
        dialog.lines.insert(0, hint.to_string());
        dialog.cursor_row += 1;
        // Refused AS A DIALOG — not as "does not look idle", which is what the
        // hint alone produced before it was masked.
        for why in [
            exit_prompt_ready(&dialog).unwrap_err(),
            input_prompt_ready(&dialog).unwrap_err(),
        ] {
            assert!(why.contains("numbered choice"), "{why}");
        }
    }

    #[test]
    fn echo_detection() {
        assert!(exit_echoed(&echoed_prompt()));
        assert!(!exit_echoed(&empty_prompt()));
        assert!(!exit_echoed(&draft_prompt()));
        let mut early = echoed_prompt();
        early.cursor_col = 5;
        assert!(!exit_echoed(&early), "cursor not after the echo");
        let mut prefixed = echoed_prompt();
        prefixed.lines[3] = "❯\u{a0}draft/exit".to_string();
        prefixed.cursor_col = 12;
        assert!(!exit_echoed(&prefixed));
    }

    // ---- process probe ------------------------------------------------------

    /// root 100 (shell) -> 200 (claude) ; unrelated 300 ; optional extras.
    fn snapshot(entries: &[(u32, u32, &str, i64)]) -> ProcessSnapshot {
        // A live read.
        let mut snap = ProcessSnapshot {
            stale: false,
            ..ProcessSnapshot::default()
        };
        for &(pid, ppid, name, started) in entries {
            snap.parent_map.entry(ppid).or_default().push(pid);
            snap.creation_times.insert(pid, started);
            snap.names.insert(pid, name.to_string());
        }
        snap
    }

    fn id(pid: u32, started_at: i64) -> ProcIdentity {
        ProcIdentity { pid, started_at }
    }

    #[tokio::test]
    async fn a_pane_without_a_local_pid_is_unreadable() {
        assert!(matches!(
            probe_claude_under(None, vec![]).await,
            ClaudeProbe::Unreadable(_)
        ));
    }

    #[test]
    fn an_empty_process_table_is_unreadable() {
        assert!(matches!(
            probe_from_snapshot(
                100,
                &ProcessSnapshot::default(),
                &[id(200, 5)],
                &RegistryWitness::naming(&[])
            ),
            ClaudeProbe::Unreadable(_)
        ));
    }

    /// A stale table (the last good one, after a failed read) is not evidence
    /// that `claude` is gone: closing the tab on it could end a live session.
    #[test]
    fn a_stale_process_table_is_unreadable() {
        let mut stale = snapshot(&[(100, 1, "bash", 10)]);
        stale.stale = true;
        assert!(matches!(
            probe_from_snapshot(100, &stale, &[id(200, 20)], &RegistryWitness::naming(&[])),
            ClaudeProbe::Unreadable(_)
        ));
    }

    #[test]
    fn probe_reports_subtree_claude_children_and_tracked_liveness() {
        let snap = snapshot(&[
            (100, 1, "bash", 10),
            (200, 100, "claude", 20),
            (210, 200, "node", 21),
            (300, 1, "sshd", 5),
        ]);
        let ClaudeProbe::Readable(view) =
            probe_from_snapshot(100, &snap, &[id(200, 20)], &RegistryWitness::naming(&[]))
        else {
            panic!("readable");
        };
        assert_eq!(view.subtree_claude, vec![id(200, 20)]);
        assert_eq!(view.top_level_children, 1);
        assert_eq!(view.tracked_alive, vec![id(200, 20)]);
    }

    /// The root half of the answer comes from the same snapshot as the claude
    /// half: the root's own image, and every process under it at any depth.
    #[test]
    fn probe_reports_the_root_image_and_every_descendant() {
        // An npm-installed claude: `node … cli.js` under the shell, which
        // `is_claude_image` does not count — the descendants still do.
        let busy = snapshot(&[
            (100, 1, "bash", 10),
            (200, 100, "node", 20),
            (210, 200, "rg", 21),
            (300, 1, "sshd", 5),
        ]);
        let ClaudeProbe::Readable(view) =
            probe_from_snapshot(100, &busy, &[], &RegistryWitness::naming(&[]))
        else {
            panic!("readable");
        };
        assert!(view.subtree_claude.is_empty());
        assert_eq!(
            view.root,
            PaneRoot {
                image: Some("bash".to_string()),
                descendants: 2,
            }
        );

        // A bare shell at its prompt: the root is the shell, nothing under it.
        let idle = snapshot(&[(100, 1, "pwsh.exe", 10), (300, 1, "sshd", 5)]);
        let ClaudeProbe::Readable(view) =
            probe_from_snapshot(100, &idle, &[], &RegistryWitness::naming(&[]))
        else {
            panic!("readable");
        };
        assert_eq!(
            view.root,
            PaneRoot {
                image: Some("pwsh.exe".to_string()),
                descendants: 0,
            }
        );

        // A root pid the table does not hold has no image to report.
        let ClaudeProbe::Readable(view) =
            probe_from_snapshot(4242, &idle, &[], &RegistryWitness::naming(&[]))
        else {
            panic!("readable");
        };
        assert_eq!(view.root, PaneRoot::default());
    }

    #[test]
    fn a_claude_gone_from_the_subtree_but_alive_elsewhere_is_still_alive() {
        // Re-parented to init (pid 1) while still running.
        let snap = snapshot(&[(100, 1, "bash", 10), (200, 1, "claude", 20)]);
        let ClaudeProbe::Readable(view) =
            probe_from_snapshot(100, &snap, &[id(200, 20)], &RegistryWitness::naming(&[]))
        else {
            panic!("readable");
        };
        assert!(view.subtree_claude.is_empty());
        assert_eq!(view.tracked_alive, vec![id(200, 20)]);
    }

    #[test]
    fn a_reused_pid_is_not_the_original_process() {
        let snap = snapshot(&[(100, 1, "bash", 10), (200, 1, "vim", 99)]);
        assert!(!alive_in(&snap, id(200, 20)));
        // Unknown start time on either side cannot rule the process out.
        assert!(alive_in(&snap, id(200, 0)));
        let mut unknown = snapshot(&[(100, 1, "bash", 10), (200, 1, "vim", 99)]);
        unknown.creation_times.insert(200, 0);
        assert!(alive_in(&unknown, id(200, 20)));
        assert!(!alive_in(&snap, id(4242, 20)));
    }

    // ---- child exemptions (plan 2026-11-08-wind-down-exempts-proven-strays-
    //      from-graceful-exit-child-refusal) ------------------------------------

    /// root 100 (shell) -> 200 (claude) -> each of `children` ; unrelated 300.
    fn claude_with_children(children: &[u32]) -> ProcessSnapshot {
        let mut entries = vec![
            (100, 1, "bash", 10),
            (200, 100, "claude", 20),
            (300, 1, "sshd", 5),
        ];
        entries.extend(children.iter().map(|&pid| (pid, 200, "bash", 30)));
        snapshot(&entries)
    }

    fn view_of(probe: ClaudeProbe) -> PaneProcesses {
        match probe {
            ClaudeProbe::Readable(view) => view,
            ClaudeProbe::Unreadable(why) => panic!("unreadable: {why}"),
        }
    }

    fn set(pids: &[u32]) -> BTreeSet<u32> {
        pids.iter().copied().collect()
    }

    #[test]
    fn an_admitted_only_child_is_not_counted_and_is_named() {
        let snap = claude_with_children(&[210]);
        let view = view_of(probe_from_snapshot_exempting(
            100,
            &snap,
            &[],
            &RegistryWitness::naming(&[]),
            &set(&[210]),
        ));
        assert_eq!(view.top_level_children, 0);
        assert_eq!(view.exempted_children, vec![210]);
        assert_eq!(view.subtree_claude, vec![id(200, 20)]);
    }

    #[test]
    fn an_admitted_child_beside_a_real_one_still_leaves_one_counted() {
        let snap = claude_with_children(&[211, 210]);
        let view = view_of(probe_from_snapshot_exempting(
            100,
            &snap,
            &[],
            &RegistryWitness::naming(&[]),
            &set(&[210]),
        ));
        assert_eq!(view.top_level_children, 1);
        assert_eq!(view.exempted_children, vec![210]);
    }

    #[test]
    fn nothing_admitted_counts_every_child_as_before() {
        let snap = claude_with_children(&[210, 211]);
        let exempting = view_of(probe_from_snapshot_exempting(
            100,
            &snap,
            &[id(200, 20)],
            &RegistryWitness::naming(&[]),
            &BTreeSet::new(),
        ));
        assert_eq!(exempting.top_level_children, 2);
        assert!(exempting.exempted_children.is_empty());
        assert_eq!(
            probe_from_snapshot(100, &snap, &[id(200, 20)], &RegistryWitness::naming(&[])),
            ClaudeProbe::Readable(exempting),
            "the unexempting probe is the exempting one with an empty set"
        );
    }

    #[test]
    fn an_admitted_pid_that_is_not_a_direct_child_changes_nothing() {
        // 210 is a child of claude; 220 is ITS child (a grandchild of claude);
        // 300 is unrelated; 200 is the claude itself.
        let mut snap = claude_with_children(&[210]);
        snap.parent_map.entry(210).or_default().push(220);
        snap.creation_times.insert(220, 31);
        snap.names.insert(220, "sleep".to_string());
        let view = view_of(probe_from_snapshot_exempting(
            100,
            &snap,
            &[],
            &RegistryWitness::naming(&[]),
            &set(&[220, 300, 200, 100]),
        ));
        assert_eq!(view.top_level_children, 1);
        assert!(view.exempted_children.is_empty());
    }

    #[tokio::test]
    async fn exemptions_admit_only_a_direct_child_they_name() {
        let exempt = ChildExemptions(vec![
            ChildExemption::AdmitForTest(210),
            ChildExemption::AdmitForTest(999),
        ]);
        assert_eq!(exempt.admitted(None, &[210, 211]).await, set(&[210]));
        assert!(ChildExemptions::none()
            .admitted(None, &[210])
            .await
            .is_empty());
        assert!(ChildExemptions::none().is_empty());
        // A recorded stray whose pid is not among the children is not
        // admitted. (This pid could not re-prove either; the live twin in
        // `stray_wait`'s `reprove_keeps_only_…` test uses one that would.)
        let stray = crate::session::stray_wait::RecordedStray {
            pid: 4_000_000_002,
            start: 1,
            argv: vec!["bash".to_string()],
            class: "a".to_string(),
        };
        let strays = ChildExemptions::from_strays(vec![stray.clone()]);
        assert!(!strays.is_empty());
        assert_eq!(
            strays,
            ChildExemptions(vec![ChildExemption::ProvenStray(stray)])
        );
        assert!(strays.admitted(None, &[210, 211]).await.is_empty());
        assert!(ChildExemptions::from_strays(Vec::new()).is_empty());
    }

    /// Phase 2b: the shim class is a policy, not a pid — it admits nothing it is
    /// not asked about, and nothing at all when there is no top-level `claude`
    /// to judge, or no real process behind the pid.
    #[tokio::test]
    async fn the_shim_class_admits_nothing_it_cannot_judge() {
        let shim = ChildExemptions::none().with_shim_or_pump();
        assert!(!shim.is_empty());
        assert_eq!(shim, ChildExemptions(vec![ChildExemption::ShimOrPump]));
        assert_eq!(shim.clone().with_shim_or_pump(), shim, "added once");
        assert!(shim.admitted(None, &[210, 211]).await.is_empty());
        assert!(shim.admitted(Some(4_000_000_005), &[210]).await.is_empty());
        // It composes with the other classes.
        let mixed =
            ChildExemptions::for_test(vec![ChildExemption::AdmitForTest(210)]).with_shim_or_pump();
        assert_eq!(mixed.admitted(None, &[210, 211]).await, set(&[210]));
    }

    /// A probe over the PURE exempting probe: the first call reads `first`
    /// with `admitted` applied (the one exemption-bearing call); every later
    /// call reads a table with no claude in it.
    fn exempting_probe(
        first: ProcessSnapshot,
        admitted: BTreeSet<u32>,
        log: Log,
    ) -> impl FnMut(Vec<ProcIdentity>) -> std::future::Ready<ClaudeProbe> {
        let mut calls = 0usize;
        let gone = snapshot(&[(100, 1, "bash", 10), (300, 1, "sshd", 5)]);
        move |tracked| {
            calls += 1;
            log.lock()
                .unwrap()
                .push(format!("probe(tracked={})", tracked.len()));
            std::future::ready(if calls == 1 {
                probe_from_snapshot_exempting(
                    100,
                    &first,
                    &tracked,
                    &RegistryWitness::naming(&[]),
                    &admitted,
                )
            } else {
                probe_from_snapshot(100, &gone, &tracked, &RegistryWitness::naming(&[]))
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_claude_whose_only_child_is_an_admitted_stray_passes_the_child_gate() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            exempting_probe(claude_with_children(&[210]), set(&[210]), log.clone()),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert!(
            matches!(outcome, GracefulExitOutcome::Exited { ref claude_pids, .. } if *claude_pids == vec![200]),
            "{outcome:?}"
        );
        assert_eq!(pane.typed.lock().unwrap().as_slice(), b"/exit\r");
        let log = entries(&log);
        assert_eq!(
            &log[..3],
            ["probe(tracked=0)", "write:\"/exit\"", "write:\"\\r\""]
        );
        assert_eq!(log.last().map(String::as_str), Some("close"));
    }

    /// The same stray-only pane at a screen that is not ready: the child gate
    /// is passed, and it is the SCREEN check that refuses, typing nothing.
    #[tokio::test(start_paused = true)]
    async fn past_the_child_gate_the_screen_check_still_decides() {
        let log: Log = Arc::default();
        let pane = FakePane::new(draft_prompt(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            exempting_probe(claude_with_children(&[210]), set(&[210]), log.clone()),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        match &outcome {
            GracefulExitOutcome::Refused { reason, .. } => {
                assert!(reason.contains("not at an empty prompt"), "{reason}")
            }
            other => panic!("expected the screen refusal, got {other:?}"),
        }
        assert!(pane.typed.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_child_that_is_not_admitted_still_refuses_and_writes_nothing() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            exempting_probe(claude_with_children(&[210, 211]), set(&[210]), log.clone()),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert_eq!(
            outcome,
            GracefulExitOutcome::Refused {
                reason: "the claude process has 1 child process(es) attached; 1 proven stray \
                         wait loop(s) not counted: [210]"
                    .to_string(),
                claude_pids: vec![200],
            }
        );
        assert!(
            pane.typed.lock().unwrap().is_empty(),
            "typed into a live claude"
        );
        assert_eq!(entries(&log), vec!["probe(tracked=0)"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_admitted_stray_does_not_get_past_a_missing_authority() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            exempting_probe(claude_with_children(&[210]), set(&[210]), log.clone()),
            recording_close(log.clone()),
            timing(),
            None,
        )
        .await;
        assert_eq!(
            outcome,
            GracefulExitOutcome::NoCloseAuthority {
                claude_pids: vec![200]
            }
        );
        assert!(pane.typed.lock().unwrap().is_empty());
        assert_eq!(entries(&log), vec!["probe(tracked=0)"]);
    }

    /// The scripted table applies exemptions only to a pane that registered
    /// its children, and only through the exempting probe.
    #[tokio::test]
    async fn a_scripted_pane_with_children_applies_exemptions() {
        let pane = fake_process_table::register_with_children(
            PaneProcesses {
                subtree_claude: vec![CLAUDE],
                top_level_children: 0,
                exempted_children: Vec::new(),
                tracked_alive: Vec::new(),
                root: PaneRoot::default(),
                session: None,
            },
            vec![77, 78],
        );
        let root = Some(pane.root_pid);
        let counted = view_of(probe_claude_under(root, Vec::new()).await);
        assert_eq!(counted.top_level_children, 2);
        assert!(counted.exempted_children.is_empty());
        let exempt = ChildExemptions(vec![ChildExemption::AdmitForTest(78)]);
        let exempted = view_of(probe_claude_under_exempting(root, Vec::new(), &exempt).await);
        assert_eq!(exempted.top_level_children, 1);
        assert_eq!(exempted.exempted_children, vec![78]);
    }

    // ---- the registry witness (R0c-2) -----------------------------------------

    /// The pid of the `node` process an npm-installed Claude Code runs as.
    const NODE: u32 = 7_001;

    /// No `/proc` entry for a scripted pid: every record identity check falls
    /// to `startedAt`.
    fn no_kernel(_: u32) -> Option<String> {
        None
    }

    /// A Claude Code config dir `root/name` whose `sessions/` holds `records`
    /// (pid → file body).
    fn config_dir(root: &Path, name: &str, records: &[(u32, String)]) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        for (pid, body) in records {
            std::fs::write(dir.join("sessions").join(format!("{pid}.json")), body).unwrap();
        }
        dir
    }

    /// The record Claude Code writes for a process that began at `started_s`
    /// (epoch seconds): `startedAt` one second later, inside the +0.9 s to
    /// +78 s lag `claude_activity::START_LEAD_MS` documents as measured.
    fn npm_record(pid: u32, started_s: i64) -> String {
        npm_record_stamped(pid, started_s * 1000 + 1_000)
    }

    /// The same record with an explicit `startedAt` (epoch millis).
    fn npm_record_stamped(pid: u32, started_at_ms: i64) -> String {
        format!(
            r#"{{"pid":{pid},"sessionId":"npm-session","status":"idle","startedAt":{started_at_ms}}}"#
        )
    }

    /// A pane whose shell runs one `node` process — an npm-installed
    /// `claude`, when a record in `config_dirs` names it — as a scripted table
    /// the production derivation runs over.
    fn node_pane(
        config_dirs: Vec<PathBuf>,
        proc_start: fn(u32) -> Option<String>,
    ) -> fake_process_table::FakePane {
        fake_process_table::register_table(|root| fake_process_table::ScriptedTable {
            snapshot: snapshot(&[(root, 1, "bash", 10), (NODE, root, "node", 20)]),
            config_dirs,
            proc_start,
        })
    }

    /// The probe reads a pid that a Claude Code registry record names as
    /// `live`, whatever its image: an npm-installed Claude Code runs as `node
    /// … cli.js`. Without the record the very same pane reads `absent` — the
    /// image witness's own recorded limit (runner#2398), which this witness
    /// exists to close.
    #[tokio::test]
    async fn a_pid_with_a_registry_record_reads_live_whatever_its_image() {
        let root = tempfile::tempdir().unwrap();
        let recorded = config_dir(root.path(), ".claude-npm", &[(NODE, npm_record(NODE, 20))]);
        let pane = node_pane(vec![recorded], no_kernel);
        assert_probe_eq!(
            probe_claude_under(Some(pane.root_pid), vec![]).await,
            readable(&[id(NODE, 20)], 0, &[]),
            "a registry-named `node` is a live claude"
        );

        let unrecorded = config_dir(root.path(), ".claude-other", &[]);
        let bare = node_pane(vec![unrecorded], no_kernel);
        assert_probe_eq!(
            probe_claude_under(Some(bare.root_pid), vec![]).await,
            readable(&[], 0, &[]),
            "a `node` no record names is judged by its image"
        );
    }

    /// The child-gate exemptions reach the REAL look's derivation: a pane
    /// whose top-level `claude` is a registry-named `node` (an npm-installed
    /// Claude Code) with one direct child. Admitted, the child is left out of
    /// the count and named; with no exemption it counts. The top-level
    /// `claude` here is known only to the registry, so the children the
    /// exemptions are asked about must come from the registry-aware
    /// derivation, not the image alone.
    #[tokio::test]
    async fn exemptions_reach_a_registry_named_claudes_children_through_the_real_look() {
        const CHILD: u32 = 7_101;
        let root = tempfile::tempdir().unwrap();
        let recorded = config_dir(root.path(), ".claude-npm", &[(NODE, npm_record(NODE, 20))]);
        let pane = fake_process_table::register_table(|r| fake_process_table::ScriptedTable {
            snapshot: snapshot(&[
                (r, 1, "bash", 10),
                (NODE, r, "node", 20),
                (CHILD, NODE, "bash", 30),
            ]),
            config_dirs: vec![recorded],
            proc_start: no_kernel,
        });
        let root_pid = Some(pane.root_pid);

        let exempted = view_of(
            probe_claude_under_exempting(
                root_pid,
                Vec::new(),
                &ChildExemptions::admit_for_test(CHILD),
            )
            .await,
        );
        assert_eq!(exempted.subtree_claude, vec![id(NODE, 20)]);
        assert_eq!(exempted.exempted_children, vec![CHILD]);
        assert_eq!(exempted.top_level_children, 0);

        let counted = view_of(probe_claude_under(root_pid, Vec::new()).await);
        assert_eq!(counted.subtree_claude, vec![id(NODE, 20)]);
        assert!(counted.exempted_children.is_empty());
        assert_eq!(counted.top_level_children, 1);
    }

    // ---- a finished tab's close: only a session at work counts ---------------

    /// The tab's own `claude`.
    const OWN: u32 = 7_201;
    /// Claude Code's search helper: the image `claude`, a child of the tab's
    /// own, no session record.
    const HELPER: u32 = 7_202;
    /// The coord-mcp shim's shell under the tab's own `claude`.
    const SHIM: u32 = 7_203;

    /// A session record of `pid`, begun at `started_s`, whose status is
    /// `status`.
    fn session_record(pid: u32, started_s: i64, session: &str, status: &str) -> (u32, String) {
        let started_at = started_s * 1000 + 1_000;
        (
            pid,
            format!(
                r#"{{"pid":{pid},"sessionId":"{session}","status":"{status}","startedAt":{started_at}}}"#
            ),
        )
    }

    /// The tab of a session as a current Claude Code leaves it: its own
    /// `claude` is the pane's root process's child, with an MCP shim and the
    /// search helper beside it. `records` are the session records there are.
    fn session_pane(root: &Path, records: &[(u32, String)]) -> fake_process_table::FakePane {
        let recorded = config_dir(root, ".claude-one", records);
        fake_process_table::register_table(|r| fake_process_table::ScriptedTable {
            snapshot: snapshot(&[
                (r, 1, "bash", 10),
                (OWN, r, "claude.exe", 20),
                (SHIM, OWN, "cmd.exe", 30),
                (HELPER, OWN, "claude.exe", 31),
            ]),
            config_dirs: vec![recorded],
            proc_start: no_kernel,
        })
    }

    async fn probe_for_an_idle_session(
        pane: &fake_process_table::FakePane,
        transcript_ended: bool,
    ) -> PaneProcesses {
        view_of(
            probe_claude_under_exempting(
                Some(pane.root_pid),
                Vec::new(),
                &ChildExemptions::of_an_idle_session(transcript_ended),
            )
            .await,
        )
    }

    /// The case that kept nearly every finished tab open: the shim and the
    /// search helper of an idle session count for nothing, while every other
    /// caller still reads two `claude` and two children.
    #[tokio::test]
    async fn nothing_an_idle_session_leaves_running_counts() {
        let root = tempfile::tempdir().unwrap();
        let pane = session_pane(root.path(), &[session_record(OWN, 20, "s", "idle")]);

        let asked = probe_for_an_idle_session(&pane, false).await;
        assert_eq!(asked.session, Some(SessionReading::Idle));
        assert_eq!(asked.subtree_claude, vec![id(OWN, 20)]);
        assert_eq!(asked.top_level_children, 0);
        assert_eq!(asked.exempted_children, vec![HELPER, SHIM]);

        let not_asked = view_of(probe_claude_under(Some(pane.root_pid), Vec::new()).await);
        assert_eq!(not_asked.session, None);
        assert_eq!(not_asked.subtree_claude, vec![id(OWN, 20), id(HELPER, 31)]);
        assert_eq!(not_asked.top_level_children, 2);
    }

    /// Any other word in the record is work, whatever the transcript says, and
    /// then the children count again.
    #[tokio::test]
    async fn a_session_whose_record_says_anything_but_idle_is_not_idle() {
        for status in ["busy", "shell", "waiting", "a word of a later Claude Code"] {
            let root = tempfile::tempdir().unwrap();
            let pane = session_pane(root.path(), &[session_record(OWN, 20, "s", status)]);
            let view = probe_for_an_idle_session(&pane, true).await;
            assert!(
                matches!(&view.session, Some(SessionReading::NotIdle(why)) if why.contains(status)),
                "{status}: {:?}",
                view.session
            );
            assert_eq!(view.top_level_children, 2, "{status}");
        }
    }

    /// Without a record to go by, the transcript the caller has just read
    /// decides.
    #[tokio::test]
    async fn without_a_record_the_transcript_decides() {
        for records in [
            vec![],
            vec![(OWN, "{ half a rec".to_string())],
            // An earlier process's record, left behind.
            vec![session_record(OWN, -4_000, "s", "idle")],
        ] {
            let root = tempfile::tempdir().unwrap();
            let pane = session_pane(root.path(), &records);
            let ended = probe_for_an_idle_session(&pane, true).await;
            let by_transcript = Some(SessionReading::IdleByItsTranscript);
            assert_eq!(ended.session, by_transcript, "{records:?}");
            assert_eq!(ended.top_level_children, 0, "{records:?}");
            let open = probe_for_an_idle_session(&pane, false).await;
            assert!(
                matches!(open.session, Some(SessionReading::NotIdle(_))),
                "{records:?}"
            );
        }
    }

    /// A further `claude` with a record of its own is a session of its own,
    /// and one whose record cannot be read may be.
    #[tokio::test]
    async fn a_further_claude_with_a_record_of_its_own_still_counts() {
        for other in [
            session_record(HELPER, 31, "other", "idle"),
            (HELPER, "{ half a rec".to_string()),
        ] {
            let root = tempfile::tempdir().unwrap();
            let pane = session_pane(
                root.path(),
                &[session_record(OWN, 20, "s", "idle"), other.clone()],
            );
            let view = probe_for_an_idle_session(&pane, true).await;
            assert_eq!(
                view.subtree_claude,
                vec![id(OWN, 20), id(HELPER, 31)],
                "{other:?}"
            );
        }
    }

    /// Several panes are told apart in one read: a session, a bare shell, a
    /// shell with a program in it, and a pane this look never covered.
    #[tokio::test]
    async fn one_look_reads_several_panes() {
        let root = tempfile::tempdir().unwrap();
        let recorded = config_dir(
            root.path(),
            ".claude-one",
            &[
                session_record(OWN, 20, "s", "shell"),
                session_record(HELPER, 31, "other", "idle"),
            ],
        );
        let table = snapshot(&[
            (100, 1, "bash", 10),
            (OWN, 100, "claude", 20),
            (HELPER, OWN, "claude", 31),
            (200, 1, "bash", 10),
            (400, 1, "powershell.exe", 10),
            (401, 400, "conhost.exe", 10),
            (402, 400, "node.exe", 11),
        ]);
        let look = PaneLook {
            scripted_records: Some(ScriptedRecords {
                config_dirs: vec![recorded],
                proc_start: no_kernel,
            }),
            ..PaneLook::from_parts(&[100, 200, 400], table, RegistryWitness::naming(&[]))
        };
        let panes = look.panes(&[100, 200, 300, 400]).await;
        assert_eq!(
            panes[&100],
            Ok(PaneHolds::Claude(PaneSession {
                own: id(OWN, 20),
                record: Ok(RegistryRecord {
                    status: "shell".to_string(),
                    session_id: Some("s".to_string()),
                }),
                further: vec![HELPER],
                helpers: vec![],
            }))
        );
        assert_eq!(panes[&200], Ok(PaneHolds::NoClaude { program: None }));
        assert!(panes[&300].is_err(), "{:?}", panes[&300]);
        // What the session left running in its shell outlives it there.
        assert_eq!(
            panes[&400],
            Ok(PaneHolds::NoClaude {
                program: Some("node.exe".to_string())
            })
        );
    }

    /// A record caught half written is read once more.
    #[tokio::test]
    async fn a_half_written_record_is_read_a_second_time() {
        static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
        let root = tempfile::tempdir().unwrap();
        let dir = config_dir(root.path(), ".claude-one", &[(OWN, "{ half".to_string())]);
        let path = dir.join("sessions").join(format!("{OWN}.json"));
        let whole = session_record(OWN, 20, "s", "idle").1;
        // The writer ends its write while the reader pauses.
        let writer = std::thread::spawn(move || {
            std::thread::sleep(TORN_RECORD_PAUSE / 2);
            std::fs::write(path, whole).unwrap();
        });
        let records = session_records_with(
            vec![id(OWN, 20)],
            move |_: &[u32]| vec![dir],
            no_kernel,
            REGISTRY_READ_TIMEOUT,
            &IN_FLIGHT,
        )
        .await
        .unwrap();
        writer.join().unwrap();
        assert!(
            matches!(records[&OWN], RecordReading::Parsed(_)),
            "{records:?}"
        );
    }

    /// A pane that holds no `claude` has no session to judge, whatever is asked.
    #[tokio::test]
    async fn a_bare_shell_has_no_session() {
        let pane = fake_process_table::register_table(|r| fake_process_table::ScriptedTable {
            snapshot: snapshot(&[(r, 1, "bash", 10)]),
            config_dirs: vec![],
            proc_start: no_kernel,
        });
        let view = probe_for_an_idle_session(&pane, true).await;
        assert!(view.subtree_claude.is_empty());
        assert_eq!(view.session, None);
    }

    /// A `sessions/` dir that exists and cannot be listed may hold the npm
    /// session's record, so the probe reads UNKNOWN — never `absent`.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unlistable_sessions_dir_reads_unknown_never_absent() {
        let root = tempfile::tempdir().unwrap();
        let hidden = config_dir(root.path(), ".claude-npm", &[(NODE, npm_record(NODE, 20))]);
        let Some(_restore) = claude_activity::unlistable_fixture::unreadable_sessions_dir(&hidden)
        else {
            return;
        };
        let pane = node_pane(vec![hidden], no_kernel);
        match probe_claude_under(Some(pane.root_pid), vec![]).await {
            ClaudeProbe::Unreadable(detail) => {
                assert!(detail.contains("could not be listed"), "{detail}");
            }
            other => panic!("an unlistable registry must read unknown, got {other:?}"),
        }
    }

    /// A `sessions` path that is not a directory is unlistable too, and a
    /// pane whose shell runs a `node` reads UNKNOWN under it. Not gated on the
    /// platform or the user, because unlike a mode-000 dir it is unlistable to
    /// root as well. Measured on Linux; on Windows, where an npm `claude` is
    /// `node.exe`, this test's CI run is the first evidence.
    #[tokio::test]
    async fn a_sessions_path_that_is_not_a_directory_reads_unknown() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".claude-file");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sessions"), "not a directory").unwrap();
        let pane = node_pane(vec![dir], no_kernel);
        assert!(matches!(
            probe_claude_under(Some(pane.root_pid), vec![]).await,
            ClaudeProbe::Unreadable(_)
        ));
    }

    /// A `node` UNDER a native `claude` (an `npx` MCP server, `npm test` run
    /// from its Bash tool) does not blind the pane when the registry cannot
    /// answer: the pane is live through its `claude`, and the `node` already
    /// counts as that `claude`'s child.
    #[tokio::test]
    async fn a_node_under_a_native_claude_does_not_blind_the_pane() {
        const NATIVE: u32 = 7_002;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".claude-file");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sessions"), "not a directory").unwrap();
        let pane = fake_process_table::register_table(|r| fake_process_table::ScriptedTable {
            snapshot: snapshot(&[
                (r, 1, "bash", 10),
                (NATIVE, r, "claude", 20),
                (NODE, NATIVE, "node", 30),
            ]),
            config_dirs: vec![dir],
            proc_start: no_kernel,
        });
        assert_probe_eq!(
            probe_claude_under(Some(pane.root_pid), vec![]).await,
            readable(&[id(NATIVE, 20)], 1, &[])
        );
    }

    /// A record of the live process found in a dir that DID list is a
    /// positive witness even while
    /// another dir cannot be listed: the npm session it names reads `live`,
    /// and the look still says the registry was incomplete.
    #[tokio::test]
    async fn a_record_in_a_listed_dir_decides_beside_an_unlistable_one() {
        let root = tempfile::tempdir().unwrap();
        let recorded = config_dir(root.path(), ".claude-npm", &[(NODE, npm_record(NODE, 20))]);
        let broken = root.path().join(".claude-file");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("sessions"), "not a directory").unwrap();
        let snap = snapshot(&[(100, 1, "bash", 10), (NODE, 100, "node", 20)]);
        let witness = read_registry_witness_with(
            &[100],
            &snap,
            move |_: &[u32]| vec![recorded, broken],
            no_kernel,
            REGISTRY_READ_TIMEOUT,
            &REGISTRY_READS_IN_FLIGHT,
        )
        .await;
        assert!(
            witness
                .incomplete_reason()
                .is_some_and(|why| why.contains("could not be listed")),
            "{witness:?}"
        );
        assert_probe_eq!(
            probe_from_snapshot(100, &snap, &[], &witness),
            readable(&[id(NODE, 20)], 0, &[])
        );
    }

    /// The default config home (`<home>/.claude`) is read when it holds a
    /// `sessions/` dir, even when discovery skipped it (no `projects/` yet),
    /// so the default home's first npm session is seen. Without a `sessions/`
    /// dir, or already listed, it adds nothing.
    #[test]
    fn the_default_home_is_read_when_it_holds_a_sessions_dir() {
        let home = tempfile::tempdir().unwrap();
        let default_home = home.path().join(".claude");
        let other = PathBuf::from("/elsewhere/.claude-x");
        assert_eq!(
            with_default_home(vec![other.clone()], Some(default_home.clone())),
            vec![other.clone()],
            "no sessions/ dir yet: nothing to read"
        );
        std::fs::create_dir_all(default_home.join("sessions")).unwrap();
        assert_eq!(
            with_default_home(vec![other.clone()], Some(default_home.clone())),
            vec![other, default_home.clone()]
        );
        assert_eq!(
            with_default_home(vec![default_home.clone()], Some(default_home.clone())),
            vec![default_home],
            "already discovered: listed once"
        );
        assert!(with_default_home(Vec::new(), None).is_empty());
    }

    /// The read's own wiring, over a temp default home: the default home is
    /// read (its npm record makes the `node` live), and only the JS-runtime
    /// candidate is asked for its own `CLAUDE_CONFIG_DIR` — not the shell, not
    /// the compiler.
    #[tokio::test]
    async fn the_read_wires_the_default_home_and_asks_only_js_runtimes_for_their_dir() {
        let home = tempfile::tempdir().unwrap();
        let default_home = config_dir(home.path(), ".claude", &[(NODE, npm_record(NODE, 20))]);
        let asked: Arc<Mutex<Vec<u32>>> = Arc::default();
        let asked_by_read = Arc::clone(&asked);
        let snap = snapshot(&[
            (100, 1, "bash", 10),
            (NODE, 100, "node", 20),
            (220, 100, "rustc", 22),
        ]);
        let witness = read_registry_witness_over(
            &[100],
            &snap,
            Vec::new,
            move || Some(default_home),
            move |pid| {
                asked_by_read.lock().unwrap().push(pid);
                None
            },
            no_kernel,
        )
        .await;
        assert_probe_eq!(
            probe_from_snapshot(100, &snap, &[], &witness),
            readable(&[id(NODE, 20)], 0, &[]),
            "the default home's record was read"
        );
        assert_eq!(*asked.lock().unwrap(), vec![NODE]);
    }

    /// While another dir cannot be listed, a stale record an EARLIER holder of
    /// the pid left in a dir that did list says nothing about the live
    /// process: its own record may sit in the unlistable dir, so the npm
    /// session reads UNKNOWN, never `absent`.
    #[tokio::test]
    async fn a_reused_record_beside_an_unlistable_dir_reads_unknown() {
        fn kernel_disagrees(_: u32) -> Option<String> {
            Some("500".to_string())
        }
        let root = tempfile::tempdir().unwrap();
        let stale = config_dir(
            root.path(),
            ".claude-a",
            &[(
                NODE,
                format!(r#"{{"pid":{NODE},"sessionId":"old","status":"idle","procStart":"400"}}"#),
            )],
        );
        let broken = root.path().join(".claude-file");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("sessions"), "not a directory").unwrap();
        let pane = node_pane(vec![stale, broken], kernel_disagrees);
        assert!(
            matches!(
                probe_claude_under(Some(pane.root_pid), vec![]).await,
                ClaudeProbe::Unreadable(_)
            ),
            "a reused record must not settle the npm session absent"
        );
    }

    /// Only a candidate whose image could be a JS runtime has its environment
    /// read for its own config dir; a shell or a compiler never wrote a record.
    #[test]
    fn only_js_runtime_candidates_have_their_config_dir_read() {
        let snap = snapshot(&[
            (100, 1, "bash", 10),
            (210, 100, "node", 21),
            (220, 100, "rustc", 22),
            (230, 100, "bun.exe", 23),
        ]);
        let candidates = registry_candidates(&[100], &snap);
        assert_eq!(js_runtime_pids(&candidates, &snap), vec![210, 230]);
    }

    /// A shell running a NATIVE `claude` stays readable — and live — under a
    /// `sessions` dir that cannot be listed: the image settles every process
    /// in the pane, so one bad account dir does not blind the probe to it.
    #[tokio::test]
    async fn a_shell_running_a_native_claude_stays_readable_under_an_unlistable_dir() {
        const NATIVE: u32 = 7_002;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".claude-file");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sessions"), "not a directory").unwrap();
        let pane = fake_process_table::register_table(|r| fake_process_table::ScriptedTable {
            snapshot: snapshot(&[(r, 1, "bash", 10), (NATIVE, r, "claude", 20)]),
            config_dirs: vec![dir],
            proc_start: no_kernel,
        });
        assert_probe_eq!(
            probe_claude_under(Some(pane.root_pid), vec![]).await,
            readable(&[id(NATIVE, 20)], 0, &[])
        );
    }

    /// A record stamped MORE than `START_LAG_MS` after its process began (a
    /// slow start, a startup dialog) is not reuse — a reused pid's stale
    /// record always predates the live process — so the npm session it names
    /// is never read `absent`. It is not proven either, so the pane reads
    /// UNKNOWN.
    #[tokio::test]
    async fn a_late_started_at_never_reads_the_npm_session_absent() {
        let root = tempfile::tempdir().unwrap();
        let six_minutes_late = 20 * 1000 + 6 * 60 * 1000;
        let late = config_dir(
            root.path(),
            ".claude-npm",
            &[(NODE, npm_record_stamped(NODE, six_minutes_late))],
        );
        let pane = node_pane(vec![late], no_kernel);
        match probe_claude_under(Some(pane.root_pid), vec![]).await {
            ClaudeProbe::Unreadable(detail) => {
                assert!(detail.contains("stamped later"), "{detail}");
            }
            other => panic!("a late-stamped record must not read absent, got {other:?}"),
        }
    }

    /// Each JS-runtime candidate's own `CLAUDE_CONFIG_DIR` is read beside the
    /// discovered dirs, so a `node` claude under a home discovery never found
    /// is still seen. A dir already discovered, or reported twice, is listed
    /// once.
    #[test]
    fn each_candidates_own_config_dir_is_read_too() {
        let discovered = vec![PathBuf::from("/home/u/.claude")];
        let env = |pid: u32| match pid {
            10 => Some("/home/u/.claude-work".to_string()),
            11 => Some("/home/u/.claude".to_string()),
            _ => None,
        };
        assert_eq!(
            with_pid_config_dirs(discovered, &[10, 11, 12], env),
            vec![
                PathBuf::from("/home/u/.claude"),
                PathBuf::from("/home/u/.claude-work"),
            ]
        );
    }

    /// `NotFound` is the one genuine absence: an account with no `sessions/`
    /// dir, or no config dir at all, still lets a shell running a `node` that
    /// no record names read `absent` — the one pid an unlistable dir would
    /// leave UNKNOWN.
    #[tokio::test]
    async fn an_absent_sessions_dir_still_reads_a_bare_shell_absent() {
        let root = tempfile::tempdir().unwrap();
        let fresh = root.path().join(".claude-fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        let never = root.path().join(".claude-never-created");
        let pane = fake_process_table::register_table(|r| fake_process_table::ScriptedTable {
            snapshot: snapshot(&[(r, 1, "bash", 10), (NODE, r, "node", 20)]),
            config_dirs: vec![fresh, never],
            proc_start: no_kernel,
        });
        assert_probe_eq!(
            probe_claude_under(Some(pane.root_pid), vec![]).await,
            readable(&[], 0, &[])
        );
    }

    /// A record an EARLIER holder of the pid left behind does not make the
    /// process now holding it a `claude`: by `procStart` against the kernel,
    /// and by `startedAt` against the snapshot where the kernel cannot be read.
    /// The same record does count once the kernel agrees it is this process.
    #[tokio::test]
    async fn a_reused_pids_stale_record_does_not_make_it_live() {
        fn kernel_disagrees(_: u32) -> Option<String> {
            Some("500".to_string())
        }
        fn kernel_agrees(_: u32) -> Option<String> {
            Some("400".to_string())
        }
        let root = tempfile::tempdir().unwrap();
        let stale = config_dir(
            root.path(),
            ".claude-a",
            &[(
                NODE,
                format!(r#"{{"pid":{NODE},"sessionId":"old","status":"idle","procStart":"400"}}"#),
            )],
        );
        let reused = node_pane(vec![stale.clone()], kernel_disagrees);
        assert_probe_eq!(
            probe_claude_under(Some(reused.root_pid), vec![]).await,
            readable(&[], 0, &[]),
            "procStart disagrees with the kernel: an earlier holder's record"
        );
        let same = node_pane(vec![stale], kernel_agrees);
        assert_probe_eq!(
            probe_claude_under(Some(same.root_pid), vec![]).await,
            readable(&[id(NODE, 20)], 0, &[])
        );

        // Written a day before the live process began (it began at 20 s).
        let day_old = config_dir(
            root.path(),
            ".claude-b",
            &[(
                NODE,
                format!(
                    r#"{{"pid":{NODE},"sessionId":"old","status":"idle","startedAt":{}}}"#,
                    20_000 - 86_400_000
                ),
            )],
        );
        let reused = node_pane(vec![day_old], no_kernel);
        assert_probe_eq!(
            probe_claude_under(Some(reused.root_pid), vec![]).await,
            readable(&[], 0, &[]),
            "startedAt a day before the process began: an earlier holder's record"
        );
    }

    /// A record naming a subtree pid that cannot be parsed may be the live
    /// npm session's own, caught mid-write: UNKNOWN, not `absent`.
    #[tokio::test]
    async fn an_unparseable_record_for_a_subtree_pid_reads_unknown() {
        let root = tempfile::tempdir().unwrap();
        let torn = config_dir(
            root.path(),
            ".claude-npm",
            &[(NODE, format!(r#"{{"pid":{NODE},"sess"#))],
        );
        let pane = node_pane(vec![torn], no_kernel);
        match probe_claude_under(Some(pane.root_pid), vec![]).await {
            ClaudeProbe::Unreadable(detail) => {
                assert!(detail.contains(&format!("pid {NODE}")), "{detail}");
            }
            other => panic!("an unparseable record must read unknown, got {other:?}"),
        }
    }

    /// An undecided registry leaves open only a pid whose image could be a
    /// JS-runtime Claude Code. A shell running a native `claude` reads the
    /// same whatever the registry says; a shell running a `node` (or `bun`,
    /// or an image the table could not read) is UNKNOWN — and so is it under
    /// a look that took no registry read at all.
    #[test]
    fn an_undecided_registry_leaves_open_only_a_js_runtime_image() {
        let unreadable = RegistryWitness::unreadable("x");
        let native = snapshot(&[(100, 1, "bash", 10), (200, 100, "claude", 20)]);
        for witness in [unreadable.clone(), RegistryWitness::default()] {
            assert_probe_eq!(
                probe_from_snapshot(100, &native, &[], &witness),
                readable(&[id(200, 20)], 0, &[]),
                "{witness:?}"
            );
        }
        for runtime in ["node", "nodejs", "bun", "node.exe", "/usr/bin/node"] {
            let js = snapshot(&[(100, 1, "bash", 10), (210, 100, runtime, 21)]);
            assert!(
                matches!(
                    probe_from_snapshot(100, &js, &[], &unreadable),
                    ClaudeProbe::Unreadable(_)
                ),
                "{runtime}"
            );
        }
        let mut nameless = snapshot(&[(100, 1, "bash", 10), (210, 100, "node", 21)]);
        nameless.names.remove(&210);
        assert!(matches!(
            probe_from_snapshot(100, &nameless, &[], &unreadable),
            ClaudeProbe::Unreadable(_)
        ));
    }

    /// A registry-named pid takes its place in the probe's root-first,
    /// breadth-first order, so it can be the top-level `claude` whose
    /// children are counted.
    #[test]
    fn a_registry_named_pid_takes_its_place_in_subtree_order() {
        // shell 100 -> node 210 (named) -> claude 220 ; shell 100 -> claude 230
        let snap = snapshot(&[
            (100, 1, "bash", 10),
            (210, 100, "node", 21),
            (230, 100, "claude", 23),
            (220, 210, "claude", 22),
        ]);
        let ClaudeProbe::Readable(view) =
            probe_from_snapshot(100, &snap, &[], &RegistryWitness::naming(&[210]))
        else {
            panic!("readable");
        };
        assert_eq!(pids_of(&view.subtree_claude), vec![210, 230, 220]);
        assert_eq!(view.top_level_children, 1);
    }

    /// A look answers only for the panes its registry read covered: another
    /// pane's `node` processes were never asked about.
    #[test]
    fn a_look_answers_only_for_the_panes_it_read_the_registry_for() {
        let look = PaneLook::from_parts(
            &[100],
            snapshot(&[(100, 1, "bash", 10), (300, 1, "bash", 30)]),
            RegistryWitness::naming(&[]),
        );
        assert_probe_eq!(look.probe(100, &[]), readable(&[], 0, &[]));
        assert!(matches!(look.probe(300, &[]), ClaudeProbe::Unreadable(_)));
        assert!(matches!(
            PaneLook::default().probe(100, &[]),
            ClaudeProbe::Unreadable(_)
        ));
    }

    /// A subtree of `claude` images leaves the registry nothing to decide, so
    /// no read is taken — not even a claim on a read slot.
    #[tokio::test]
    async fn a_subtree_of_claude_images_takes_no_registry_read() {
        static FULL: AtomicUsize = AtomicUsize::new(MAX_REGISTRY_READS_IN_FLIGHT);
        let snap = snapshot(&[(100, 1, "claude", 10)]);
        let witness = read_registry_witness_with(
            &[100],
            &snap,
            |_: &[u32]| -> Vec<PathBuf> { panic!("no registry read is needed") },
            no_kernel,
            REGISTRY_READ_TIMEOUT,
            &FULL,
        )
        .await;
        assert_eq!(witness, RegistryWitness::naming(&[]));
    }

    /// Past the in-flight cap a read is refused, reads UNKNOWN, and takes no
    /// slot.
    #[tokio::test]
    async fn a_registry_read_past_the_in_flight_cap_reads_unknown() {
        static FULL: AtomicUsize = AtomicUsize::new(MAX_REGISTRY_READS_IN_FLIGHT);
        let snap = snapshot(&[(100, 1, "bash", 10)]);
        let witness = read_registry_witness_with(
            &[100],
            &snap,
            |_: &[u32]| Vec::new(),
            no_kernel,
            REGISTRY_READ_TIMEOUT,
            &FULL,
        )
        .await;
        assert!(
            witness
                .incomplete_reason()
                .is_some_and(|why| why.contains("in flight")),
            "{witness:?}"
        );
        assert_eq!(FULL.load(Ordering::SeqCst), MAX_REGISTRY_READS_IN_FLIGHT);
    }

    /// A read that overruns its budget reads UNKNOWN. The abandoned read keeps
    /// its slot until it actually ends, then gives it back.
    #[tokio::test]
    async fn a_registry_read_that_overruns_its_budget_reads_unknown() {
        static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
        let snap = snapshot(&[(100, 1, "bash", 10)]);
        let witness = read_registry_witness_with(
            &[100],
            &snap,
            |_: &[u32]| {
                std::thread::sleep(Duration::from_millis(200));
                Vec::new()
            },
            no_kernel,
            Duration::from_millis(20),
            &IN_FLIGHT,
        )
        .await;
        assert!(
            witness
                .incomplete_reason()
                .is_some_and(|why| why.contains("exceeded")),
            "{witness:?}"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while IN_FLIGHT.load(Ordering::SeqCst) != 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the abandoned read never gave its slot back"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // ---- driver --------------------------------------------------------------

    type Log = Arc<Mutex<Vec<String>>>;

    fn timing() -> ExitTiming {
        ExitTiming {
            deadline: Duration::from_secs(60),
            poll: Duration::from_millis(500),
            echo_timeout: Duration::from_secs(2),
            echo_poll: Duration::from_millis(50),
        }
    }

    fn readable(subtree: &[ProcIdentity], children: usize, alive: &[ProcIdentity]) -> ClaudeProbe {
        ClaudeProbe::Readable(PaneProcesses {
            subtree_claude: subtree.to_vec(),
            top_level_children: children,
            exempted_children: Vec::new(),
            tracked_alive: alive.to_vec(),
            root: PaneRoot::default(),
            session: None,
        })
    }

    const CLAUDE: ProcIdentity = ProcIdentity {
        pid: 42,
        started_at: 1_000,
    };

    /// A probe that replays `script`, repeating its last entry forever.
    fn scripted_probe(
        script: Vec<ClaudeProbe>,
        log: Log,
    ) -> impl FnMut(Vec<ProcIdentity>) -> std::future::Ready<ClaudeProbe> {
        let mut i = 0usize;
        move |tracked| {
            let p = script[i.min(script.len() - 1)].clone();
            i += 1;
            log.lock()
                .unwrap()
                .push(format!("probe(tracked={})", tracked.len()));
            std::future::ready(p)
        }
    }

    /// A pane that echoes typed bytes onto its input line when `echoes`.
    struct FakePane {
        typed: Arc<Mutex<Vec<u8>>>,
        echoes: bool,
        initial: ScreenText,
    }

    impl FakePane {
        fn new(initial: ScreenText, echoes: bool) -> Self {
            Self {
                typed: Arc::default(),
                echoes,
                initial,
            }
        }

        fn write(&self, log: Log) -> impl FnMut(&[u8]) -> Result<(), String> {
            let typed = Arc::clone(&self.typed);
            move |bytes| {
                typed.lock().unwrap().extend_from_slice(bytes);
                log.lock()
                    .unwrap()
                    .push(format!("write:{:?}", String::from_utf8_lossy(bytes)));
                Ok(())
            }
        }

        fn screen(&self) -> impl FnMut() -> ScreenText {
            let typed = Arc::clone(&self.typed);
            let echoes = self.echoes;
            let initial = self.initial.clone();
            move || {
                if echoes && typed.lock().unwrap().starts_with(EXIT_TEXT) {
                    echoed_prompt()
                } else {
                    initial.clone()
                }
            }
        }
    }

    fn recording_close(log: Log) -> impl FnOnce() -> std::future::Ready<CloseTabResult> {
        move || {
            log.lock().unwrap().push("close".to_string());
            std::future::ready(CloseTabResult::Closed)
        }
    }

    /// A closer that finds the pane NOT clear and refuses (hazard 2).
    fn refusing_close(log: Log) -> impl FnOnce() -> std::future::Ready<CloseTabResult> {
        move || {
            log.lock().unwrap().push("close-refused".to_string());
            std::future::ready(CloseTabResult::Refused {
                reason: "a claude reappeared in the pane".to_string(),
            })
        }
    }

    fn entries(log: &Log) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    #[tokio::test(start_paused = true)]
    async fn exits_then_closes_only_after_two_consecutive_gone_probes() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            scripted_probe(
                vec![
                    readable(&[CLAUDE], 0, &[]),
                    readable(&[], 0, &[]),
                    readable(&[CLAUDE], 0, &[CLAUDE]),
                    readable(&[], 0, &[]),
                    readable(&[], 0, &[]),
                ],
                log.clone(),
            ),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert_eq!(
            outcome,
            GracefulExitOutcome::Exited {
                waited_ms: 2_000,
                claude_pids: vec![42]
            }
        );
        assert_eq!(
            entries(&log),
            vec![
                "probe(tracked=0)",
                "write:\"/exit\"",
                "write:\"\\r\"",
                "probe(tracked=1)",
                "probe(tracked=1)",
                "probe(tracked=1)",
                "probe(tracked=1)",
                "close",
            ]
        );
    }

    /// What a probe that was asked for an idle session answers.
    fn session_probe(session: SessionReading) -> ClaudeProbe {
        ClaudeProbe::Readable(PaneProcesses {
            subtree_claude: vec![CLAUDE],
            top_level_children: 0,
            exempted_children: vec![77, 78],
            tracked_alive: Vec::new(),
            root: PaneRoot::default(),
            session: Some(session),
        })
    }

    /// A session read as idle needs an empty input box and nothing else of its
    /// screen; and the close waits for its helper processes to leave too.
    #[tokio::test(start_paused = true)]
    async fn an_idle_sessions_screen_need_not_look_idle() {
        let mut moving = empty_prompt();
        moving.lines[0] = "✻ Cooked for about 5 minutes".to_string();
        let helper = ProcIdentity {
            pid: 43,
            started_at: 1_001,
        };
        let log: Log = Arc::default();
        let pane = FakePane::new(moving.clone(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            scripted_probe(
                vec![
                    session_probe(SessionReading::Idle),
                    readable(&[helper], 0, &[]),
                    readable(&[], 0, &[]),
                    readable(&[], 0, &[]),
                ],
                log.clone(),
            ),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert!(
            matches!(
                outcome,
                GracefulExitOutcome::Exited {
                    waited_ms: 1_500,
                    ..
                }
            ),
            "{outcome:?}"
        );

        // Nothing has said that this session is idle: the same screen refuses.
        let log: Log = Arc::default();
        let pane = FakePane::new(moving, true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            scripted_probe(vec![readable(&[CLAUDE], 0, &[])], log.clone()),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert!(
            matches!(outcome, GracefulExitOutcome::Refused { .. }),
            "{outcome:?}"
        );
        assert!(pane.typed.lock().unwrap().is_empty());
    }

    /// Where only the transcript says that a session is idle, a turn that began
    /// since shows on the screen, and then nothing is typed.
    #[tokio::test(start_paused = true)]
    async fn a_running_turn_on_the_screen_counts_where_no_record_was_read() {
        let mut running = empty_prompt();
        running
            .lines
            .push("  ⏵⏵ bypass permissions on · esc to interrupt".to_string());
        for (session, typed) in [
            (SessionReading::Idle, true),
            (SessionReading::IdleByItsTranscript, false),
        ] {
            let log: Log = Arc::default();
            let pane = FakePane::new(running.clone(), true);
            let gone = || readable(&[], 0, &[]);
            let outcome = drive_graceful_exit(
                pane.write(log.clone()),
                pane.screen(),
                scripted_probe(
                    vec![session_probe(session.clone()), gone(), gone()],
                    log.clone(),
                ),
                recording_close(log.clone()),
                timing(),
                Some(CloseAuthority::for_test()),
            )
            .await;
            assert_eq!(!pane.typed.lock().unwrap().is_empty(), typed, "{outcome:?}");
            let refused = matches!(outcome, GracefulExitOutcome::Refused { .. });
            assert_eq!(refused, !typed, "{outcome:?}");
        }
    }

    /// A session that turns out to be at work is refused before a byte is
    /// typed, however empty its input box is.
    #[tokio::test(start_paused = true)]
    async fn a_session_that_is_not_idle_is_never_typed_into() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            scripted_probe(
                vec![session_probe(SessionReading::NotIdle(
                    "its status record reads `busy`".to_string(),
                ))],
                log.clone(),
            ),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert!(
            matches!(&outcome, GracefulExitOutcome::Refused { reason, .. } if reason.contains("not idle")),
            "{outcome:?}"
        );
        assert_eq!(entries(&log), vec!["probe(tracked=0)"]);
    }

    /// Hazard 2: a closer that cannot prove the pane clear refuses, and the
    /// outcome says so rather than claiming a clean `Exited`.
    #[tokio::test(start_paused = true)]
    async fn a_close_that_refuses_is_reported_as_close_refused_not_exited() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            scripted_probe(
                vec![
                    readable(&[CLAUDE], 0, &[]),
                    readable(&[], 0, &[]),
                    readable(&[], 0, &[]),
                ],
                log.clone(),
            ),
            refusing_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert_eq!(
            outcome,
            GracefulExitOutcome::CloseRefused {
                // Two 500 ms polls: the gone streak is reached on the second.
                waited_ms: 1_000,
                claude_pids: vec![42],
                reason: "a claude reappeared in the pane".to_string(),
            }
        );
        assert!(entries(&log).iter().any(|e| e == "close-refused"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_claude_alive_elsewhere_in_the_table_blocks_the_close_until_the_deadline() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            scripted_probe(
                vec![readable(&[CLAUDE], 0, &[]), readable(&[], 0, &[CLAUDE])],
                log.clone(),
            ),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert_eq!(
            outcome,
            GracefulExitOutcome::ExitStuck {
                waited_ms: 60_000,
                claude_pids: vec![42],
                last_probe_unreadable: false,
            }
        );
        assert!(!entries(&log).iter().any(|e| e == "close"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_claude_that_outlives_the_deadline_is_left_running() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            scripted_probe(vec![readable(&[CLAUDE], 0, &[CLAUDE])], log.clone()),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert!(
            matches!(
                outcome,
                GracefulExitOutcome::ExitStuck {
                    waited_ms: 60_000,
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert!(!entries(&log).iter().any(|e| e == "close"));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_probe_breaks_the_gone_streak() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), true);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            scripted_probe(
                vec![
                    readable(&[CLAUDE], 0, &[]),
                    readable(&[], 0, &[]),
                    ClaudeProbe::Unreadable("boom".into()),
                    readable(&[], 0, &[]),
                    ClaudeProbe::Unreadable("boom".into()),
                ],
                log.clone(),
            ),
            recording_close(log.clone()),
            ExitTiming {
                deadline: Duration::from_secs(5),
                ..timing()
            },
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert_eq!(
            outcome,
            GracefulExitOutcome::ExitStuck {
                waited_ms: 5_000,
                claude_pids: vec![42],
                last_probe_unreadable: true,
            }
        );
        assert!(!entries(&log).iter().any(|e| e == "close"));
    }

    #[tokio::test(start_paused = true)]
    async fn refusals_before_typing_write_nothing() {
        let cases: Vec<(ClaudeProbe, ScreenText, &str)> = vec![
            (
                readable(&[CLAUDE, id(43, 1_001)], 0, &[]),
                empty_prompt(),
                "2 claude processes",
            ),
            (
                readable(&[CLAUDE], 3, &[]),
                empty_prompt(),
                "3 child process",
            ),
            (
                readable(&[CLAUDE], 0, &[]),
                draft_prompt(),
                "not at an empty prompt",
            ),
            (
                readable(&[CLAUDE], 0, &[]),
                permission_dialog(),
                "not at an empty prompt",
            ),
        ];
        for (probe, initial, expect) in cases {
            let log: Log = Arc::default();
            let pane = FakePane::new(initial, true);
            let outcome = drive_graceful_exit(
                pane.write(log.clone()),
                pane.screen(),
                scripted_probe(vec![probe], log.clone()),
                recording_close(log.clone()),
                timing(),
                Some(CloseAuthority::for_test()),
            )
            .await;
            match &outcome {
                GracefulExitOutcome::Refused { reason, .. } => {
                    assert!(reason.contains(expect), "{reason} !~ {expect}")
                }
                other => panic!("expected Refused ({expect}), got {other:?}"),
            }
            assert!(pane.typed.lock().unwrap().is_empty(), "{expect}: typed");
            assert!(!entries(&log).iter().any(|e| e == "close"));
        }
    }

    /// A missing echo never submits — and does NOT blind-clear a line that is
    /// not showing our text.
    ///
    /// The pane here never echoes, so the input line still shows its
    /// placeholder. Ctrl-U clears the WHOLE line, so firing it on a line we
    /// cannot see our own text on risks destroying whatever the operator typed
    /// during the echo window. `\r` is never written either way.
    #[tokio::test(start_paused = true)]
    async fn a_missing_echo_never_submits_and_leaves_a_foreign_line_alone() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), false);
        let outcome = drive_graceful_exit(
            pane.write(log.clone()),
            pane.screen(),
            scripted_probe(vec![readable(&[CLAUDE], 0, &[])], log.clone()),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        match &outcome {
            GracefulExitOutcome::Refused { reason, .. } => {
                assert!(reason.contains("did not echo"), "{reason}");
                assert!(reason.contains("LEFT AS IS"), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(
            pane.typed.lock().unwrap().as_slice(),
            b"/exit",
            "no Ctrl-U (0x15) and above all no \\r"
        );
        assert!(!entries(&log).iter().any(|e| e == "close"));
    }

    /// When the line IS showing our own partially-typed `/exit`, the Ctrl-U
    /// recovery still fires — the narrowing removed the blind clear, not the
    /// clear.
    #[tokio::test(start_paused = true)]
    async fn a_partially_echoed_exit_is_cleared() {
        let log: Log = Arc::default();
        let typed: Arc<Mutex<Vec<u8>>> = Arc::default();
        let write = {
            let typed = Arc::clone(&typed);
            move |bytes: &[u8]| {
                typed.lock().unwrap().extend_from_slice(bytes);
                Ok(())
            }
        };
        // Empty until we type (so the readiness check passes), then a PARTIAL
        // `/exi` — ours, but never completing, so the echo check never passes.
        let screen = {
            let typed = Arc::clone(&typed);
            move || {
                if typed.lock().unwrap().is_empty() {
                    empty_prompt()
                } else {
                    let mut partial = echoed_prompt();
                    partial.lines[3] = "❯\u{a0}/exi".to_string();
                    partial.cursor_col = 6;
                    partial
                }
            }
        };
        let outcome = drive_graceful_exit(
            write,
            screen,
            scripted_probe(vec![readable(&[CLAUDE], 0, &[])], log.clone()),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        match &outcome {
            GracefulExitOutcome::Refused { reason, .. } => {
                assert!(reason.contains("did not echo"), "{reason}");
                assert!(reason.contains("cleared"), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(
            typed.lock().unwrap().as_slice(),
            b"/exit\x15",
            "our own partial text is cleared with Ctrl-U, and still no \\r"
        );
        assert!(!entries(&log).iter().any(|e| e == "close"));
    }

    /// No `claude`, or an unreadable table, answers the same with or WITHOUT
    /// an authority. Neither types anything, so the authority is never asked
    /// for. This is what keeps the relay's close of a bare shell pane
    /// (`NoLiveClaude` → its own `tm.close`) unchanged by R0a.
    #[tokio::test(start_paused = true)]
    async fn no_claude_or_an_unreadable_table_types_nothing() {
        for with_authority in [true, false] {
            for (probe, expected) in [
                (readable(&[], 0, &[]), GracefulExitOutcome::NoLiveClaude),
                (
                    ClaudeProbe::Unreadable("x".into()),
                    GracefulExitOutcome::ProbeUnavailable {
                        detail: "x".to_string(),
                    },
                ),
            ] {
                let log: Log = Arc::default();
                let pane = FakePane::new(empty_prompt(), true);
                let outcome = drive_graceful_exit(
                    pane.write(log.clone()),
                    pane.screen(),
                    scripted_probe(vec![probe], log.clone()),
                    recording_close(log.clone()),
                    timing(),
                    with_authority.then(CloseAuthority::for_test),
                )
                .await;
                assert_eq!(outcome, expected, "with_authority={with_authority}");
                assert_eq!(entries(&log).len(), 1, "with_authority={with_authority}");
            }
        }
    }

    /// R0a: a live `claude` and no authority is refused `NoCloseAuthority`
    /// after ONE probe, before any byte reaches the pane and before any close.
    ///
    /// The first case is the one that matters most: one `claude`, ZERO
    /// children, at an empty prompt that echoes. With an authority, that pane
    /// is typed into (`exits_then_closes_only_after_two_consecutive_gone_probes`).
    /// The other cases pin that the refusal does not wait on any later
    /// predicate: children, a nested `claude`, a draft or a dialog each answer
    /// `NoCloseAuthority` too, not their own refusal.
    #[tokio::test(start_paused = true)]
    async fn a_live_claude_without_an_authority_is_refused_before_any_byte() {
        let cases: Vec<(ClaudeProbe, ScreenText, Vec<u32>)> = vec![
            (readable(&[CLAUDE], 0, &[]), empty_prompt(), vec![42]),
            (readable(&[CLAUDE], 3, &[]), empty_prompt(), vec![42]),
            (
                readable(&[CLAUDE, id(43, 1_001)], 0, &[]),
                empty_prompt(),
                vec![42, 43],
            ),
            (readable(&[CLAUDE], 0, &[]), draft_prompt(), vec![42]),
            (readable(&[CLAUDE], 0, &[]), permission_dialog(), vec![42]),
        ];
        for (probe, initial, pids) in cases {
            let log: Log = Arc::default();
            let pane = FakePane::new(initial, true);
            let outcome = drive_graceful_exit(
                pane.write(log.clone()),
                pane.screen(),
                scripted_probe(vec![probe], log.clone()),
                recording_close(log.clone()),
                timing(),
                None,
            )
            .await;
            assert_eq!(
                outcome,
                GracefulExitOutcome::NoCloseAuthority {
                    claude_pids: pids.clone()
                },
                "pids {pids:?}"
            );
            assert!(
                pane.typed.lock().unwrap().is_empty(),
                "{pids:?}: a refusal without an authority typed into a live claude"
            );
            assert_eq!(
                entries(&log),
                vec!["probe(tracked=0)"],
                "{pids:?}: exactly one probe, no write, no close"
            );
        }
    }

    #[test]
    fn the_authority_refusal_has_its_own_wire_word() {
        let refusal = GracefulExitOutcome::NoCloseAuthority {
            claude_pids: vec![42],
        };
        assert_eq!(
            serde_json::to_value(&refusal).unwrap(),
            serde_json::json!({ "outcome": "no_close_authority", "claude_pids": [42] })
        );
        assert_eq!(refusal.word(), "no_close_authority");
    }

    /// `word()` is the serialized `outcome` tag for every variant, so a log
    /// line and a JSON reply never name one outcome two ways.
    #[test]
    fn every_outcome_word_is_its_wire_tag() {
        let all = [
            GracefulExitOutcome::Exited {
                waited_ms: 1,
                claude_pids: vec![1],
            },
            GracefulExitOutcome::ExitStuck {
                waited_ms: 1,
                claude_pids: vec![1],
                last_probe_unreadable: false,
            },
            GracefulExitOutcome::Refused {
                reason: "r".into(),
                claude_pids: vec![1],
            },
            GracefulExitOutcome::NoLiveClaude,
            GracefulExitOutcome::NoCloseAuthority {
                claude_pids: vec![1],
            },
            GracefulExitOutcome::ProbeUnavailable { detail: "d".into() },
            GracefulExitOutcome::WriteFailed {
                error: "e".into(),
                claude_pids: vec![1],
            },
            GracefulExitOutcome::CloseRefused {
                waited_ms: 1,
                claude_pids: vec![1],
                reason: "r".into(),
            },
            GracefulExitOutcome::CloseOutcomeUnknown {
                waited_ms: 1,
                claude_pids: vec![1],
                detail: "d".into(),
            },
        ];
        for outcome in all {
            let json = serde_json::to_value(&outcome).unwrap();
            assert_eq!(json["outcome"], outcome.word(), "{outcome:?}");
        }
    }

    /// The scripted table answers only for the pid it registered, and forgets
    /// the pane when its handle drops, so it cannot leak into a real probe.
    #[tokio::test]
    async fn a_scripted_pane_answers_only_while_registered() {
        let pane = fake_process_table::register(PaneProcesses {
            subtree_claude: vec![CLAUDE],
            top_level_children: 0,
            exempted_children: Vec::new(),
            tracked_alive: Vec::new(),
            root: PaneRoot::default(),
            session: None,
        });
        let root = pane.root_pid;
        assert_probe_eq!(
            probe_claude_under(Some(root), vec![CLAUDE, id(7, 7)]).await,
            readable(&[CLAUDE], 0, &[CLAUDE])
        );
        drop(pane);
        assert!(
            fake_process_table::probe(root, &[], &ChildExemptions::none())
                .await
                .is_none()
        );
        assert!(fake_process_table::children(root).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_write_closes_nothing() {
        let log: Log = Arc::default();
        let pane = FakePane::new(empty_prompt(), true);
        let outcome = drive_graceful_exit(
            |_bytes: &[u8]| Err("terminal exited".to_string()),
            pane.screen(),
            scripted_probe(vec![readable(&[CLAUDE], 0, &[])], log.clone()),
            recording_close(log.clone()),
            timing(),
            Some(CloseAuthority::for_test()),
        )
        .await;
        assert_eq!(
            outcome,
            GracefulExitOutcome::WriteFailed {
                error: "terminal exited".to_string(),
                claude_pids: vec![42]
            }
        );
        assert_eq!(entries(&log), vec!["probe(tracked=0)"]);
    }

    #[test]
    fn outcome_wire_shape() {
        let json = serde_json::to_value(GracefulExitOutcome::Refused {
            reason: "not at an empty prompt".into(),
            claude_pids: vec![1],
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "outcome": "refused", "reason": "not at an empty prompt", "claude_pids": [1]
            })
        );
    }

    #[test]
    fn windows_probes_at_most_once_a_second() {
        if cfg!(windows) {
            assert!(POLL_INTERVAL >= Duration::from_secs(1));
        } else {
            assert_eq!(POLL_INTERVAL, Duration::from_millis(500));
        }
    }

    /// Structural pin on the invariant: this module's code never names a kill
    /// path. `drive_graceful_exit` reaches the pane only through its injected effects, and
    /// the production close is `TerminalManager::graceful_exit`'s.
    #[test]
    fn this_module_contains_no_kill_path() {
        let source = include_str!("graceful_exit.rs");
        // Split at the test MODULE, not at the first `#[cfg(test)]`: the
        // scripted-probe seam inside `probe_claude_under` is an earlier
        // `#[cfg(test)]`, and splitting there would leave `drive_graceful_exit` unscanned.
        let production: String = source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("module has a production section")
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            ".kill(",
            "close_with_deadline",
            "taskkill",
            "SIGKILL",
            "SIGTERM",
        ] {
            assert!(
                !production.contains(forbidden),
                "graceful_exit production code must not contain `{forbidden}`"
            );
        }
    }

    // -----------------------------------------------------------------------
    // The subtree liveness door (plan 2026-11-05-npm-installed-claude-is-
    // invisible-to-the-image-only-liveness-checks-outside-the-pane-probe)
    // -----------------------------------------------------------------------

    /// runner 1 → shell 100 → npm `claude` 210 (`node … cli.js`), plus a
    /// second pane 300 with a native `claude` 310.
    fn npm_box() -> ProcessSnapshot {
        snapshot(&[
            (100, 1, "bash", 10),
            (210, 100, "node", 21),
            (300, 1, "bash", 30),
            (310, 300, "claude", 31),
        ])
    }

    /// An npm-installed `claude` the registry names reads live at every
    /// subtree read of ONE look rooted at the runner. Partner: the same look
    /// with the witness dropped (`naming(&[])`) reads the pane claude-free.
    #[test]
    fn an_npm_claude_the_registry_names_reads_live_at_every_subtree_read() {
        let named = PaneLook::from_parts(&[1], npm_box(), RegistryWitness::naming(&[210]));
        assert_eq!(named.claude_pids(100), Ok(vec![210]));
        assert_eq!(named.claude_present(100, 0), Some(true));
        assert_eq!(named.claude_anchor(100), Ok(Some((210, 21))));
        let mut runner = named.claude_pids(1).unwrap();
        runner.sort_unstable();
        assert_eq!(runner, vec![210, 310]);

        let dropped = PaneLook::from_parts(&[1], npm_box(), RegistryWitness::naming(&[]));
        assert_eq!(dropped.claude_pids(100), Ok(vec![]));
        assert_eq!(dropped.claude_present(100, 0), Some(false));
        assert_eq!(dropped.claude_anchor(100), Ok(None));
        assert_eq!(dropped.claude_pids(1), Ok(vec![310]));
    }

    /// A registry that cannot answer leaves the `node` pid UNDECIDED: every
    /// read says so (`Err` / `None`), never "no claude". The native pane is
    /// still decided — its `claude` is image-proven.
    #[test]
    fn an_unsettled_js_runtime_pid_is_undecided_at_every_subtree_read() {
        let look = PaneLook::from_parts(&[1], npm_box(), RegistryWitness::unreadable("test"));
        assert!(look.claude_pids(100).is_err());
        assert_eq!(look.claude_present(100, 0), None);
        assert!(look.claude_anchor(100).is_err());
        let reading = look.claude_reading(1).unwrap();
        assert_eq!(reading.live, vec![310]);
        assert_eq!(
            reading
                .undecided
                .iter()
                .map(|(pid, _)| *pid)
                .collect::<Vec<_>>(),
            vec![210]
        );
        // Present is decided by a proven `claude` even beside an undecided pid.
        assert_eq!(look.claude_present(1, 0), Some(true));
        assert_eq!(look.claude_present(300, 0), Some(true));
    }

    /// One look answers every root inside a subtree it read, and refuses a
    /// root it did not.
    #[test]
    fn a_root_inside_a_read_subtree_is_answered_and_one_outside_is_not() {
        let look = PaneLook::from_parts(&[1], npm_box(), RegistryWitness::naming(&[210]));
        assert_eq!(look.claude_pids(210), Ok(vec![210]));
        assert!(look.claude_pids(9_999).is_err());
        assert_eq!(look.claude_present(9_999, 0), None);
        assert!(matches!(look.probe(9_999, &[]), ClaudeProbe::Unreadable(_)));
        let narrow = PaneLook::from_parts(&[300], npm_box(), RegistryWitness::naming(&[210]));
        assert!(narrow.claude_pids(100).is_err(), "pane 100 was never read");
    }

    /// The PID-reuse guard carries over: a root created before the reference
    /// reads `Some(false)` whatever runs under it; `0` disables the guard.
    #[test]
    fn claude_present_keeps_the_pid_reuse_guard() {
        let look = PaneLook::from_parts(&[1], npm_box(), RegistryWitness::naming(&[210]));
        assert_eq!(
            look.claude_present(100, 10_000 + PID_REUSE_SKEW_MS + 1),
            Some(false)
        );
        assert_eq!(look.claude_present(100, 10_000), Some(true));
    }

    /// A descendant of an image-proven `claude` (an `npx` MCP server) is no
    /// registry candidate — its environment is never read — and an unreadable
    /// registry does not leave it undecided, from any root. Partner: the
    /// same `node` NOT under a `claude` is a candidate and is undecided.
    #[test]
    fn descendants_of_a_native_claude_are_judged_by_image_before_any_read() {
        let snap = snapshot(&[
            (100, 1, "bash", 10),
            (200, 100, "claude", 20),
            (201, 200, "node", 21),
            (202, 201, "node", 22),
        ]);
        let candidates: Vec<u32> = registry_candidates(&[1], &snap)
            .iter()
            .map(|c| c.pid)
            .collect();
        assert!(
            !candidates.contains(&201) && !candidates.contains(&202),
            "{candidates:?}"
        );
        // A native `claude` ABOVE a read root exempts nothing: read for 201
        // alone, both `node`s are candidates.
        let candidates: Vec<u32> = registry_candidates(&[201], &snap)
            .iter()
            .map(|c| c.pid)
            .collect();
        assert_eq!(
            candidates,
            vec![201, 202],
            "native ancestor above every read root"
        );
        let look = PaneLook::from_parts(&[1], snap, RegistryWitness::unreadable("test"));
        assert_eq!(look.claude_pids(100), Ok(vec![200]));
        assert_eq!(
            look.claude_pids(201),
            Ok(vec![]),
            "a root under a native claude that lies inside the read root"
        );

        let bare = snapshot(&[(100, 1, "bash", 10), (201, 100, "node", 21)]);
        let candidates: Vec<u32> = registry_candidates(&[1], &bare)
            .iter()
            .map(|c| c.pid)
            .collect();
        assert!(candidates.contains(&201));
        let look = PaneLook::from_parts(&[1], bare, RegistryWitness::unreadable("test"));
        assert!(look.claude_pids(100).is_err());
    }

    /// Review A2: a runner launched from a Claude Code Bash tool descends from
    /// a native `claude` (pid 7) ABOVE the look's root. That `claude` must
    /// exempt nothing — the panes are not live through it — so an npm
    /// `claude` in a pane (`node` 210, named by the registry) reads LIVE at
    /// every read, and is a registry candidate. Partner: the witness dropped
    /// (`naming(&[])`) reads it absent; unreadable, it reads undecided.
    #[test]
    fn a_native_claude_above_the_runner_exempts_nothing_below_it() {
        let snap = snapshot(&[
            (7, 0, "claude", 1),
            (1, 7, "qontinui-runner", 2),
            (100, 1, "bash", 10),
            (210, 100, "node", 21),
        ]);
        let candidates: Vec<u32> = registry_candidates(&[1], &snap)
            .iter()
            .map(|c| c.pid)
            .collect();
        assert!(candidates.contains(&210), "{candidates:?}");

        let named = PaneLook::from_parts(&[1], snap.clone(), RegistryWitness::naming(&[210]));
        assert_eq!(named.claude_pids(100), Ok(vec![210]));
        assert_eq!(named.claude_pids(1), Ok(vec![210]));
        assert_eq!(named.claude_present(100, 0), Some(true));
        assert!(matches!(
            named.probe(100, &[]),
            ClaudeProbe::Readable(ref view) if view.subtree_claude.iter().any(|p| p.pid == 210)
        ));

        let dropped = PaneLook::from_parts(&[1], snap.clone(), RegistryWitness::naming(&[]));
        assert_eq!(dropped.claude_pids(100), Ok(vec![]));
        assert_eq!(dropped.claude_present(100, 0), Some(false));

        let unread = PaneLook::from_parts(&[1], snap, RegistryWitness::unreadable("test"));
        assert!(unread.claude_pids(100).is_err());
        assert_eq!(unread.claude_present(100, 0), None);
        assert!(matches!(unread.probe(100, &[]), ClaudeProbe::Unreadable(_)));
    }

    /// Decided trade-off (review round 2), through the REAL candidate path: an
    /// npm `claude` (`node` 202) nested under a native `claude` (200) is no
    /// candidate, so even with its own record on disk the read never names it;
    /// the pane is live through the native `claude` alone. Partner: the same
    /// `node` with no native ancestor IS read and named.
    #[tokio::test]
    async fn an_npm_claude_nested_under_a_native_claude_is_never_named() {
        const NATIVE: u32 = 7_200;
        const NESTED: u32 = 7_202;
        let root = tempfile::tempdir().unwrap();
        let records = config_dir(
            root.path(),
            ".claude-npm",
            &[(NESTED, npm_record(NESTED, 22))],
        );
        let nested = snapshot(&[
            (100, 1, "bash", 10),
            (NATIVE, 100, "claude", 20),
            (NESTED, NATIVE, "node", 22),
        ]);
        let dirs = records.clone();
        let witness = read_registry_witness_with(
            &[100],
            &nested,
            move |_: &[u32]| vec![dirs],
            no_kernel,
            REGISTRY_READ_TIMEOUT,
            &REGISTRY_READS_IN_FLIGHT,
        )
        .await;
        let look = PaneLook::from_parts(&[100], nested, witness);
        assert_eq!(look.claude_pids(100), Ok(vec![NATIVE]));

        let bare = snapshot(&[(100, 1, "bash", 10), (NESTED, 100, "node", 22)]);
        let witness = read_registry_witness_with(
            &[100],
            &bare,
            move |_: &[u32]| vec![records],
            no_kernel,
            REGISTRY_READ_TIMEOUT,
            &REGISTRY_READS_IN_FLIGHT,
        )
        .await;
        let look = PaneLook::from_parts(&[100], bare, witness);
        assert_eq!(look.claude_pids(100), Ok(vec![NESTED]));
    }

    /// No image-only subtree liveness read may come back: outside the two
    /// modules that own the image witness, `is_countable_claude` is called
    /// only by the allowlisted whole-table readers below, and the three
    /// deleted image-only subtree reads are defined nowhere.
    #[test]
    fn no_image_only_subtree_liveness_read_outside_the_look() {
        // path → why it may call the image check directly.
        const ALLOWED: &[(&str, &str)] = &[
            ("process_capture/process_tree.rs", "owns the image witness"),
            (
                "terminal/graceful_exit.rs",
                "the look: combines it with the registry",
            ),
            (
                "session/resume_door.rs",
                "`live_holder` is a whole-table read owned by Phase 103 of \
                 2026-10-28-one-session-lifecycle-authority",
            ),
            (
                "process_capture/agent_cli.rs",
                "the Keep-AI detector (`agent_by_image`, under `classify_panes`, which closes \
                 a pane it reads Absent): the image check is only its first arm — an npm \
                 `claude` is matched by `agent_by_cmdline` on its argv (the \
                 `@anthropic-ai/claude-code/` package path, or a `bin/claude` entry), and an \
                 argv it cannot read reads Unknown, never Absent",
            ),
            (
                "session/claude_session_registry.rs",
                "`may_host_claude` ORs it with `may_be_js_runtime_claude` — a candidate filter, \
                 never a liveness verdict",
            ),
        ];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![root.clone()];
        let mut offenders = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let rel = path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let src = std::fs::read_to_string(&path).unwrap();
                // Spelled in halves so this file does not match itself.
                for deleted in [
                    concat!("fn claude_present", "_in_inclusive_subtree("),
                    concat!("fn claude_pids", "_in_inclusive_subtree("),
                    concat!("fn claude_anchor", "_in_subtree("),
                ] {
                    if src.contains(deleted) {
                        offenders.push(format!("{rel}: defines {deleted}"));
                    }
                }
                if src.contains("is_countable_claude(")
                    && !ALLOWED.iter().any(|(allowed, _)| *allowed == rel)
                {
                    offenders.push(format!("{rel}: calls is_countable_claude"));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "image-only claude reads outside PaneLook (use PaneLook::claude_pids / \
             claude_present / claude_anchor): {offenders:?}"
        );
    }

    // ---- one pid's raw registry status (Phase 81) ---------------------------

    /// The raw `status` comes back unfolded: `waiting` stays `waiting`, which
    /// `classify_from_record` would have read as `Idle`.
    #[tokio::test]
    async fn registry_status_is_the_raw_record_status() {
        static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
        let root = tempfile::tempdir().unwrap();
        for (status, want) in [("idle", "idle"), ("waiting", "waiting"), ("busy", "busy")] {
            let body = format!(
                r#"{{"pid":{NODE},"sessionId":"s","status":"{status}","startedAt":21000}}"#
            );
            let dir = config_dir(root.path(), &format!(".claude-{status}"), &[(NODE, body)]);
            let got = registry_status_with(
                ProcIdentity {
                    pid: NODE,
                    started_at: 20,
                },
                move |_| vec![dir],
                no_kernel,
                REGISTRY_READ_TIMEOUT,
                &IN_FLIGHT,
            )
            .await;
            assert_eq!(
                got,
                Ok(RegistryRecord {
                    status: want.to_string(),
                    session_id: Some("s".to_string()),
                })
            );
        }
    }

    /// No record, and a record of an earlier holder of the pid, are UNKNOWN —
    /// never a status.
    #[tokio::test]
    async fn registry_status_without_this_process_s_record_is_unknown() {
        static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
        let root = tempfile::tempdir().unwrap();
        let empty = config_dir(root.path(), ".claude-empty", &[]);
        let missing = registry_status_with(
            ProcIdentity {
                pid: NODE,
                started_at: 20,
            },
            move |_| vec![empty],
            no_kernel,
            REGISTRY_READ_TIMEOUT,
            &IN_FLIGHT,
        )
        .await;
        assert!(
            missing
                .as_ref()
                .is_err_and(|e| e.contains("no session record")),
            "{missing:?}"
        );
        // Stamped an hour before the process began: an earlier holder's.
        let stale = config_dir(
            root.path(),
            ".claude-stale",
            &[(NODE, npm_record_stamped(NODE, 20_000 - 3_600_000))],
        );
        let reused = registry_status_with(
            ProcIdentity {
                pid: NODE,
                started_at: 20,
            },
            move |_| vec![stale],
            no_kernel,
            REGISTRY_READ_TIMEOUT,
            &IN_FLIGHT,
        )
        .await;
        assert!(reused.is_err(), "{reused:?}");
    }

    /// A read that overruns its budget is UNKNOWN.
    #[tokio::test]
    async fn registry_status_read_that_overruns_its_budget_is_unknown() {
        static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
        let got = registry_status_with(
            ProcIdentity {
                pid: NODE,
                started_at: 20,
            },
            |_| {
                std::thread::sleep(Duration::from_millis(200));
                Vec::new()
            },
            no_kernel,
            Duration::from_millis(20),
            &IN_FLIGHT,
        )
        .await;
        assert!(
            got.as_ref().is_err_and(|e| e.contains("exceeded")),
            "{got:?}"
        );
    }

    /// Every non-`Parsed` reading is an `Err`; `Parsed` hands back its status.
    #[test]
    fn status_from_reading_admits_only_a_parsed_record() {
        use crate::session::claude_activity::RecordEvidence;
        let parsed = RecordReading::Parsed(RecordEvidence {
            status: "idle".to_string(),
            status_updated_at_ms: None,
            last_message_ms: None,
            session_id: Some("s".to_string()),
        });
        assert_eq!(
            status_from_reading(1, Some(&parsed)),
            Ok(RegistryRecord {
                status: "idle".to_string(),
                session_id: Some("s".to_string()),
            })
        );
        for reading in [
            RecordReading::Missing,
            RecordReading::Unlisted,
            RecordReading::Unparseable,
            RecordReading::Ambiguous,
            RecordReading::PidReused,
            RecordReading::LateStamp,
        ] {
            assert!(
                status_from_reading(1, Some(&reading)).is_err(),
                "{reading:?}"
            );
        }
        assert!(status_from_reading(1, None).is_err());
    }
}
