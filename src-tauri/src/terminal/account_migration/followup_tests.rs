//! Tests for [`super`]: the Phase 2b stall decision, its evidence, and the
//! tail event.

use super::*;

/// Where a fixture puts the CLI's cursor; [`scr`] strips it.
const CURSOR: char = '▮';

/// `text` as the pane's screen, the cursor at the [`CURSOR`] mark (row,
/// character column) or, with no mark, at the start of the last row.
fn scr(text: &str) -> ScreenText {
    let mut lines = Vec::new();
    let mut cursor = None;
    for (row, line) in text.lines().enumerate() {
        if let Some(col) = line.chars().position(|c| c == CURSOR) {
            cursor = Some((row, col));
        }
        lines.push(line.replace(CURSOR, ""));
    }
    let (row, col) = cursor.unwrap_or((lines.len().saturating_sub(1), 0));
    ScreenText {
        lines,
        cursor_row: u16::try_from(row).unwrap(),
        cursor_col: u16::try_from(col).unwrap(),
        cursor_row_dim: None,
    }
}

/// The resumed pane as the 2026-10-22 hypothesis has it: the CLI's own
/// limit-wait banner, re-entered on `--resume`, the cursor in the idle box.
const LIMIT_WAIT: &str = "● Working on phase 3…\n\n  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n\n────────\n❯ ▮\n────────\n";

/// An ordinary CLI dialog: `Esc to cancel`, but no limit.
const PLAIN_DIALOG: &str =
    "Resume a conversation\n  ❯ session one\n    session two\n  Enter to select · Esc to cancel\n";

/// Something else entirely: a resume that never drew its prompt.
const BLANK_RESUME: &str = "$ claude --permission-mode bypassPermissions --resume abc\n\n";

#[test]
fn the_limit_wait_banner_is_recognised_and_a_plain_dialog_is_not() {
    assert!(screen_shows_limit_wait(&scr(LIMIT_WAIT)));
    assert!(screen_shows_limit_wait(&scr(
        "5-hour limit reached ∙ resets 3am · esc to cancel\n────────\n❯ ▮\n────────\n"
    )));
    assert!(
        !screen_shows_limit_wait(&scr("5-hour limit reached ∙ resets 3am · esc to cancel▮")),
        "no input box seen: a stall, never an Esc (round-17 review)"
    );
    assert!(!screen_shows_limit_wait(&scr(PLAIN_DIALOG)));
    assert!(!screen_shows_limit_wait(&scr(BLANK_RESUME)));
}

/// Mutation check per arm: swapping the `NotExhausted` and `Exhausted` arms
/// fails the first two asserts; dropping the `retried` guard fails the last.
#[test]
fn banner_on_a_not_exhausted_account_is_one_esc_and_one_retry() {
    assert_eq!(
        decide_stall(Some(&scr(LIMIT_WAIT)), Exhaustion::NotExhausted, false),
        StallAction::EscThenRetry
    );
}

#[test]
fn banner_on_an_exhausted_account_sends_no_esc() {
    assert_eq!(
        decide_stall(Some(&scr(LIMIT_WAIT)), Exhaustion::Exhausted, false),
        StallAction::Stalled(StallReason::LimitWaitOnExhaustedAccount)
    );
}

#[test]
fn banner_with_an_unknown_probe_sends_no_esc() {
    assert_eq!(
        decide_stall(Some(&scr(LIMIT_WAIT)), Exhaustion::Unknown, false),
        StallAction::Stalled(StallReason::LimitWaitExhaustionUnknown)
    );
}

#[test]
fn any_other_screen_is_a_stall() {
    for screen in [PLAIN_DIALOG, BLANK_RESUME] {
        assert_eq!(
            decide_stall(Some(&scr(screen)), Exhaustion::NotExhausted, false),
            StallAction::Stalled(StallReason::UnrecognisedScreen),
            "{screen:?}"
        );
    }
    assert_eq!(
        decide_stall(None, Exhaustion::NotExhausted, false),
        StallAction::Stalled(StallReason::ScreenUnreadable)
    );
}

/// At most one `Esc` and one retry: the retry's give-up is a stall even on the
/// very screen that earned the first `Esc`.
#[test]
fn a_second_give_up_is_a_stall_never_a_second_esc() {
    assert_eq!(
        decide_stall(Some(&scr(LIMIT_WAIT)), Exhaustion::NotExhausted, true),
        StallAction::Stalled(StallReason::RetryGaveUp)
    );
}

#[test]
fn the_evidence_line_is_the_banner_row_on_one_bounded_line() {
    assert_eq!(
        evidence_line(LIMIT_WAIT),
        "⎿ Usage limit reached · continuing automatically at 6pm · esc to cancel"
    );
    assert_eq!(
        evidence_line(BLANK_RESUME),
        "$ claude --permission-mode bypassPermissions --resume abc"
    );
    assert_eq!(evidence_line(""), "");
    let long = format!("{}\u{1b}[0m\n", "y".repeat(400));
    let line = evidence_line(&long);
    assert!(!line.chars().any(char::is_control));
    assert_eq!(
        line.chars().count(),
        EVIDENCE_MAX_CHARS + 1,
        "bounded + ellipsis"
    );
}

