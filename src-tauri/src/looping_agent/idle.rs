//! Rendered-grid idle + context-low predicates for looping agents.
//!
//! Both predicates run over the terminal's **rendered VT cell grid** (rows
//! joined as lines + cursor row), NOT the raw byte stream — the fleet's
//! proven approach (`terminal/auto_response.rs`, `terminal/usage_limit.rs`):
//! Claude Code paints each whole frame as one synchronized-output update, so
//! a rolling byte window only ever retains the bottom of a frame and misses
//! mid-screen text. The grid always reflects what is actually on screen.
//!
//! [`snapshot_looks_idle`] is the ONE turn-complete recognizer in the runner,
//! and `TerminalSession::idle_quiescence_probe` is the ONE debounce around it.
//! Its consumers, all of them: the looping-agent supervisor's tick and the
//! session message poller's PTY injection gate, both through that probe
//! (directly, or through the `TerminalSession::looks_idle_quiescent` bool gate
//! over it); the wind-down grid observation through `observe_grid_idle`, whose
//! generation check stands in for a debounce without sleeping; and two SINGLE
//! reads with no debounce at all, deliberately — `terminal::graceful_exit`'s
//! `prompt_ready_with`, which must judge the screen it is about to type into
//! at that instant, and `looping_agent_supervisor::status_snapshot`, which
//! reports rather than acts. A byte-identical copy of the PREDICATE used to
//! live in `mcp/session_message_poller.rs` with an "extend BOTH sites"
//! comment; it was deleted by plan
//! `2026-09-13-drained-runner-never-reaches-idle` Phase 1, and the last copy
//! of the DEBOUNCE around it — in the looping-agent supervisor, which needed
//! the settled screen the old `bool` gate threw away — went in that plan's
//! post-merge follow-up. So there is now exactly one indicator list to extend
//! and one place the two-read rule lives.
//!
//! [`snapshot_shows_dialog`] is a separate conjunct, not part of the idle
//! predicate: a Claude Code dialog (workspace trust, a permission prompt)
//! reads idle to it, so a caller about to TYPE into the session checks both.
//! The looping-agent supervisor does; `terminal::graceful_exit`'s prompt-ready
//! checks scan the same [`DIALOG_CHROME_MARKERS`] within the same
//! [`DIALOG_SCAN_ROWS`], anchored on the cursor row it has and this does not.

use std::sync::LazyLock;

use regex::Regex;

/// Working/processing indicators that mean Claude is mid-turn. If ANY appears
/// on the rendered screen the terminal is NOT idle. Lowercased before match.
/// Sourced from the Claude Code TUI working line ("… esc to interrupt") and
/// its transient status lines; conservative — any hit vetoes idle. An
/// indicator found only inside Claude Code's idle `/clear` hint
/// ([`CLEAR_HINT`]) does not count.
pub const PROCESSING_INDICATORS: &[&str] = &[
    "esc to interrupt",
    "to interrupt)",
    "interrupt)",
    "tokens ·",
    "thinking…",
    "thinking...",
    "compacting",
    "summarizing",
];

/// Claude Code's IDLE footer hint, `new task? /clear to save 320.4k tokens ·
/// …`, matched lowercased. It carries the `"tokens ·"` working indicator's
/// text, so a finished pane at an empty prompt read as busy for as long as
/// the hint was painted (plan
/// `2026-11-04-runner-finished-close-closes-nothing-on-any-box` cause 4:
/// 5 of 48 finished sessions held at `grid_busy` on one box; runner#2369:
/// 42 of 43 on another, together with the turn-done line). Only the hint
/// itself is masked, never the rest of its line.
static CLEAR_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"/clear to save [0-9][0-9.,]*[kmb]? tokens").expect("CLEAR_HINT is a valid regex")
});

/// Does `ind` occur in the lowercased row `lower` OUTSIDE the idle `/clear`
/// hint? `false` both when it does not occur at all and when every
/// occurrence lies inside the hint.
fn indicator_outside_clear_hint(lower: &str, ind: &str) -> bool {
    if !lower.contains("/clear") {
        return lower.contains(ind);
    }
    CLEAR_HINT.replace_all(lower, "").contains(ind)
}

/// Spinner glyphs the Claude Code TUI animates while working. Their presence
/// on screen is a strong "busy" signal independent of the text indicators
/// above. The `·` middot is common in static UI, so it is deliberately NOT
/// treated as a bare busy glyph (it is covered by the `"tokens ·"` text
/// indicator instead).
pub const SPINNER_GLYPHS: &[char] = &['✻', '✶', '✳', '✽', '✢', '·', '∗'];

/// The Claude Code input-prompt marker. When Claude is ready for input the
/// input box shows this caret.
pub const PROMPT_MARKER: char = '❯';

/// Decide whether a single rendered grid snapshot looks IDLE / ready for
/// input. Pure over the snapshot. CONSERVATIVE: returns `false` (NOT idle)
/// on any ambiguity. Idle requires ALL of:
///
/// 1. NO processing-indicator text anywhere on screen
///    ([`PROCESSING_INDICATORS`]).
/// 2. NO spinner glyph on screen ([`SPINNER_GLYPHS`], `·` excepted), save on
///    the static completed-turn line ([`is_completed_turn_line`]), the
///    static `/loop` fire marker ([`is_scheduled_task_line`]) and a
///    background-agent wait line that a later finished turn superseded
///    ([`is_background_wait_line`]).
/// 3. A prompt row containing [`PROMPT_MARKER`] (`❯`) is visible; the
///    bottom-most such row is the input box.
/// 4. The cursor sits AT OR BELOW the prompt row (in the input area), not up
///    in streaming output.
pub fn snapshot_looks_idle(lines: &[String], cursor_row: u16) -> bool {
    idle_veto(lines, cursor_row).is_none()
}

/// Which of [`snapshot_looks_idle`]'s checks vetoes idle on this snapshot, as
/// a short human-readable reason; `None` exactly when the snapshot looks idle.
/// The same checks in the same order — the diagnostic for a pane that keeps
/// reading busy: `TerminalSession::idle_quiescence_probe` hands it to the
/// looping-agent supervisor, whose overdue warning logs it. A quoted row is cut
/// to [`VETO_ROW_CHARS`], since it can be session text on its way to a log.
pub fn idle_veto(lines: &[String], cursor_row: u16) -> Option<String> {
    // (1) any processing-indicator text ⇒ busy.
    for (row, line) in lines.iter().enumerate() {
        let lower = line.to_ascii_lowercase();
        if let Some(ind) = PROCESSING_INDICATORS
            .iter()
            .find(|ind| indicator_outside_clear_hint(&lower, ind))
        {
            return Some(format!("processing indicator `{ind}` on row {row}"));
        }
    }

    // (2) spinner glyphs (excluding bare `·`) ⇒ busy — except on the static
    // completed-turn line Claude Code leaves under a finished turn, the
    // `/loop` fire marker, and a wait line ABOVE a finished turn's line. A
    // wait line with no finished turn below it is live and still vetoes; so
    // does every wait line while the transcript is scrolled up, because the
    // newest turn end is then out of view.
    let scrolled_up = lines.iter().position(|l| SCROLLED_UP.is_match(l));
    let last_finished = match scrolled_up {
        Some(_) => None,
        None => last_painted_turn_end(lines),
    };
    for (row, line) in lines.iter().enumerate() {
        if is_completed_turn_line(line) || is_scheduled_task_line(line) {
            continue;
        }
        if last_finished.is_some_and(|end| row < end) && is_background_wait_line(line) {
            continue;
        }
        if let Some(ch) = line
            .chars()
            .find(|ch| *ch != '·' && SPINNER_GLYPHS.contains(ch))
        {
            let shown: String = line.trim().chars().take(VETO_ROW_CHARS).collect();
            // Without this the log would blame the wait line for a stall that
            // the scrolled-up check caused.
            let why = match scrolled_up {
                Some(pill) if is_background_wait_line(line) => {
                    format!(" (row {pill} reads as a scrolled-up transcript)")
                }
                _ => String::new(),
            };
            return Some(format!("spinner glyph `{ch}` on row {row}: {shown}{why}"));
        }
    }

    // (3) prompt marker visible — remember its row for (4). The BOTTOM-most
    // `❯` row is the input box (as `snapshot_shows_dialog` reads it): an
    // earlier one is transcript — a `❯ <your message>` echo in scrollback —
    // and taking it would make (4) pass for a cursor up in streaming output.
    // Bottom-most is never below the top-most, so this only ever vetoes more.
    let Some(prompt_row) = lines.iter().rposition(|l| l.contains(PROMPT_MARKER)) else {
        // No visible input prompt ⇒ can't confirm ready-for-input ⇒ not idle.
        return Some("no `❯` prompt row on screen".to_string());
    };

    // (4) cursor in the input area (at/below the prompt row).
    ((cursor_row as usize) < prompt_row)
        .then(|| format!("cursor on row {cursor_row}, above the `❯` prompt row {prompt_row}"))
}