#[test]
fn the_screen_excerpt_keeps_the_bottom_rows_and_is_bounded() {
    let screen: String = (0..40).map(|i| format!("row {i}\n")).collect();
    let excerpt = screen_excerpt(&screen);
    assert!(excerpt.starts_with("row 25 ⏎"), "got {excerpt}");
    assert!(excerpt.ends_with("row 39"), "got {excerpt}");

    let wide: String = (0..20)
        .map(|i| format!("{i}{}\n", "z".repeat(300)))
        .collect();
    let excerpt = screen_excerpt(&wide);
    assert_eq!(excerpt.chars().count(), EXCERPT_MAX_CHARS + 1);
    assert!(excerpt.starts_with('…'));
    assert!(
        excerpt.ends_with(&"z".repeat(300)),
        "the bottom row survives"
    );
}

#[test]
fn the_stall_finding_has_the_door_shape_and_the_session_key() {
    let b = stall_finding_body(
        "4d7ecc60-83c1-4398-a5eb-d3640fb5417a",
        "bfca9a32",
        "C:\\claude\\.claude-niklas",
        StallReason::UnrecognisedScreen,
        "❯",
        false,
    );
    let mut keys: Vec<&str> = b.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["body", "kind", "resource_keys", "title", "topic"]);
    assert_eq!(
        b["resource_keys"],
        json!(["session:4d7ecc60-83c1-4398-a5eb-d3640fb5417a"])
    );
    assert!(b["title"]
        .as_str()
        .unwrap()
        .ends_with("(unrecognised-screen)"));
    assert!(b["body"].as_str().unwrap().contains("bfca9a32"));
}

fn post_migration() -> PostMigration {
    PostMigration {
        src_config_dir: "C:\\claude\\.claude-lukas".to_string(),
        dst_config_dir: "C:\\claude\\.claude-niklas".to_string(),
        claude_session_id: "4d7ecc60-83c1-4398-a5eb-d3640fb5417a".to_string(),
        new_terminal_id: "bfca9a32".to_string(),
        owner_record: crate::session::session_lifecycle_store::TerminalSessionRecord::bound_to_pane(
            "4d7ecc60-83c1-4398-a5eb-d3640fb5417a",
            "C:\\claude\\.claude-niklas",
            crate::session::session_lifecycle_store::ORIGIN_AUTHORITATIVE,
            None,
            crate::session::session_lifecycle_store::PaneBinding {
                terminal_id: "bfca9a32".to_string(),
                working_dir: None,
                page_id: "default".to_string(),
                zone_index: 0,
                title: None,
                provider: "claude".to_string(),
            },
        ),
        carried: TranscriptCopy {
            path: std::path::PathBuf::new(),
            main: session_carry::MainCarry::Copied,
            src_session_dir: std::path::PathBuf::new(),
            dst_session_dir: std::path::PathBuf::new(),
            transcript_offset: Some(0),
            session_dir: Default::default(),
            files: Vec::new(),
            subagents: Vec::new(),
            carried_from: std::path::PathBuf::new(),
        },
        auto_continue: false,
    }
}

/// An unread or ambiguous tail is UNKNOWN (`null`), never zero lines.
#[test]
fn the_tail_event_reports_unknown_as_null_never_zero() {
    let p = post_migration();
    let not_read = tail_event(&p, None, None);
    assert_eq!(not_read["transcriptTail"], "not-read");
    assert!(not_read["transcriptTailLines"].is_null());
    assert_eq!(not_read["transcriptTailDelivered"], false);

    let shorter = tail_event(
        &p,
        Some(&TailRescue::SourceShorter { len: 8, offset: 16 }),
        None,
    );
    assert_eq!(shorter["transcriptTail"], "source-shorter-unknown");
    assert!(shorter["transcriptTailLines"].is_null());

    let empty = tail_event(
        &p,
        Some(&TailRescue::Empty),
        Some(TailDelivery::NoneToDeliver),
    );
    assert_eq!(empty["transcriptTailLines"], 0);

    let scan = session_carry::tail::scan_tail(
        b"{\"type\":\"user\",\"promptSource\":\"typed\",\"message\":{\"content\":\"hi\"}}\nnot json\n",
    );
    let rescued = tail_event(
        &p,
        Some(&TailRescue::Rescued {
            path: std::path::PathBuf::from("C:/t/migration-tail/claude-lukas-1.jsonl"),
            bytes: 10,
            truncated: false,
            scan,
        }),
        Some(TailDelivery::Delivered),
    );
    assert_eq!(rescued["transcriptTail"], "rescued");
    assert_eq!(rescued["transcriptTailLines"], 2);
    assert_eq!(rescued["transcriptTailUnparseable"], 1);
    assert_eq!(rescued["transcriptTailDelivered"], true);
    assert_eq!(rescued["newTerminalId"], "bfca9a32");
}

// ---- 2026-10-23 review fixes ------------------------------------------------

/// Fix 1: a limit banner HIGH up with a dialog (or a draft) in the bottom rows
/// is not the limit-wait — an `Esc` there would cancel the dialog.
///
/// Mutation check: reading the whole screen in `screen_shows_limit_wait`
/// fails both assertions.
#[test]
fn a_banner_above_a_bottom_dialog_is_not_the_limit_wait() {
    let mut screen = String::from(
        "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n",
    );
    for i in 0..10 {
        screen.push_str(&format!("● later output {i}\n"));
    }
    let with_dialog = format!("{screen}{PLAIN_DIALOG}");
    assert!(!screen_shows_limit_wait(&scr(&with_dialog)));
    let with_draft = format!("{screen}────────\n❯ half-typed operator draft▮\n────────\n");
    assert!(!screen_shows_limit_wait(&scr(&with_draft)));
    assert_eq!(
        decide_stall(Some(&scr(&with_dialog)), Exhaustion::NotExhausted, false),
        StallAction::Stalled(StallReason::UnrecognisedScreen)
    );
}

/// Round-11 W3: the banner phrase and `esc to cancel` must share ONE row. A
/// replayed limit line directly above a short dialog (all of it inside the
/// bottom rows) is the dialog, and an `Esc` would cancel the operator's
/// choice; so is a real banner row with a numbered choice or dialog chrome
/// on another bottom row.
///
/// Mutation checks: matching the phrase and `esc to cancel` across the whole
/// bottom window again fails the first assertion; dropping the other-row
/// dialog check fails the second and third.
#[test]
fn a_limit_line_above_a_short_dialog_is_not_the_limit_wait() {
    let banner_over_dialog = format!("5-hour limit reached ∙ resets 3am\n{PLAIN_DIALOG}");
    assert!(!screen_shows_limit_wait(&scr(&banner_over_dialog)));
    assert_eq!(
        decide_stall(
            Some(&scr(&banner_over_dialog)),
            Exhaustion::NotExhausted,
            false
        ),
        StallAction::Stalled(StallReason::UnrecognisedScreen)
    );
    let wait_beside_dialog = format!(
        "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n{PLAIN_DIALOG}"
    );
    assert!(!screen_shows_limit_wait(&scr(&wait_beside_dialog)));
    let wait_beside_choice =
        "  ⎿  5-hour limit reached ∙ resets 3am · esc to cancel\n❯ 1. Yes\n  2. No\n";
    assert!(!screen_shows_limit_wait(&scr(wait_beside_choice)));
    assert!(
        screen_shows_limit_wait(&scr(LIMIT_WAIT)),
        "the real banner over the idle input box still is"
    );
}

/// Round-12 S6: the real banner directly over an input box holding an
/// unsent draft is not the limit wait, so no `Esc` (it could wipe the
/// draft); the placeholder is not a draft. Round-18 W2: a typed draft that
/// BEGINS like the placeholder is told apart by the cursor, which a typed
/// draft leaves after its text.
///
/// Mutation checks: dropping the draft term fails the first assertion;
/// dropping the cursor-column term fails the last.
#[test]
fn a_banner_over_an_unsent_draft_sends_no_esc() {
    let with_draft = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯ half-typed operator draft▮\n────────\n";
    assert!(!screen_shows_limit_wait(&scr(with_draft)));
    assert!(!esc_still_warranted(Some(&scr(with_draft))));
    assert_eq!(
        decide_stall(Some(&scr(with_draft)), Exhaustion::NotExhausted, false),
        StallAction::Stalled(StallReason::UnrecognisedScreen)
    );
    let placeholder = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯ ▮Try \"fix the tests\"\n────────\n";
    assert!(screen_shows_limit_wait(&scr(placeholder)));
    let try_draft = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯ Try \"cargo test\" first, then push▮\n────────\n";
    assert!(!screen_shows_limit_wait(&scr(try_draft)));
}

/// Round-13 S4: a prior prompt echoed above the banner, or a `❯ npm test`
/// quoted in output, is history — the wait is still recognised; the real
/// draft in the input box still blocks.
///
/// Mutation check: applying the draft rule to every bottom row (round 12)
/// fails the first two assertions.
#[test]
fn a_prompt_echoed_in_the_history_is_not_a_draft() {
    let echoed = "❯ run the tests and push\n  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯\u{a0}▮\n────────\n";
    assert!(screen_shows_limit_wait(&scr(echoed)));
    let quoted = "  Run it with:\n    ❯ npm test\n  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯ ▮\n────────\n";
    assert!(screen_shows_limit_wait(&scr(quoted)));
    let drafted = "❯ run the tests and push\n  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯ half-typed operator draft▮\n────────\n";
    assert!(!screen_shows_limit_wait(&scr(drafted)));
}