/// Is `line` the static line Claude Code leaves on screen once a turn has
/// FINISHED — `✻ Cogitated for 9m 42s · done 6:36 AM`,
/// `✻ Churned for 1m 31s · done 7:49 AM` (2.1.310; shape
/// `<glyph> <Verb>ed for <duration>[ · done <time>]`)?
///
/// It carries the same glyph as the live spinner, so a glyph-only veto read
/// every finished session as busy for as long as the line stayed painted —
/// i.e. forever, until the next turn. The live spinner line differs in shape,
/// never only in glyph: a present-tense verb with an ellipsis and an elapsed
/// counter in parentheses (`✻ Cogitating… (12s · ↑ 1.2k tokens · esc to
/// interrupt)`). So this accepts ONLY the exact completed shape:
///
/// * a spinner glyph, then ONE alphabetic word (the verb — not checked for an
///   `-ed` ending, because Claude Code's verb list includes irregular forms),
/// * then `for` and a duration made solely of `<digits><unit>` tokens
///   (`h`/`m`/`s`, e.g. `9m 42s`, `45s`, `1h 2m 3s`),
/// * then nothing, or `· done` followed by the clock time.
///
/// Any ellipsis, parenthesis or other text anywhere on the line rejects it, so
/// a live spinner can never match. Conservative: a line that is not exactly
/// this shape keeps vetoing idle as before.
pub fn is_completed_turn_line(line: &str) -> bool {
    let trimmed = line.trim().trim_matches('│').trim();
    if trimmed.contains('…') || trimmed.contains("...") || trimmed.contains('(') {
        return false;
    }
    let mut chars = trimmed.chars();
    let Some(glyph) = chars.next() else {
        return false;
    };
    if glyph == '·' || !SPINNER_GLYPHS.contains(&glyph) {
        return false;
    }
    let rest = chars.as_str();
    // Split off an optional `· done <time>` tail.
    let (head, tail) = match rest.split_once('·') {
        Some((h, t)) => (h, Some(t)),
        None => (rest, None),
    };
    if let Some(tail) = tail {
        let mut words = tail.split_whitespace();
        if words.next() != Some("done") {
            return false;
        }
        // The clock time: `6:36 AM`, `18:02`. Digits, colons and an AM/PM.
        // A turn that ended on an earlier day dates it first, in the locale's
        // words: `done Tuesday 9:26 PM`, `done Wednesday, Oct 28, 9:26 PM`,
        // `done Mittwoch, 21:26` (shapes from runner#2369) — so before the
        // clock, and only before it, a run of letters or of digits, each
        // optionally ending in `,`, is the date.
        let mut saw_time = false;
        for w in words {
            let is_clock = w.contains(':') && w.chars().all(|c| c.is_ascii_digit() || c == ':');
            let is_meridiem = matches!(w.to_ascii_uppercase().as_str(), "AM" | "PM");
            let date_word = w.strip_suffix(',').unwrap_or(w);
            let is_date = !saw_time
                && !date_word.is_empty()
                && (date_word.chars().all(char::is_alphabetic)
                    || date_word.chars().all(|c| c.is_ascii_digit()));
            if is_clock {
                saw_time = true;
            } else if !is_meridiem && !is_date {
                return false;
            }
        }
        if !saw_time {
            return false;
        }
    }
    // `<Verb>ed for <duration>`, tolerating a missing space after the glyph,
    // between the verb and `for`, and between `for` and the duration — a
    // grid row can lose a blank column (an orphaned wide-glyph half under a
    // cursor-forward move read `✻Brewed for2m 39s`). Every other check stays.
    let head = head.trim_start();
    let verb_end = head
        .char_indices()
        .find(|(_, c)| !c.is_alphabetic())
        .map_or(head.len(), |(i, _)| i);
    let (verb, after) = head.split_at(verb_end);
    let after = after.trim_start();
    let duration = if let Some(d) = after.strip_prefix("for") {
        if verb.is_empty() {
            return false;
        }
        d
    } else if after.starts_with(|c: char| c.is_ascii_digit()) {
        // `Brewedfor2m`: the verb run swallowed `for`.
        match verb.strip_suffix("for") {
            Some(v) if !v.is_empty() => after,
            _ => return false,
        }
    } else {
        return false;
    };
    // The duration must follow `for` directly or after blanks, never another
    // letter (`format`, `fortune`).
    if !duration.starts_with(|c: char| c.is_ascii_digit() || c.is_whitespace()) {
        return false;
    }
    let mut saw_duration = false;
    for w in duration.split_whitespace() {
        if !is_duration_token(w) {
            return false;
        }
        saw_duration = true;
    }
    saw_duration
}

/// The static marker Claude Code paints in the transcript each time a `/loop`
/// (scheduled) task fires: `✻ Running scheduled task (Nov 28 7:51am)`. It is
/// transcript, not a live spinner — it stays painted, unchanged, under every
/// later turn — yet it carries the spinner glyph AND a parenthesis, so
/// [`is_completed_turn_line`] rejects it and the glyph veto read every `/loop`
/// pane as busy forever (manual-test-loop iter 3: coord pushes to a `/loop`
/// session never landed, `pty_never_idle`).
///
/// Matched narrowly over the whole trimmed row by [`SCHEDULED_TASK_LINE`]:
/// a non-middot spinner glyph, the literal `Running scheduled task`, and a
/// parenthesised date + clock and nothing else — so no live spinner
/// (`✻ Thinking… (12s · esc to interrupt)`: an ellipsis, a `·`, a counter)
/// can match.
pub fn is_scheduled_task_line(line: &str) -> bool {
    let trimmed = line.trim().trim_matches('│').trim();
    SCHEDULED_TASK_LINE.is_match(trimmed)
}

/// `<glyph> Running scheduled task (<date words> <h:mm>[am|pm])`, anchored
/// at both ends. Date words are letters or digits, each optionally ending in
/// `,` (`Nov 28`, `Tuesday`, `Oct 28, 2026`); the clock is required.
static SCHEDULED_TASK_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[✻✶✳✽✢∗]\s*Running scheduled task \((?:(?:\p{L}+|\d+),? )+\d{1,2}:\d{2}(?:\s?[AaPp][Mm])?\)$",
    )
    .expect("SCHEDULED_TASK_LINE is a valid regex")
});

/// The line Claude Code prints when a turn ends while background agents still
/// run: `✻ Waiting for 1 background agent to finish`.
///
/// Unlike the two shapes above, these words alone do not say whether the
/// session is busy. Claude Code closes every turn with ONE line: this one when
/// agents are pending, the completed-turn line when none are. So as the newest
/// such line it is LIVE (the agent is running and its result will start a
/// turn), and once a later turn has closed with a completed-turn line it is
/// transcript. It stays painted either way, and [`idle_veto`] read a stale one
/// as busy for as long as nothing scrolled it off: the overlord got no cycle
/// for nine hours (plan `2026-12-25-a-stale-background-agent-wait-line-reads-
/// as-busy-so-the-overlord-is-never-prompted`).
///
/// This matches the shape only; [`idle_veto`] decides staleness by position.
/// Any other wording does not match, so it keeps vetoing.
pub fn is_background_wait_line(line: &str) -> bool {
    BACKGROUND_WAIT_LINE.is_match(line.trim())
}

/// `<glyph> Waiting for <n> background agent[s] to finish`, anchored at both
/// ends.
static BACKGROUND_WAIT_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[✻✶✳✽✢∗]\s*Waiting for \d+ background agents? to finish$")
        .expect("BACKGROUND_WAIT_LINE is a valid regex")
});

/// How much of a vetoing row [`idle_veto`] quotes.
const VETO_ROW_CHARS: usize = 80;

/// The pill Claude Code paints over the transcript while it is scrolled up:
/// `Jump to bottom (ctrl+end) ↓`, seen in captured panes. The input box stays
/// on screen then, but a newer wait line can be below the view, so the last
/// turn end on screen proves nothing. A missed pill would read idle, so this
/// also takes the two other labels it may carry (not captured), a row ending
/// in the pill's arrow, and rows that lost their blanks. A wrong match only
/// keeps the pane busy.
static SCROLLED_UP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)jump\s*to\s*bottom|waiting\s*for\s*your\s*answer|\d+\s*new\s*messages?\s*(?:\(|↓|$)|↓\s*$",
    )
    .expect("SCROLLED_UP is a valid regex")
});

/// The newest completed-turn line that Claude Code itself painted, in column 0.
/// This is the evidence that clears a wait line above it, so it is stricter than
/// [`is_completed_turn_line`]: assistant text and tool output are indented, and
/// a quoted `✻ Cooked for 9s · done 9:26 PM` must not clear a live wait. `None`
/// also when the row under the newest one starts with `·`: a narrow pane wrapped
/// its `· 1 shell still running` tail there, and an older turn end proves nothing.
fn last_painted_turn_end(lines: &[String]) -> Option<usize> {
    let end = lines
        .iter()
        .rposition(|l| l.starts_with(SPINNER_GLYPHS) && is_completed_turn_line(l))?;
    let wrapped_tail = lines
        .get(end + 1)
        .is_some_and(|next| next.trim_start().starts_with('·'));
    (!wrapped_tail).then_some(end)
}

/// `9m`, `42s`, `1h`, `1d`, or several glued together (`2m39s`).
fn is_duration_token(w: &str) -> bool {
    let mut saw_unit = false;
    let mut digits = 0usize;
    for c in w.chars() {
        if c.is_ascii_digit() {
            digits += 1;
        } else if matches!(c, 'd' | 'h' | 'm' | 's') && digits > 0 {
            digits = 0;
            saw_unit = true;
        } else {
            return false;
        }
    }
    saw_unit && digits == 0
}

/// Key hints Claude Code prints beneath a dialog's choices — its own CHROME,
/// not prose, so they do not turn up in an ordinary finished turn. Shared with
/// `terminal::graceful_exit`'s prompt-ready checks, which scan for the same
/// hints. Lowercased before match.
///
/// The last five are the other dialogs' key hints (a select list, a detail
/// view, a menu that closes or exits, a nested step), ported from runner#2369.
pub const DIALOG_CHROME_MARKERS: &[&str] = &[
    "esc to cancel",
    "enter to confirm",
    "enter to select",
    "enter to view",
    "esc to close",
    "esc to exit",
    "esc to go back",
];

/// Literal text of Claude Code's workspace-trust dialog (both the current
/// "Quick safety check" wording and the older "Do you trust the files" one).
/// Lowercased before match.
pub const TRUST_DIALOG_MARKERS: &[&str] = &[
    "yes, i trust this folder",
    "quick safety check",
    "do you trust the files in this folder",
];

/// The question Claude Code asks about an untrusted `--add-dir` directory.
/// Lowercased before match.
///
/// NOT a [`TRUST_DIALOG_MARKERS`] entry: it only names a dialog that
/// [`snapshot_shows_dialog`] has already recognized by its key hint. As a
/// per-row marker it would miss the dialog on a narrow pane, where the
/// question wraps, and would make a dialog of an idle screen quoting it.
pub const ADDED_DIRECTORY_QUESTION: &str = "is this a directory you created or one you trust";

/// How many rows above the prompt/cursor a dialog-text scan reads: a dialog
/// prints its question and hints around its choices, while an idle turn's
/// transcript sits further up. The ONE value, shared with
/// `terminal::graceful_exit`'s prompt-ready scan.
pub const DIALOG_SCAN_ROWS: usize = 8;

/// Does the rendered screen show a Claude Code DIALOG — the workspace-trust
/// dialog, a tool-permission prompt, or any other select-one-of-N screen —
/// rather than the empty input prompt? Returns the marker that decided it.
///
/// [`snapshot_looks_idle`] cannot tell them apart: a dialog paints no
/// working indicator, and its selection pointer is the same `❯` glyph as the
/// input caret, so the trust dialog reads as an idle prompt. That is the
/// defect in coord finding `9089767f`: the looping-agent supervisor judged the
/// trust dialog idle and typed its cycle nudge into it; the nudge's
/// keystrokes answered the dialog with "No, exit" and `claude` exited.
/// Anything that is about to TYPE into a session (and press Enter) must check
/// this as well as idleness.
///
/// Both signals are anchored on the LAST `❯` row — the live input caret or
/// the dialog's selection pointer, whichever is painted at the bottom — so
/// transcript text higher up (a quoted dialog, an echoed `❯ 1. …` line) is
/// not mistaken for a live dialog:
/// 1. That row's text is a numbered choice (`❯ 1. Yes, I trust this folder`,
///    `❯ 1. Yes`) — the selected option of a dialog.
/// 2. Dialog chrome ([`DIALOG_CHROME_MARKERS`]) or trust-dialog text
///    ([`TRUST_DIALOG_MARKERS`]) at or below a point [`DIALOG_SCAN_ROWS`]
///    rows above that row (the whole screen when there is no `❯`).
///
/// A dialog decided by its chrome is reported as [`ADDED_DIRECTORY_QUESTION`]
/// when the screen asks that question, because the key hint alone does not say
/// the session is waiting on trust. The label is a best guess: another dialog
/// under a transcript that quotes the question gets it too.
pub fn snapshot_shows_dialog(lines: &[String]) -> Option<&'static str> {
    let last_prompt = lines.iter().rposition(|l| l.contains(PROMPT_MARKER));
    if last_prompt
        .and_then(|r| lines.get(r))
        .is_some_and(|l| prompt_row_is_numbered_choice(l))
    {
        return Some("selected numbered choice on a `❯` row");
    }
    let first = last_prompt
        .map(|r| r.saturating_sub(DIALOG_SCAN_ROWS))
        .unwrap_or(0);
    for line in lines.iter().skip(first) {
        let lower = line.to_lowercase();
        if let Some(m) = DIALOG_CHROME_MARKERS
            .iter()
            .chain(TRUST_DIALOG_MARKERS)
            .find(|m| lower.contains(*m))
        {
            return Some(
                if DIALOG_CHROME_MARKERS.contains(m) && asks_about_an_added_directory(lines) {
                    ADDED_DIRECTORY_QUESTION
                } else {
                    m
                },
            );
        }
    }
    None
}