/// Round-14 W1: a draft with NO box rules around it (an unfamiliar rule
/// glyph, or a single rule) blocks. Since round 18 an EMPTY `❯` row with no
/// rules, or one, blocks too: the box is not seen, so the gate fails closed.
///
/// Mutation check: dropping the two-rule term fails the last two assertions.
#[test]
fn a_box_without_both_rules_is_not_a_wait() {
    let bare = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n❯ half-typed operator draft▮\n";
    assert!(!screen_shows_limit_wait(&scr(bare)));
    let one_rule = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n════════\n❯ half-typed operator draft▮\n";
    assert!(!screen_shows_limit_wait(&scr(one_rule)));
    let idle_bare =
        "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n❯ ▮\n";
    assert!(!screen_shows_limit_wait(&scr(idle_bare)));
    let idle_one_rule = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯ ▮\n  ? for shortcuts\n";
    assert!(!screen_shows_limit_wait(&scr(idle_one_rule)));
}

/// Round-16 W1: the banner drawn UNDER the input box (a status line) still
/// has the box's draft seen, wherever the banner is; an empty box there is
/// still the wait.
///
/// Mutation check: reading the draft only on rows below the banner (round
/// 14) fails the first assertion.
#[test]
fn a_draft_above_a_status_line_banner_blocks() {
    let drafted = "────────\n❯ half-typed operator draft▮\n────────\n  Usage limit reached · continuing automatically at 6pm · esc to cancel\n";
    assert!(!screen_shows_limit_wait(&scr(drafted)));
    let idle = "────────\n❯ ▮\n────────\n  Usage limit reached · continuing automatically at 6pm · esc to cancel\n";
    assert!(screen_shows_limit_wait(&scr(idle)));
}

/// Round-17 W1 and S3: the idle input box must be SEEN. A long draft under
/// a status-line banner that scrolled its `❯` out of the bottom rows, a draft
/// whose first line is empty but which continues below, and an input mode
/// drawn with another marker all leave no idle box: no `Esc`.
///
/// The cursor is where the CLI leaves it: after the wrapped draft, and on
/// the bash-mode row; on the continued draft it is parked back on the `❯`
/// row, the worst case.
///
/// Mutation checks: reading the cursor row as idle without the `❯` test
/// fails the first and last assertions; dropping the rule-below term fails
/// the second.
#[test]
fn a_draft_the_gate_cannot_see_whole_is_not_a_wait() {
    let wrapped = format!(
        "────────\n❯ please refactor the module\n{}  and the end of it▮\n────────\n  Usage limit reached · continuing automatically at 6pm · esc to cancel\n",
        "  and keep going with more of the instruction\n".repeat(6)
    );
    assert!(!screen_shows_limit_wait(&scr(&wrapped)));
    let continued = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯ ▮\n  second line of a draft\n────────\n";
    assert!(!screen_shows_limit_wait(&scr(continued)));
    let bash_mode = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n! git status▮\n────────\n";
    assert!(!screen_shows_limit_wait(&scr(bash_mode)));
}

/// Round-17 W2: a status line under the box that ENDS in `❯` (a
/// starship-style prompt) is not the input row, so the draft above it is
/// still read; the idle box above it is still the wait. Nor is such a row
/// the input when the cursor sits on it between two rules.
///
/// Mutation check: dropping the `is_prompt_row` term from
/// `row_is_idle_input_at` fails the last assertion.
#[test]
fn a_status_line_ending_in_the_marker_does_not_hide_the_draft() {
    let screen = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯ half-typed operator draft▮\n────────\n~/proj on main ❯\n";
    assert!(!screen_shows_limit_wait(&scr(screen)));
    let idle = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯ ▮\n────────\n~/proj on main ❯\n";
    assert!(screen_shows_limit_wait(&scr(idle)));
    let shell_in_box = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n~/proj on main ❯ ▮\n────────\n";
    assert!(!screen_shows_limit_wait(&scr(shell_in_box)));
}

/// Round-18 W1: a `❯` row that is NOT the input box — quoted in output above
/// a bash-mode draft (bare, or reading like the placeholder), or a draft's
/// own last line — never stands in for it. The cursor is where the CLI
/// leaves it: after the bash-mode text, and on the draft's last line.
///
/// The cursor row and the two rules each refuse these on their own.
/// Mutation checks: dropping the two-rule term fails the third; reading the
/// lowest `❯` row instead of the cursor's row, with the two-rule term also
/// dropped, fails the first two.
#[test]
fn a_marker_row_that_is_not_the_input_box_is_not_a_wait() {
    let quoted_over_bash = "  Run it in a shell:\n    ❯\n────────\n! git push --force▮\n────────\n  Usage limit reached · continuing automatically at 6pm · esc to cancel\n";
    assert!(!screen_shows_limit_wait(&scr(quoted_over_bash)));
    let placeholder_over_bash = "  ❯ Try \"fix lint\"\n────────\n! rm -rf build▮\n────────\n  Usage limit reached · continuing automatically at 6pm · esc to cancel\n";
    assert!(!screen_shows_limit_wait(&scr(placeholder_over_bash)));
    let bare_last_line = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n────────\n❯ paste of my shell:\n  ❯ ▮\n────────\n";
    assert!(!screen_shows_limit_wait(&scr(bare_last_line)));
}