/// Does the screen carry [`ADDED_DIRECTORY_QUESTION`], on one row or wrapped?
fn asks_about_an_added_directory(lines: &[String]) -> bool {
    let text = lines
        .iter()
        .map(|l| l.trim())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    text.contains(ADDED_DIRECTORY_QUESTION)
}

/// `❯ 1. …`: the `❯` marker followed (after whitespace) by digits and `. `.
fn prompt_row_is_numbered_choice(line: &str) -> bool {
    let Some((_, after)) = line.split_once(PROMPT_MARKER) else {
        return false;
    };
    let body = after.trim_start_matches(|c: char| c.is_whitespace());
    let digits = body.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0
        && body
            .get(digits..)
            .is_some_and(|rest| rest.starts_with(". "))
}

/// Context-low grid markers. The percentage form
/// (`"Context left until auto-compact: N%"`) is threshold-gated via
/// [`snapshot_context_low`]; the bare forms trigger unconditionally.
const CONTEXT_LOW_BARE_MARKERS: &[&str] = &["context low"];
/// Prefix of the Claude Code auto-compact countdown status line (lowercased).
const AUTO_COMPACT_MARKER: &str = "until auto-compact:";

/// Decide whether the rendered screen shows a context-low signal that
/// warrants a fresh relaunch (kill + fresh `--session-id` + re-read journal).
///
/// Triggers when either:
/// - a bare `"context low"` marker is visible, OR
/// - the `"… until auto-compact: N%"` countdown is visible AND `N <=
///   threshold_pct`.
///
/// An auto-compact line whose percentage does not parse is IGNORED (fail
/// closed on relaunch — the every-K-cycles backstop in the lifecycle policy
/// still bounds context growth, so a missed marker only delays the relaunch,
/// it never wedges the loop).
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub fn snapshot_context_low(lines: &[String], threshold_pct: u32) -> bool {
    for line in lines {
        let lower = line.to_ascii_lowercase();
        for m in CONTEXT_LOW_BARE_MARKERS {
            if lower.contains(m) {
                return true;
            }
        }
        if let Some(idx) = lower.find(AUTO_COMPACT_MARKER) {
            if let Some(pct) = parse_leading_percentage(&lower[idx + AUTO_COMPACT_MARKER.len()..]) {
                if pct <= threshold_pct {
                    return true;
                }
            }
        }
    }
    false
}

/// Parse the first `N%` in `s` (skipping leading whitespace/noise up to the
/// first digit run). `None` when no `digits + '%'` shape is present.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn parse_leading_percentage(s: &str) -> Option<u32> {
    let start = s.find(|c: char| c.is_ascii_digit())?;
    let rest = &s[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if !rest[end..].starts_with('%') {
        return None;
    }
    rest[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|s| s.to_string()).collect()
    }

    // ── snapshot_looks_idle ──────────────────────────────────────────────

    #[test]
    fn idle_requires_prompt_marker() {
        // Clean screen but no ❯ prompt: cannot confirm ready-for-input.
        assert!(!snapshot_looks_idle(
            &lines(&["some output", "more output"]),
            1
        ));
        // Prompt visible, cursor on the prompt row: idle.
        assert!(snapshot_looks_idle(&lines(&["cycle done.", "❯ "]), 1));
    }

    #[test]
    fn processing_indicators_veto_idle() {
        for busy in [
            "✳ Reticulating splines… (esc to interrupt)",
            "  12.3k tokens · esc to interrupt",
            "Thinking…",
            "Compacting conversation",
            "summarizing prior messages",
        ] {
            let grid = lines(&[busy, "❯ "]);
            assert!(
                !snapshot_looks_idle(&grid, 1),
                "must be busy with line: {busy}"
            );
        }
    }

    #[test]
    fn spinner_glyphs_veto_idle_except_bare_middot() {
        assert!(!snapshot_looks_idle(&lines(&["✻ working", "❯ "]), 1));
        assert!(!snapshot_looks_idle(&lines(&["✶", "❯ "]), 1));
        // A bare middot in static UI must NOT veto (it is everywhere).
        assert!(snapshot_looks_idle(&lines(&["a · b", "❯ "]), 1));
    }

    /// The 2.1.310 finished-turn screen: the completed-turn line stays painted
    /// above the input box after every finished turn, with the same `✻` glyph
    /// the live spinner uses. It must read idle, or no session ever pauses.
    #[test]
    fn completed_turn_line_does_not_veto_idle() {
        for done in [
            "✻ Cogitated for 9m 42s · done 6:36 AM",
            "✻ Churned for 1m 31s · done 7:49 AM",
            "✻ Worked for 45s · done 18:02",
            "✻ Baked for 1h 2m 3s",
            "  ✻ Sautéed for 12s · done 9:01 pm",
            // A turn that ended on an earlier day (runner#2369's shapes).
            "✻ Brewed for 1d 2h 3m",
            "✻ Cooked for 9s · done Tuesday 9:26 PM",
            "✻ Cooked for 9s · done Wednesday, Oct 28, 9:26 PM",
            "✻ Cooked for 9s · done Mittwoch, 21:26",
        ] {
            let grid = lines(&[
                "● Done — the change is committed.",
                "",
                done,
                "",
                "────────────────────────────────────────",
                "❯\u{a0}",
                "────────────────────────────────────────",
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
            ]);
            assert!(is_completed_turn_line(done), "completed shape: {done:?}");
            assert!(snapshot_looks_idle(&grid, 5), "must be idle with: {done:?}");
        }
    }

    /// E2E: a hidden pane's grid lost blank columns (an orphaned wide-glyph
    /// half under a cursor-forward move). The completed-turn line still reads
    /// idle with those spaces missing; a live spinner missing them still reads
    /// busy.
    #[test]
    fn completed_turn_line_tolerates_missing_spaces() {
        for done in [
            "✻Brewed for2m 39s · done 11:46 AM",
            "✻ Brewedfor 2m 39s · done 11:46 AM",
            "✻Brewedfor2m39s · done 11:46 AM",
            "✻ Brewed for 2m 39s · done 11:46 AM",
        ] {
            assert!(is_completed_turn_line(done), "completed: {done:?}");
            assert!(snapshot_looks_idle(&lines(&[done, "❯ "]), 1), "{done:?}");
        }
        for busy in [
            "✻Brewing…(2m 39s · esc to interrupt)",
            "✻Brewing… (2m 39s)",
            "✻Brewed format",
            "✻ for2m 39s",
            "✻Brewed for2mx",
            "✻Brewed fortune 2m",
        ] {
            assert!(!is_completed_turn_line(busy), "not completed: {busy:?}");
            assert!(!snapshot_looks_idle(&lines(&[busy, "❯ "]), 1), "{busy:?}");
        }
    }

    /// The live spinner keeps vetoing idle — with or without the
    /// `esc to interrupt` text — and so does anything that merely resembles
    /// the completed line.
    #[test]
    fn live_spinner_shapes_still_veto_idle() {
        for busy in [
            "✻ Cogitating… (12s · ↑ 1.2k tokens · esc to interrupt)",
            "✻ Cogitating… (2m 3s · ↓ 4.5k tokens)",
            "✶ Pondering…",
            "✢ Reticulating... (5s)",
            "✻ Cogitated for 9m 42s · done 6:36 AM (esc to interrupt)",
            "✻ Cogitated for a while",
            "✻ Cogitated for 9m 42s · still going",
            "✻ Cogitated for",
            "✻ working",
            "✻ Thinking for 3s…",
            // A finished turn that left background work running is NOT idle
            // (main's `is_completed_turn_summary` read both of these as done).
            "✻ Worked for 1m 2s · 1 shell still running",
            "✻ Cogitated for 9m 42s · done 6:36 AM · 1 shell still running",
            "✻ Waiting for 1 background agent to finish",
            // Date words are read only BEFORE the clock, and a clock is still
            // required.
            "✻ Cooked for 9s · done 9:26 PM still running",
            "✻ Cooked for 9s · done Tuesday",
            "✻ Cooked for 9s · done Tuesday, 3 shells",
            "✻ Brewed for 1x 2h",
        ] {
            assert!(!is_completed_turn_line(busy), "not completed: {busy:?}");
            let grid = lines(&[busy, "❯ "]);
            assert!(!snapshot_looks_idle(&grid, 1), "must be busy: {busy:?}");
        }
        // A completed line from the last turn does not hide a live spinner
        // painted for the next one.
        let grid = lines(&[
            "✻ Cogitated for 9m 42s · done 6:36 AM",
            "✶ Pondering… (3s)",
            "❯ ",
        ]);
        assert!(!snapshot_looks_idle(&grid, 2));
    }

    /// The overlord's tab on 2026-12-25 (310x65), its prose shortened: an
    /// older turn closed on the wait line, the agent finished, and a later
    /// turn closed on a completed-turn line. Nothing runs, so it is idle.
    #[test]
    fn a_wait_line_above_a_finished_turn_reads_idle() {
        let grid = lines(&[
            "",
            "✻ Waiting for 1 background agent to finish",
            "",
            "● Agent \"next-move 254558bc\" finished · 18m 7s",
            "",
            "● Agent(next-move 5cecf0e1)",
            "  ⎿  Backgrounded agent (↓ to manage · ctrl+o to expand)",
            "",
            "● Agent \"next-move 5cecf0e1\" finished · 58m 54s",
            "",
            "● Cycle 2 is done and journaled.",
            "",
            "✻ Brewed for 1h 20m 41s · done 1:35 AM",
            "",
            "──────────────────────────────────────────",
            "❯ Run your next cycle now.",
            "──────────────────────────────────────────",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
        ]);
        assert_eq!(idle_veto(&grid, 15), None);

        for wait in [
            "✻ Waiting for 1 background agent to finish",
            "✻ Waiting for 12 background agents to finish",
            "✶Waiting for 2 background agents to finish",
        ] {
            assert!(is_background_wait_line(wait), "{wait:?}");
            let grid = lines(&[wait, "✻ Cooked for 16s · done 10:30 AM", "❯ "]);
            assert_eq!(idle_veto(&grid, 2), None, "{wait:?}");
        }
        // Several stale waits, the finished turn last.
        let grid = lines(&[
            "✻ Waiting for 2 background agents to finish",
            "✻ Waiting for 1 background agent to finish",
            "✻ Cooked for 16s",
            "❯ ",
        ]);
        assert_eq!(idle_veto(&grid, 3), None);
        // The LAST finished turn decides, not one above the wait.
        let grid = lines(&[
            "✻ Cooked for 9s · done 10:12 AM",
            "✻ Waiting for 1 background agent to finish",
            "✻ Cooked for 16s · done 10:30 AM",
            "❯ ",
        ]);
        assert_eq!(idle_veto(&grid, 3), None);
    }

    /// The reason quotes at most [`VETO_ROW_CHARS`] of the row, cut on a
    /// character boundary.
    #[test]
    fn a_veto_quotes_only_the_start_of_a_long_row() {
        let row = format!("✻ {}", "é".repeat(300));
        assert_eq!(
            idle_veto(&lines(&[&row, "❯ "]), 1),
            Some(format!(
                "spinner glyph `✻` on row 0: ✻ {}",
                "é".repeat(VETO_ROW_CHARS - 2)
            ))
        );
    }

    /// The wait line as the newest turn end is a session whose agent is still
    /// running. The first screen is a real one (101x20, 2026-12-25), prose
    /// shortened.
    #[test]
    fn a_live_wait_line_still_vetoes_idle() {
        let wait = "✻ Waiting for 1 background agent to finish";
        let done = "✻ Cooked for 16s · done 10:30 AM";
        let live = lines(&[
            "  An agent is working on it now.",
            "",
            wait,
            "                                         5% until auto-compact",
            "─────────────────────────────────────────────────── overlord ─",
            "❯ ",
            "──────────────────────────────────────────────────────────────",
            "  ⏵⏵ bypass permissions on · 3 background tasks · ↓ to manage",
            "",
            "  ● main",
            "  ◯ general-purpose  Writing a script          4m 39s · ↓ 225.3k tokens",
        ]);
        assert!(idle_veto(&live, 5)
            .unwrap()
            .starts_with("spinner glyph `✻` on row 2"));

        for (why, rows) in [
            ("the finished turn is the OLDER one", vec![done, wait, "❯ "]),
            (
                "a newer wait below the finished turn",
                vec![wait, done, wait, "❯ "],
            ),
            (
                "a finished turn quoted in indented assistant text",
                vec![wait, "  ✻ Cooked for 16s · done 10:30 AM", "❯ "],
            ),
            (
                "the later turn's shell tail wrapped onto the next row",
                vec![wait, done, "· 1 shell still running", "❯ "],
            ),
            (
                "that wrapped tail, with an older finished turn above it",
                vec![wait, done, done, "· 1 shell still running", "❯ "],
            ),
            (
                "the later turn left a shell running",
                vec![
                    wait,
                    "✻ Cooked for 16s · done 10:30 AM · 1 shell still running",
                    "❯ ",
                ],
            ),
            (
                "a new turn is running below both",
                vec![wait, done, "✶ Pondering… (3s)", "❯ "],
            ),
        ] {
            let cursor = (rows.len() - 1) as u16;
            assert!(idle_veto(&lines(&rows), cursor).is_some(), "{why}");
        }
        assert_eq!(idle_veto(&lines(&[wait, done, "", "❯ "]), 3), None);
        // Scrolled up, a newer wait line can be below the view.
        for pill in [
            "                 Jump to bottom (ctrl+end) ↓",
            "old text         Jump tobottom (ctrl+end) ↓ more old text",
            "                 3 new messages (ctrl+end) ↓",
            "                 3 new messages",
            "                 Waiting for your answer",
            "                 Some later label (ctrl+end) ↓",
        ] {
            let grid = lines(&[wait, done, "  some text", pill, "❯ "]);
            let veto = idle_veto(&grid, 4).expect(pill);
            assert!(veto.contains("(row 3 reads as a scrolled-up"), "{veto}");
        }
        // Wording that was never seen is not taken for the wait line.
        for other in [
            "✻ Waiting for 1 background agent to finish (esc to interrupt)",
            "✻ Waiting for 1 background agent to finish · 1 shell still running",
            "✻ Waiting for 1 workflow to finish",
            "✻ Waiting for background agents to finish",
            "✻ Waiting for 1 background agent",
            "✻ Waiting…",
            "· Waiting for 1 background agent to finish ✻",
        ] {
            assert!(!is_background_wait_line(other), "{other:?}");
            let grid = lines(&[other, done, "❯ "]);
            assert!(idle_veto(&grid, 2).is_some(), "{other:?}");
        }
    }

    /// A `❯ <message>` echo in scrollback is not the input box: with the
    /// cursor up in streaming output, between the echo and the real prompt,
    /// the screen is busy.
    #[test]
    fn a_scrollback_prompt_echo_does_not_stand_in_for_the_input_row() {
        let grid = lines(&[
            "❯ Run the shell command and report back",
            "  streaming answer text",
            "  more streaming answer text",
            "❯ ",
        ]);
        assert!(!snapshot_looks_idle(&grid, 1), "cursor in streaming output");
        assert!(idle_veto(&grid, 1).unwrap().contains("prompt row 3"));
        assert!(snapshot_looks_idle(&grid, 3), "cursor on the input row");
    }

    #[test]
    fn idle_veto_names_the_check_that_fired() {
        let v = |rows: &[&str], c: u16| idle_veto(&lines(rows), c);
        assert_eq!(v(&["done", "❯ "], 1), None);
        assert!(v(&["  12.3k tokens · esc to interrupt", "❯ "], 1)
            .unwrap()
            .starts_with("processing indicator `esc to interrupt`"));
        assert!(v(&["✶ Pondering", "❯ "], 1)
            .unwrap()
            .starts_with("spinner glyph `✶` on row 0"));
        assert_eq!(v(&["out"], 0).unwrap(), "no `❯` prompt row on screen");
        assert_eq!(
            v(&["a", "❯ "], 0).unwrap(),
            "cursor on row 0, above the `❯` prompt row 1"
        );
        // The completed-turn line names no veto.
        assert_eq!(v(&["✻ Cooked for 16s · done 10:30 AM", "❯ "], 1), None);
    }

    #[test]
    fn a_completed_turn_summary_row_does_not_veto_idle() {
        // Real rows Claude Code leaves in the scrollback after a turn ends.
        for done in [
            "✻ Worked for 1m 23s · done 1:44 PM",
            "✻ Churned for 40s",
            "  ✶ Cooked for 2h 3m 4s",
        ] {
            assert!(
                snapshot_looks_idle(&lines(&[done, "", "❯ "]), 2),
                "a finished-turn summary must not read as a spinner: {done}"
            );
        }
        // A LIVE spinner row still vetoes, even beside a summary row.
        assert!(!snapshot_looks_idle(
            &lines(&["✻ Worked for 1m 23s", "✢ Beaming… (34s)", "❯ "]),
            2
        ));
        // A glyph row that merely mentions "for" is not a summary.
        assert!(!snapshot_looks_idle(
            &lines(&["✻ working for you", "❯ "]),
            1
        ));
        assert!(!snapshot_looks_idle(&lines(&["✻ Worked for", "❯ "]), 1));
    }

    /// The settled screen of the `/loop` peer session message-b (manual-test-
    /// loop iter 3), read from the primary runner's terminal buffer on
    /// 2026-11-28. Every fire leaves a static `✻ Running scheduled task (…)`
    /// row; before this fix its glyph vetoed idle forever and the coord push
    /// was gated `pty_never_idle`.
    #[test]
    fn a_loop_session_screen_with_scheduled_task_rows_reads_idle() {
        let grid = lines(&[
            "● The inbox is empty and nothing was pushed into my pane, the fourth empty",
            "  poll since the iter 3 reply.",
            "",
            "✻ Churned for 11s · done 7:42 AM",
            "",
            "✻ Running scheduled task (Nov 28 7:46am)",
            "",
            "  Called coord-mcp ",
            "",
            "● The inbox is empty and nothing was pushed into my pane, the fifth empty ",
            "  poll since the iter 3 reply.",
            "",
            "✻ Baked for 12s · done 7:46 AM",
            "",
            "✻ Running scheduled task (Nov 28 7:51am)",
            "",
            "  Called coord-mcp ",
            "",
            "● The inbox is empty and nothing was pushed into my pane, the sixth empty ",
            "  poll since the iter 3 reply.",
            "",
            "✻ Sautéed for 10s · done 7:51 AM",
            "",
            "────────────────────────────────────────────────────────────── message-b ─",
            "❯ ",
            "──────────────────────────────────────────────────────────────────────────",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
        ]);
        assert_eq!(idle_veto(&grid, 24), None);

        for marker in [
            "✻ Running scheduled task (Nov 28 7:27am)",
            "✻ Running scheduled task (Nov 28 3:15am)",
            "  ✶ Running scheduled task (Tuesday 9:26 PM)",
            "✻Running scheduled task (Oct 28, 2026 18:02)",
            "│ ✻ Running scheduled task (Nov 28 7:51am) │",
        ] {
            assert!(is_scheduled_task_line(marker), "marker: {marker:?}");
            assert_eq!(idle_veto(&lines(&[marker, "❯ "]), 1), None, "{marker:?}");
        }
    }

    /// The scheduled-task exemption is anchored: a live spinner — including
    /// one painted while a scheduled task runs — still vetoes idle.
    #[test]
    fn scheduled_task_exemption_does_not_hide_a_live_spinner() {
        for busy in [
            "✻ Thinking… (12s · esc to interrupt)",
            "✢ Blanching… (7s · ↓ 72 tokens)",
            "✻ Running scheduled task… (3s)",
            "✻ Running scheduled task (Nov 28 7:51am) · Blanching…",
            "✻ Running scheduled task (Nov 28 7:51am)✢ Blanching…",
            "✻ Running scheduled task (12s · esc to interrupt)",
            "✻ Running scheduled task (3s)",
            "✻ Running scheduled task",
            "✻ Running scheduled tasks (Nov 28 7:51am)",
            "· Running scheduled task (Nov 28 7:51am) ✻",
            "x ✻ Running scheduled task (Nov 28 7:51am)",
        ] {
            assert!(!is_scheduled_task_line(busy), "not a marker: {busy:?}");
        }
        for busy in [
            "✻ Thinking… (12s · esc to interrupt)",
            "✢ Blanching… (7s · ↓ 72 tokens)",
            "✻ Running scheduled task (3s)",
            "✻ Running scheduled task (Nov 28 7:51am)✢ Blanching…",
        ] {
            assert!(idle_veto(&lines(&[busy, "❯ "]), 1).is_some(), "{busy:?}");
        }
        // A marker row does not hide a live spinner on the next row.
        let grid = lines(&[
            "✻ Running scheduled task (Nov 28 7:51am)",
            "",
            "✶ Pondering… (3s)",
            "❯ ",
        ]);
        assert!(idle_veto(&grid, 3)
            .unwrap()
            .starts_with("spinner glyph `✶` on row 2"));
    }

    #[test]
    fn the_merge_shepherd_idle_screen_with_a_non_ascii_verb_reads_idle() {
        // The settled screen the merge shepherd's tab sat on for two days
        // (2026-11-03 to 2026-11-05) while a pre-def4c43e8 runner never nudged
        // it, replayed from the tab's own PTY bytes. Claude Code's past-tense
        // verbs are not all ASCII ("Sautéed"), so the summary-row test must
        // stay Unicode-aware; the footer rows are the real ones too.
        let grid = lines(&[
            "  - Clauses not followed: none.",
            "",
            "✻ Sautéed for 4m 36s · done 3:36 PM",
            "",
            "──────────────────────────────── loop-Merge Shepherd ─",
            "❯ ",
            "───────────────────────────────────────────────────────",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)   ✔ Update installed · Restart to apply",
            "new task? /clear to save 188k tokens",
        ]);
        assert!(snapshot_looks_idle(&grid, 7));
    }

    #[test]
    fn cursor_above_prompt_row_is_not_idle() {
        let grid = lines(&["streaming output", "more", "❯ "]);
        // Cursor up in the output region ⇒ still painting ⇒ not idle.
        assert!(!snapshot_looks_idle(&grid, 0));
        // Cursor at/below the prompt row ⇒ idle.
        assert!(snapshot_looks_idle(&grid, 2));
    }

    // The next four cases came over from the deleted poller copy of this
    // predicate: they exercise the boxed input frame Claude Code actually
    // renders rather than a bare `❯` row.

    #[test]
    fn boxed_input_frame_with_cursor_on_the_prompt_row_is_idle() {
        let grid = lines(&[
            "Some earlier output line.",
            "Another line of a finished turn.",
            "",
            "╭──────────────────────────────────────────╮",
            "│ ❯                                          │",
            "╰──────────────────────────────────────────╯",
        ]);
        assert!(snapshot_looks_idle(&grid, 4));
    }

    #[test]
    fn working_line_vetoes_idle_even_with_a_boxed_prompt() {
        let grid = lines(&[
            "✻ Thinking…",
            "  Reticulating splines… (esc to interrupt)",
            "│ ❯                                          │",
        ]);
        assert!(!snapshot_looks_idle(&grid, 2));
    }

    #[test]
    fn static_middot_chrome_beside_a_boxed_prompt_is_idle() {
        let grid = lines(&[
            "Context · 42% used",
            "│ ❯                                          │",
        ]);
        assert!(snapshot_looks_idle(&grid, 1));
    }

    #[test]
    fn streaming_output_with_no_prompt_is_not_idle() {
        let grid = lines(&[
            "Here is a long answer still being written",
            "and another line of output",
            "and more output",
        ]);
        assert!(!snapshot_looks_idle(&grid, 2));
    }

    #[test]
    fn empty_or_booting_grid_is_not_idle() {
        // A just-spawned tab (blank grid) must read NOT idle — conservative.
        assert!(!snapshot_looks_idle(&lines(&["", "", ""]), 0));
        assert!(!snapshot_looks_idle(&[], 0));
    }

    // ── snapshot_shows_dialog ────────────────────────────────────────────

    /// Claude Code's workspace-trust dialog as the runner's grid renders it
    /// (coord finding `9089767f`): literal rows, cursor parked on the
    /// selected choice (row 13).
    fn trust_dialog() -> Vec<String> {
        lines(&[
            "────────────────────────────────────────────────────────────────",
            " Accessing workspace:",
            "",
            " C:\\Users\\jspin\\.qontinui\\runner\\looping-agents\\merge-shepherd",
            "",
            " Quick safety check: Is this a project you created or one you trust? (Like your",
            " own code, a well-known open source project, or work from your team). If not,",
            " take a moment to review what's in this folder first.",
            "",
            " Claude Code'll be able to read, edit, and execute files here.",
            "",
            " Security guide",
            "",
            " ❯ 1. Yes, I trust this folder",
            "   2. No, exit",
            "",
            " Enter to confirm · Esc to cancel",
        ])
    }

    #[test]
    fn the_trust_dialog_fools_the_idle_predicate_but_is_a_dialog() {
        let grid = trust_dialog();
        // The defect: no working indicator, a `❯` row, cursor on it => "idle".
        assert!(snapshot_looks_idle(&grid, 13));
        // The guard: it is a dialog, so nothing may type Enter into it.
        assert_eq!(
            snapshot_shows_dialog(&grid),
            Some("selected numbered choice on a `❯` row")
        );
    }

    #[test]
    fn the_trust_dialog_is_caught_by_its_text_without_the_pointer_row() {
        // A renderer that drew the selection differently still prints the
        // dialog's own text and chrome.
        let mut grid = trust_dialog();
        grid[13] = "   1. Yes, I trust this folder".to_string();
        assert_eq!(snapshot_shows_dialog(&grid), Some("quick safety check"));
        grid[5] = String::new();
        assert_eq!(
            snapshot_shows_dialog(&grid),
            Some("yes, i trust this folder")
        );
        grid[13] = String::new();
        assert_eq!(snapshot_shows_dialog(&grid), Some("esc to cancel"));
    }

    /// The dialog an untrusted `--add-dir` raises (coord finding `cf5eef24`),
    /// as Claude Code 2.1.357 paints it at 80 columns, where the question
    /// wraps, and at 150, where it does not.
    #[test]
    fn the_added_directory_dialog_is_named_at_any_width() {
        let narrow = lines(&[
            " Adding a new directory:",
            "",
            " C:/Users/me/.qontinui/runner/session-restore/spawn-prompts",
            "",
            " This session hasn't worked here before. Is this a directory you created or one",
            " you trust?",
            " Claude Code'll be able to read, edit, and execute files here. Its skills,",
            " commands, and agents load and can run commands, and so can the git settings of",
            " its repository. Your answer holds for this session. Starting Claude Code in",
            " this directory and trusting it there lasts, and covers its whole repository or",
            " everything below it.",
            "",
            " Learn more: https://code.claude.com/docs/en/permissions",
            "",
            " ❯ No, exit",
            "   Yes, add it",
            "",
            " enter to confirm · esc to exit",
        ]);
        let wide = lines(&[
            " Adding a new directory:",
            "",
            " C:/Users/me/.qontinui/runner/session-restore/spawn-prompts",
            "",
            " This session hasn't worked here before. Is this a directory you created or one you trust?",
            " Claude Code'll be able to read, edit, and execute files here. Its skills, commands, and agents load and can run commands, and so can the git",
            " settings of its repository. Your answer holds for this session. Starting Claude Code in this directory and trusting it there lasts, and covers its",
            " whole repository or everything below it.",
            "",
            " Learn more",
            "",
            " ❯ No, exit",
            "   Yes, add it",
            "",
            " enter to confirm · esc to exit",
        ]);
        for grid in [narrow, wide] {
            assert_eq!(snapshot_shows_dialog(&grid), Some(ADDED_DIRECTORY_QUESTION));
        }
    }

    /// The question names a dialog; it never makes one.
    #[test]
    fn an_idle_prompt_under_the_quoted_question_is_not_a_dialog() {
        let grid = lines(&[
            "● The dialog asks: Is this a directory you created or one you trust?",
            "│ ❯                                          │",
        ]);
        assert_eq!(snapshot_shows_dialog(&grid), None);
    }

    #[test]
    fn a_permission_prompt_is_a_dialog() {
        let grid = lines(&[
            " Bash command",
            "   gh pr list --state open",
            " Do you want to proceed?",
            " ❯ 1. Yes",
            "   2. Yes, and don't ask again for gh commands in this project",
            "   3. No, and tell Claude what to do differently (esc)",
        ]);
        assert!(snapshot_looks_idle(&grid, 3));
        assert_eq!(
            snapshot_shows_dialog(&grid),
            Some("selected numbered choice on a `❯` row")
        );
    }

    #[test]
    fn every_dialog_key_hint_is_a_dialog() {
        for hint in [
            "Esc to cancel",
            "Enter to confirm · Esc to cancel",
            "↑/↓ to navigate · Enter to select · Esc to go back",
            "Enter to view",
            "Esc to close",
            "Esc to exit",
        ] {
            let grid = lines(&[" Select a model", "   Sonnet", "❯ Opus", "", hint]);
            assert!(snapshot_shows_dialog(&grid).is_some(), "{hint}");
        }
    }

    #[test]
    fn the_idle_input_prompt_is_not_a_dialog() {
        let grid = lines(&[
            "● Cycle 12 complete — 3 PRs shepherded, journal updated.",
            "1. First, run the tests",
            "╭──────────────────────────────────────────╮",
            "│ ❯                                          │",
            "╰──────────────────────────────────────────╯",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
        ]);
        assert!(snapshot_looks_idle(&grid, 3));
        assert_eq!(snapshot_shows_dialog(&grid), None);
        // A typed draft that happens to start with a digit is not `1. ` shaped.
        let mut draft = grid.clone();
        draft[3] = "│ ❯ 12 PRs                                  │".to_string();
        assert_eq!(snapshot_shows_dialog(&draft), None);
    }

    #[test]
    fn dialog_text_quoted_far_up_the_transcript_is_not_a_dialog() {
        let mut rows = vec!["the dialog said: Enter to confirm · Esc to cancel".to_string()];
        rows.extend((0..10).map(|i| format!("transcript line {i}")));
        rows.push("│ ❯                                          │".to_string());
        assert_eq!(snapshot_shows_dialog(&rows), None);
        // An echoed `❯ 1. …` line up in the transcript is not the live row.
        let echoed = lines(&[
            "❯ 1. Fix the flaky test",
            "● Done.",
            "│ ❯                                          │",
        ]);
        assert_eq!(snapshot_shows_dialog(&echoed), None);
        // ...but the same text within reach of the prompt is.
        let near = lines(&["Enter to confirm · Esc to cancel", "│ ❯ │"]);
        assert_eq!(snapshot_shows_dialog(&near), Some("esc to cancel"));
    }

    // ── the idle `/clear` hint ───────────────────────────────────────────

    /// Claude Code's idle footer carries `tokens ·`, the working indicator's
    /// text. A finished pane at an empty prompt showing it must read idle
    /// (plan `2026-11-04-runner-finished-close-closes-nothing-on-any-box`
    /// Phase 3; adopted from runner#2369).
    #[test]
    fn the_clear_hint_footer_reads_idle() {
        for hint in [
            "  new task? /clear to save 320.4k tokens · Checking for updates",
            "  new task? /clear to save 1.2M tokens · ✔ Update installed · Restart to apply",
            "  new task? /clear to save 87,512 tokens · Checking for updates",
            "  new task? /clear to save 912 tokens · …",
            // Truncated to the pane's width: no `tokens ·` survives, so this
            // guards against a false busy rather than exercising the mask.
            "  new task? /clear to save 320.4… · Checking for updates",
        ] {
            let grid = lines(&[
                "● Done — the change is committed.",
                "",
                hint,
                "────────────────────────────────────────",
                "❯\u{a0}",
                "────────────────────────────────────────",
                "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
            ]);
            assert!(snapshot_looks_idle(&grid, 4), "must be idle with: {hint}");
            assert_eq!(snapshot_shows_dialog(&grid), None, "{hint}");
        }
    }

    /// Only the hint is masked: a real working indicator still vetoes, on
    /// the hint's own row or on any other.
    #[test]
    fn the_clear_hint_does_not_mask_real_work() {
        let hint = "  new task? /clear to save 320.4k tokens · Checking for updates";
        for busy in [
            "✻ Cogitating… (12s · ↑ 1.2k tokens · esc to interrupt)",
            "  12.3k tokens · esc to interrupt",
            "  4.5k tokens · thinking)",
            "Compacting conversation",
        ] {
            assert!(
                !snapshot_looks_idle(&lines(&[busy, hint, "❯ "]), 2),
                "must be busy with: {busy}"
            );
        }
        // An indicator on the hint's own row, outside the hint.
        let same_row = "new task? /clear to save 320.4k tokens · 2.0k tokens · esc";
        assert!(!snapshot_looks_idle(&lines(&[same_row, "❯ "]), 1));
        // `tokens ·` with no hint around it still vetoes.
        assert!(!snapshot_looks_idle(&lines(&["  2.0k tokens · ", "❯ "]), 1));
        // A hint-like string with no token count is not the hint.
        assert!(!snapshot_looks_idle(
            &lines(&["/clear to save tokens · now", "❯ "]),
            1
        ));
    }

    /// The hint can sit above a genuine dialog. Masking it must not make the
    /// dialog guard pass: the dialog is still a dialog.
    #[test]
    fn a_dialog_under_the_clear_hint_is_still_a_dialog() {
        let grid = lines(&[
            "  new task? /clear to save 320.4k tokens · Checking for updates",
            " Bash command",
            "   gh pr list --state open",
            " Do you want to proceed?",
            " ❯ 1. Yes",
            "   2. No, and tell Claude what to do differently (esc)",
            "",
            " Enter to confirm · Esc to cancel",
        ]);
        // With the hint masked the idle predicate reads this screen idle
        // (cursor on the `❯ 1. Yes` row), which is exactly why the dialog
        // guard must be the conjunct that refuses it.
        assert!(snapshot_looks_idle(&grid, 4));
        assert_eq!(
            snapshot_shows_dialog(&grid),
            Some("selected numbered choice on a `❯` row")
        );
    }

    // ── snapshot_context_low ─────────────────────────────────────────────

    #[test]
    fn context_low_bare_marker_triggers() {
        let grid = lines(&["Context low (12% remaining) · Run /compact", "❯ "]);
        assert!(snapshot_context_low(&grid, 15));
    }

    #[test]
    fn auto_compact_percentage_is_threshold_gated() {
        let low = lines(&["Context left until auto-compact: 8%"]);
        assert!(snapshot_context_low(&low, 15));
        let exact = lines(&["Context left until auto-compact: 15%"]);
        assert!(snapshot_context_low(&exact, 15), "boundary is inclusive");
        let plenty = lines(&["Context left until auto-compact: 42%"]);
        assert!(
            !snapshot_context_low(&plenty, 15),
            "healthy countdown must not trigger a relaunch"
        );
    }

    #[test]
    fn unparseable_auto_compact_line_is_ignored() {
        let grid = lines(&["context left until auto-compact: soon"]);
        assert!(!snapshot_context_low(&grid, 15));
        let grid2 = lines(&["until auto-compact: 8 percent"]);
        assert!(!snapshot_context_low(&grid2, 15));
    }

    #[test]
    fn clean_screen_is_not_context_low() {
        assert!(!snapshot_context_low(&lines(&["all good", "❯ "]), 15));
        assert!(!snapshot_context_low(&[], 15));
    }

    #[test]
    fn parse_leading_percentage_shapes() {
        assert_eq!(parse_leading_percentage(" 8%"), Some(8));
        assert_eq!(parse_leading_percentage("  15% left"), Some(15));
        assert_eq!(parse_leading_percentage("100%"), Some(100));
        assert_eq!(parse_leading_percentage("soon"), None);
        assert_eq!(parse_leading_percentage("8 percent"), None);
        assert_eq!(parse_leading_percentage(""), None);
    }
}