/// Round-18 S3: any other bottom row with an `esc to …` hint is a view the
/// `Esc` would close, not the wait.
///
/// Mutation check: dropping the `esc to ` term fails it.
#[test]
fn an_esc_bound_hint_beside_the_banner_is_not_a_wait() {
    let view = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n  Search sessions\n────────\n❯ ▮\n────────\n  esc to go back\n";
    assert!(!screen_shows_limit_wait(&scr(view)));
}

/// Fix 2: the `Esc` needs the banner STILL in the bottom rows on the re-read,
/// and no turn under way; an unreadable re-read never authorizes it.
///
/// Mutation checks: dropping the gate's `esc to ` term (which reads the
/// turn's `esc to interrupt`) fails the turn-started case; returning `true`
/// for `None` fails the last.
#[test]
fn the_esc_is_sent_only_while_the_re_read_still_shows_the_banner() {
    assert!(esc_still_warranted(Some(&scr(LIMIT_WAIT))));
    let turn_started = "  ⎿  Usage limit reached · continuing automatically at 6pm · esc to cancel\n✻ Working… (esc to interrupt)\n────────\n❯ ▮\n────────\n";
    assert!(!esc_still_warranted(Some(&scr(turn_started))));
    assert!(!esc_still_warranted(Some(&scr(PLAIN_DIALOG))));
    assert!(!esc_still_warranted(Some(&scr(BLANK_RESUME))));
    assert!(!esc_still_warranted(None));
}

/// Fix 5: a failed PTY write of the nudge is a stall with its own reason,
/// never a silent end; a give-up carries its refusal on.
///
/// Mutation check: mapping `SubmitFailed` to `Done` fails the first assertion.
#[test]
fn a_failed_nudge_write_is_a_stall() {
    assert_eq!(
        nudge_step(IdlePromptOutcome::SubmitFailed("broken pipe".into())),
        NudgeStep::Stalled(StallReason::SubmitFailed)
    );
    assert_eq!(StallReason::SubmitFailed.as_str(), "submit-failed");
    for done in [
        IdlePromptOutcome::Submitted,
        IdlePromptOutcome::AlreadyBusy,
        IdlePromptOutcome::TerminalGone,
    ] {
        assert_eq!(nudge_step(done), NudgeStep::Done);
    }
    assert_eq!(
        nudge_step(IdlePromptOutcome::GaveUp {
            last_refusal: "x".into()
        }),
        NudgeStep::GaveUp {
            last_refusal: "x".into()
        }
    );
}

/// Fix 10: each reason's finding says what the runner actually did — the
/// `Esc` it sent (or attempted, or withheld), or that it typed nothing.
///
/// Mutation check: one shared wording for every reason fails the
/// distinctness assertion; wording `RetryGaveUp` without `esc_sent` fails
/// the withheld-Esc assertion.
#[test]
fn the_stall_finding_wording_follows_the_reason() {
    let body = |reason: StallReason, esc_sent: bool| {
        stall_finding_body("s", "t", "C:/a", reason, "row", esc_sent)["body"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let all = [
        StallReason::ScreenUnreadable,
        StallReason::UnrecognisedScreen,
        StallReason::LimitWaitOnExhaustedAccount,
        StallReason::LimitWaitExhaustionUnknown,
        StallReason::EscNotDelivered,
        StallReason::RetryGaveUp,
        StallReason::SubmitFailed,
    ];
    let bodies: std::collections::HashSet<String> = all.iter().map(|r| body(*r, true)).collect();
    assert_eq!(bodies.len(), all.len(), "one wording per reason");
    assert!(body(StallReason::EscNotDelivered, false).contains("attempted ONE Esc"));
    assert!(body(StallReason::RetryGaveUp, true).contains("sent ONE Esc"));
    let withheld = body(StallReason::RetryGaveUp, false);
    assert!(withheld.contains("none was sent"), "{withheld}");
    assert!(!withheld.contains("sent ONE Esc"));
    for r in [
        StallReason::ScreenUnreadable,
        StallReason::UnrecognisedScreen,
        StallReason::LimitWaitOnExhaustedAccount,
        StallReason::LimitWaitExhaustionUnknown,
        StallReason::SubmitFailed,
    ] {
        let b = body(r, false);
        assert!(b.contains("typed nothing further"), "{r:?}: {b}");
        assert!(!b.contains("sent ONE Esc"), "{r:?}: {b}");
    }
}

fn rescued_with_prompt(truncated: bool) -> TailRescue {
    TailRescue::Rescued {
        path: std::path::PathBuf::from("C:/t/migration-tail/claude-lukas-1.jsonl"),
        bytes: 10,
        truncated,
        scan: session_carry::tail::scan_tail(
            b"{\"type\":\"user\",\"promptSource\":\"typed\",\"message\":{\"content\":\"hi\"}}\n",
        ),
    }
}

/// Fix 13: with `auto_continue_after_migration` OFF nothing is typed — the
/// tail is still saved and reported, as `skipped_auto_continue_off`.
///
/// Mutation check: ignoring `auto_continue` in `catch_up_plan` returns
/// `Deliver` for the off case.
#[test]
fn auto_continue_off_reports_the_tail_but_types_nothing() {
    let rescued = rescued_with_prompt(false);
    assert_eq!(
        catch_up_plan(Some(&rescued), false),
        CatchUpPlan::SkipAutoContinueOff
    );
    assert!(matches!(
        catch_up_plan(Some(&rescued), true),
        CatchUpPlan::Deliver(ref m) if m.contains("operator prompt \"hi\"")
    ));
    assert_eq!(
        catch_up_plan(Some(&TailRescue::Empty), false),
        CatchUpPlan::NoneToDeliver
    );
    for unknown in [
        None,
        Some(TailRescue::OffsetUnknown),
        Some(TailRescue::SourceShorter { len: 1, offset: 2 }),
    ] {
        assert_eq!(catch_up_plan(unknown.as_ref(), true), CatchUpPlan::Unknown);
    }
    let ev = tail_event(
        &post_migration(),
        Some(&rescued),
        Some(TailDelivery::SkippedAutoContinueOff),
    );
    assert_eq!(ev["transcriptTail"], "rescued");
    assert_eq!(ev["transcriptTailLines"], 1);
    assert_eq!(ev["transcriptTailDelivery"], "skipped_auto_continue_off");
    assert_eq!(ev["transcriptTailDelivered"], false);
}

/// Fix 9: `transcriptTailTruncated` and the `transcriptTailDelivery` enum —
/// `null` when the tail is UNKNOWN, never `false` / a delivery.
///
/// Mutation check: reporting `false` for an unread tail fails the null
/// assertions.
#[test]
fn the_tail_event_carries_truncation_and_the_delivery_enum() {
    let p = post_migration();
    let truncated = tail_event(
        &p,
        Some(&rescued_with_prompt(true)),
        Some(TailDelivery::GaveUp),
    );
    assert_eq!(truncated["transcriptTailTruncated"], true);
    assert_eq!(truncated["transcriptTailDelivery"], "gave_up");
    let empty = tail_event(
        &p,
        Some(&TailRescue::Empty),
        Some(TailDelivery::NoneToDeliver),
    );
    assert_eq!(empty["transcriptTailTruncated"], false);
    assert_eq!(empty["transcriptTailDelivery"], "none_to_deliver");
    let unknown = tail_event(&p, Some(&TailRescue::OffsetUnknown), None);
    assert_eq!(unknown["transcriptTail"], "offset-unknown");
    assert!(unknown["transcriptTailLines"].is_null());
    assert!(unknown["transcriptTailTruncated"].is_null());
    assert!(unknown["transcriptTailDelivery"].is_null());
    assert_eq!(
        tail_delivery(&IdlePromptOutcome::SubmitFailed("x".into())),
        TailDelivery::SubmitFailed
    );
    assert_eq!(
        tail_delivery(&IdlePromptOutcome::Submitted),
        TailDelivery::Delivered
    );
    assert_eq!(
        tail_delivery(&IdlePromptOutcome::TerminalGone),
        TailDelivery::GaveUp
    );
}

/// A3 — the follow-up holds the session's in-flight claim from before its
/// delta-sync gate until its catch-up has ended: a usage-limit
/// reset-continue started meanwhile is refused (and re-parks, since the
/// holder is not another continue), and so is a second migration. Released
/// once the follow-up ends.
///
/// Mutation checks: dropping the claim before `then` runs (`drop(claim)` at
/// the top of `run_claimed`) fails the in-`then` assertions; holding it past
/// the end fails the final one. That `confirm_migration` hands the claim over
/// at all is pinned by the source-text test
/// `the_migration_holds_its_hand_off_and_hands_its_claim_to_the_follow_up`
/// in `account_migration.rs` — this test starts from a claim already handed
/// over, so it cannot see that.
#[tokio::test]
async fn the_follow_up_holds_the_session_until_its_catch_up_has_ended() {
    use crate::terminal::account_migration as am;
    let sid = "test/followup/claim-held-through-catch-up";
    let claim = am::claim_migration_slot(sid).expect("the session is free");
    let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran_in = std::sync::Arc::clone(&ran);
    run_claimed(
        "t-followup-claim".to_string(),
        None,
        std::time::Duration::from_secs(1),
        Some(claim),
        move |_gate| async move {
            // Stands in for the nudge and the catch-up's 20-minute wait.
            tokio::task::yield_now().await;
            let holder = am::claim_for_continue(sid).expect_err("a reset-continue stands off");
            assert!(
                am::continue_refusal_reparks(holder),
                "and re-parks its stop rather than dropping it"
            );
            assert!(
                matches!(
                    am::claim_migration_slot(sid),
                    Err(am::MigrationRefusal::InFlight { .. })
                ),
                "a second migration stands off too"
            );
            ran_in.store(true, std::sync::atomic::Ordering::SeqCst);
        },
        |_| {},
    )
    .await;
    assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        !crate::session::in_flight::is_in_flight(sid),
        "released once the follow-up ends"
    );
}

/// A3 — a nudge reported stalled skips the catch-up: nothing is typed into a
/// stuck pane, and the session is not held through the catch-up's 20-minute
/// wait. Every other plan, and a delivered nudge, are unchanged.
///
/// Mutation check: ignoring `nudge_stalled` in `catch_up_after_nudge` fails
/// the first assertion.
#[test]
fn a_stalled_nudge_skips_the_catch_up() {
    let deliver = || CatchUpPlan::Deliver("catch up".to_string());
    assert_eq!(
        catch_up_after_nudge(deliver(), true),
        CatchUpPlan::SkipNudgeStalled
    );
    assert_eq!(catch_up_after_nudge(deliver(), false), deliver());
    for plan in [
        CatchUpPlan::Unknown,
        CatchUpPlan::NoneToDeliver,
        CatchUpPlan::SkipAutoContinueOff,
    ] {
        assert_eq!(catch_up_after_nudge(plan.clone(), true), plan);
    }
}

/// The `/rate-limit-options` menu the CLI opens after a limit stop.
const RATE_LIMIT_MENU: &str =
    include_str!("../fixtures/parked_screens/rate_limit_options_menu.txt");

/// The bare-"Stop" `/rate-limit-options` menu (a usage-billed account, a
/// `credits_required` rejection): a copy of `usage_limit`'s `STOP_MENU`, the
/// fixture its `bare_stop_menu_fires` test pins the scanner firing on.
/// SYNTHETIC: options 2 and 3 are invented and never read.
const BARE_STOP_MENU: &str = "\
✻ Waiting for 1 background agent to finish

 What do you want to do?

 ❯ 1. Stop
   2. Add funds to continue with extra usage
   3. Wait for limit to reset

 Enter to confirm · Esc to cancel
";

/// Round-20 A1, the pure half: the catch-up's wait stands down on a
/// usage-limit stop (the menu in both its forms, or the limit-wait banner
/// over the idle box); the nudge's policy is unchanged and keeps reading the
/// menu as not ready.
///
/// Mutation checks: dropping `stand_down_on_limit` from `CATCH_UP_WAIT`, or
/// the limit check from `idle_step`, fails the `LimitShown` assertions;
/// dropping `limit_menu_stop` from `screen_shows_limit_stop` (round-21 R1)
/// fails the quoted-marker one; applying it to `IdleWait::NUDGE` fails the last
/// two.
#[test]
fn the_catch_up_stands_down_on_a_usage_limit_stop() {
    use crate::terminal::account_migration as am;
    let menu = scr(&RATE_LIMIT_MENU.replacen("1. Stop", "▮1. Stop", 1));
    assert!(crate::terminal::limit_reset::shows_rate_limit_menu(&menu));
    let mut debounce = am::ReadyDebounce::default();
    assert_eq!(
        am::idle_step(menu.clone(), &mut debounce, CATCH_UP_WAIT),
        am::IdleStep::LimitShown
    );
    assert_eq!(
        am::idle_step(scr(LIMIT_WAIT), &mut debounce, CATCH_UP_WAIT),
        am::IdleStep::LimitShown
    );
    // Round-21 R1: the bare-"Stop" menu the scanner fires on.
    let bare = scr(BARE_STOP_MENU);
    assert_eq!(
        crate::terminal::usage_limit::window_indicates_usage_limit(
            BARE_STOP_MENU,
            &qontinui_runner_lib::cli_profile::claude::PROFILE.usage_limit_phrases
        ),
        Some("rate-limit menu: stop"),
        "the scanner fires on it"
    );
    assert!(crate::terminal::limit_reset::shows_rate_limit_menu(&bare));
    assert_eq!(
        am::idle_step(bare.clone(), &mut debounce, CATCH_UP_WAIT),
        am::IdleStep::LimitShown
    );
    // Output far above the menu quotes the busy marker: the menu reader refuses
    // the whole screen, and the stop is still read off the bottom rows.
    let quoted = scr(&format!(
        "● press esc to interrupt it\n{}{BARE_STOP_MENU}",
        "output\n".repeat(20)
    ));
    assert!(!crate::terminal::limit_reset::shows_rate_limit_menu(
        &quoted
    ));
    assert_eq!(
        am::idle_step(quoted, &mut debounce, CATCH_UP_WAIT),
        am::IdleStep::LimitShown
    );
    assert!(matches!(
        am::idle_step(menu, &mut debounce, am::IdleWait::NUDGE),
        am::IdleStep::Wait(_)
    ));
    assert!(matches!(
        am::idle_step(bare, &mut debounce, am::IdleWait::NUDGE),
        am::IdleStep::Wait(_)
    ));
}

/// Round-21 R2: the limit stop is read only on a screen the idle probe calls
/// `NotYet`. An idle, submittable screen whose output merely QUOTES the
/// limit-wait banner's "continuing automatically at" is `Ready` — the
/// catch-up submits there rather than standing down and dropping the tail —
/// while a real menu (always `NotYet`) still ends it.
///
/// Mutation check: testing the limit stop before the idle probe (the
/// round-20 order) reads the quoting screen as `LimitShown`, failing the
/// `Wait` / `Submit` assertions.
#[test]
fn a_ready_screen_quoting_the_limit_banner_is_not_a_limit_stop() {
    use crate::terminal::account_migration as am;
    let rule = "─".repeat(75);
    let quoting = ScreenText {
        lines: vec![
            "● It printed \"continuing automatically at 6pm\" and waited.".to_string(),
            rule.clone(),
            "❯\u{a0}".to_string(),
            rule,
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
        ],
        cursor_row: 2,
        cursor_col: 2,
        cursor_row_dim: None,
    };
    assert_eq!(
        am::probe_idle_prompt(&quoting),
        am::IdlePromptProbe::Ready,
        "precondition: idle and submittable"
    );
    assert!(
        am::screen_shows_limit_stop(&quoting),
        "precondition: the banner rule alone reads it as a stop"
    );
    let mut debounce = am::ReadyDebounce::default();
    assert!(matches!(
        am::idle_step(quoting.clone(), &mut debounce, CATCH_UP_WAIT),
        am::IdleStep::Wait(_)
    ));
    assert_eq!(
        am::idle_step(quoting, &mut debounce, CATCH_UP_WAIT),
        am::IdleStep::Submit
    );

    let menu = scr(&RATE_LIMIT_MENU.replacen("1. Stop", "▮1. Stop", 1));
    assert!(matches!(
        am::probe_idle_prompt(&menu),
        am::IdlePromptProbe::NotYet(_)
    ));
    assert_eq!(
        am::idle_step(menu, &mut debounce, CATCH_UP_WAIT),
        am::IdleStep::LimitShown
    );
}

/// Round-20 A1, end to end over `run_claimed`: the destination account's limit
/// menu shows while the catch-up waits. The wait ends at its first read, not
/// after 20 minutes; the claim is released; and only THEN is the pane made due
/// for the usage-limit scanner, whose re-fired hint the session's claim no
/// longer refuses.
///
/// Mutation checks: a catch-up that waits through the menu ends `GaveUp` at
/// the deadline (the `LimitShown` and elapsed assertions fail); calling
/// `on_release` before dropping the claim, or not calling it, fails the
/// in-closure / `released` assertions; calling it with no claim held fails
/// the last one.
#[tokio::test(start_paused = true)]
async fn a_limit_menu_during_the_catch_up_ends_it_and_rescans_once_released() {
    use crate::terminal::account_migration as am;
    let sid = "test/followup/limit-menu-during-catch-up";
    let tid = "t-followup-limit-menu";
    let claim = am::claim_migration_slot(sid).expect("the session is free");
    let menu = scr(&RATE_LIMIT_MENU.replacen("1. Stop", "▮1. Stop", 1));
    let end = std::sync::Arc::new(std::sync::Mutex::new(None));
    let end_in = std::sync::Arc::clone(&end);
    let released = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let released_in = std::sync::Arc::clone(&released);
    let started = tokio::time::Instant::now();
    run_claimed(
        tid.to_string(),
        None,
        std::time::Duration::from_secs(1),
        Some(claim),
        move |_gate| async move {
            // Stands in for the catch-up's `prompt_when_idle(.., CATCH_UP_WAIT)`.
            let watched = am::watch_for_idle_prompt(
                || {
                    Some(crate::terminal::respawn_liveness::PaneReading {
                        exited: None,
                        screen: menu.clone(),
                    })
                },
                am::IDLE_WATCH_POLL,
                CATCH_UP_WAIT,
            )
            .await;
            assert!(
                crate::session::in_flight::is_in_flight(sid),
                "held through the catch-up"
            );
            *end_in.lock().unwrap() = Some(watched);
        },
        move |terminal_id| {
            assert!(
                !crate::session::in_flight::is_in_flight(sid),
                "the claim is released BEFORE the rescan, so its hint is not refused"
            );
            released_in.lock().unwrap().push(terminal_id.to_string());
        },
    )
    .await;
    assert_eq!(
        end.lock().unwrap().take(),
        Some(am::IdleWatchEnd::LimitShown)
    );
    assert!(
        started.elapsed() < CATCH_UP_WAIT.deadline,
        "the wait ended long before its 20-minute deadline ({:?})",
        started.elapsed()
    );
    assert_eq!(*released.lock().unwrap(), vec![tid.to_string()]);
    assert!(!crate::session::in_flight::is_in_flight(sid));

    // With no claim held, nothing was refused on its account: no rescan.
    let called = std::sync::atomic::AtomicBool::new(false);
    run_claimed(
        tid.to_string(),
        None,
        std::time::Duration::from_secs(1),
        None,
        |_gate| async {},
        |_| called.store(true, std::sync::atomic::Ordering::SeqCst),
    )
    .await;
    assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
}
