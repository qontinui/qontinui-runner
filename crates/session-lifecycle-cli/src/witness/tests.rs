//! The composer witness's cells (lifecycle plan Phase 40 gate: E-DR1's trials
//! as the witness's cells, each able to fail).
//!
//! - (a) E-DR1 `selftest.py`'s 13 cells at 120x40 over its five captured
//!   Claude Code 2.1.332 streams, and its five mutations, each of which must
//!   turn exactly the cells `selftest.out` recorded red.
//! - (b) parity with pyte: `fixtures/edr1/golden.jsonl` is witness.py itself
//!   over the two captured panes (see `fixtures/edr1/gen_golden.py` for the
//!   sampling rule); the port must agree on every reading.
//! - (c) the `/exit` echo: every E-CL1 `screen_at_echo` confirms, and the
//!   near misses (a short echo, a menu row naming `/exit` under a composer
//!   holding something else) do not.
//!
//! Every fixture is embedded at compile time: CI runs these binaries from
//! `src-tauri`, so nothing here may depend on the working directory.

use std::collections::BTreeSet;

use serde_json::Value;
use session_lifecycle::ComposerWitness;

use super::classify::{classify_bytes, Mutation, Rules, State};
use super::echo::echo_confirmed;

const COLS: usize = 120;
const ROWS: usize = 40;

const TYPED: &[u8] = include_bytes!("../../fixtures/edr1/typed.bin");
const EMPTY: &[u8] = include_bytes!("../../fixtures/edr1/empty.bin");
const ML: &[u8] = include_bytes!("../../fixtures/edr1/ml.bin");
const PASTE: &[u8] = include_bytes!("../../fixtures/edr1/paste.bin");
const CLEARED: &[u8] = include_bytes!("../../fixtures/edr1/cleared.bin");
const PANE_4EE: &[u8] =
    include_bytes!("../../fixtures/edr1/pane-4ee3883d-161f-4124-ac80-6486b7b9edfd.bin");
const PANE_D10: &[u8] =
    include_bytes!("../../fixtures/edr1/pane-d1072be4-9c2c-4fd3-a06e-c135583d7dfd.bin");
const GOLDEN: &str = include_str!("../../fixtures/edr1/golden.jsonl");
const ECL1_SCREENS: &str = include_str!("../../fixtures/ecl1/screens_at_echo.jsonl");

const ESC: &str = "\x1b";

fn cat(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut v = a.to_vec();
    v.extend_from_slice(b);
    v
}

/// selftest.py `cells()`, verbatim: (name, bytes, start_offset, expected).
fn selftest_cells() -> Vec<(&'static str, Vec<u8>, u64, State)> {
    let rule = "\u{2500}".repeat(120);
    let y_typed = 36;
    vec![
        ("placeholder_empty_classic", EMPTY.to_vec(), 0, State::Clear),
        ("cleared_after_ctrl_c_fullscreen", CLEARED.to_vec(), 0, State::Clear),
        ("typed_fullscreen", TYPED.to_vec(), 0, State::Draft),
        ("typed_multiline", ML.to_vec(), 0, State::Draft),
        ("large_paste_pill", PASTE.to_vec(), 0, State::Draft),
        // A draft whose cursor was moved to the start still reads Draft.
        (
            "draft_cursor_moved_home",
            cat(TYPED, format!("{ESC}[{};3H", y_typed + 1).as_bytes()),
            0,
            State::Draft,
        ),
        // A blank composer with the cursor anywhere but its first cell.
        (
            "blank_cursor_elsewhere",
            cat(EMPTY, format!("{ESC}[1;1H").as_bytes()),
            0,
            State::Unknown,
        ),
        (
            "blank_cursor_hidden",
            cat(EMPTY, format!("{ESC}[?25l").as_bytes()),
            0,
            State::Unknown,
        ),
        // A truncated head with no anchor retained (classic renderer).
        ("truncated_no_anchor", EMPTY[400..].to_vec(), 400, State::Unknown),
        // A truncated head with the fullscreen alt-screen anchor retained.
        (
            "truncated_with_anchor",
            cat(&b"garbage".repeat(50), TYPED),
            350,
            State::Draft,
        ),
        // A composer row with no rule above it is not a composer.
        (
            "prompt_without_rule_above",
            format!("{ESC}[2J{ESC}[1;1H\u{276f} \r\n{rule}\r\n{ESC}[1;3H").into_bytes(),
            0,
            State::Unknown,
        ),
        // Two composers on screen: ambiguous.
        (
            "two_composers",
            format!(
                "{ESC}[2J{ESC}[1;1H{rule}\r\n\u{276f} a\r\n{rule}\r\n{rule}\r\n\u{276f} \r\n{rule}\r\n{ESC}[5;3H"
            )
            .into_bytes(),
            0,
            State::Unknown,
        ),
        ("empty_buffer", Vec::new(), 0, State::Unknown),
    ]
}

/// The cells that read other than expected under `rules`.
fn red_cells(rules: Rules) -> BTreeSet<&'static str> {
    selftest_cells()
        .into_iter()
        .filter(|(_, data, start, want)| {
            classify_bytes(data, COLS, ROWS, *start, rules).state != *want
        })
        .map(|(name, ..)| name)
        .collect()
}

#[test]
fn selftest_cells_all_pass_under_the_shipped_rules() {
    let cells = selftest_cells();
    assert_eq!(cells.len(), 13);
    let red = red_cells(Rules::SHIPPED);
    assert!(red.is_empty(), "red under the shipped rules: {red:?}");
}

/// Each witness.py mutation turns red exactly the cells E-DR1's
/// `selftest.out` recorded for it, so none of the five rules is untested.
#[test]
fn each_mutation_turns_the_recorded_cells_red() {
    let recorded = |m: Mutation| -> BTreeSet<&'static str> {
        let names: &[&str] = match m {
            Mutation::NoDim => &[
                "placeholder_empty_classic",
                "cleared_after_ctrl_c_fullscreen",
                "blank_cursor_elsewhere",
                "blank_cursor_hidden",
            ],
            Mutation::NoAnchorRule => &["truncated_no_anchor"],
            Mutation::NoRuleAbove => &["prompt_without_rule_above"],
            Mutation::FirstCandidate => &["two_composers"],
            Mutation::NoCursorRule => &["blank_cursor_elsewhere", "blank_cursor_hidden"],
        };
        names.iter().copied().collect()
    };
    for m in Mutation::ALL {
        let red = red_cells(Rules::mutant(m));
        assert!(!red.is_empty(), "{m:?} turned no cell red");
        assert_eq!(red, recorded(m), "{m:?}");
    }
}

#[test]
fn readings_map_onto_the_kernel_witness() {
    let w = |d: &[u8]| classify_bytes(d, COLS, ROWS, 0, Rules::SHIPPED).composer_witness();
    assert_eq!(w(EMPTY), ComposerWitness::Empty);
    assert!(matches!(w(TYPED), ComposerWitness::Text { bytes } if bytes > 0));
    assert_eq!(w(b""), ComposerWitness::Unreadable);
}

fn pane(name: &str) -> &'static [u8] {
    match name {
        "pane-4ee3883d-161f-4124-ac80-6486b7b9edfd.bin" => PANE_4EE,
        "pane-d1072be4-9c2c-4fd3-a06e-c135583d7dfd.bin" => PANE_D10,
        other => panic!("golden names an unknown fixture {other}"),
    }
}

/// (b) Every pyte reading in golden.jsonl, reproduced state for state and
/// reason for reason.
#[test]
fn golden_parity_with_pyte() {
    let mut checked = 0usize;
    let mut kinds = BTreeSet::new();
    let mut states = BTreeSet::new();
    let mut mismatches = Vec::new();
    for line in GOLDEN.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let row: Value = serde_json::from_str(line).expect("golden line is JSON");
        if row.get("meta").is_some() {
            assert_eq!(row["meta"]["pyte"], "0.8.2");
            assert_eq!(
                (row["meta"]["cols"].as_u64(), row["meta"]["rows"].as_u64()),
                (Some(120), Some(40))
            );
            continue;
        }
        let data = pane(row["fixture"].as_str().expect("fixture"));
        let cut = row["cut"].as_u64().expect("cut") as usize;
        let end = row["end"].as_u64().expect("end") as usize;
        let start_offset = row["start_offset"].as_u64().expect("start_offset");
        let want_state = row["state"].as_str().expect("state");
        let want_reason = row["reason"].as_str().expect("reason");
        let got = classify_bytes(&data[cut..end], COLS, ROWS, start_offset, Rules::SHIPPED);
        if got.state.as_str() != want_state || got.reason != want_reason {
            mismatches.push(format!(
                "{} {} [{cut}..{end}] so={start_offset}: pyte {want_state}/{want_reason}, port {}/{}",
                row["fixture"], row["kind"], got.state.as_str(), got.reason
            ));
        }
        // The safety half, stated on its own: never Clear where pyte was not.
        assert!(
            got.state != State::Clear || want_state == "Clear",
            "the port read Clear where pyte read {want_state}: {line}"
        );
        kinds.insert(row["kind"].as_str().unwrap_or_default().to_string());
        states.insert(want_state.to_string());
        checked += 1;
    }
    assert!(
        mismatches.is_empty(),
        "{} of {checked} readings disagree:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
    // The golden file must exercise what it claims to.
    assert!(checked > 1500, "only {checked} golden readings");
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        ["anchored", "full", "unanchored"]
    );
    assert_eq!(
        states.into_iter().collect::<Vec<_>>(),
        ["Clear", "Draft", "Unknown"]
    );
}

// ---------------------------------------------------------------------------
// (c) the `/exit` echo
// ---------------------------------------------------------------------------

/// Paint text lines onto the bottom of a cleared `cols` x `rows` screen.
fn paint(lines: &[String], rows: usize) -> Vec<u8> {
    let mut out = format!("{ESC}[2J");
    let top = rows.saturating_sub(lines.len());
    for (i, l) in lines.iter().enumerate() {
        out.push_str(&format!("{ESC}[{};1H{l}", top + i + 1));
    }
    out.into_bytes()
}

fn screens() -> Vec<(String, usize, usize, Vec<String>)> {
    ECL1_SCREENS
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let v: Value = serde_json::from_str(l).expect("screen line is JSON");
            assert_eq!(v["echo_confirmed"], true, "{}", v["source"]);
            let lines = v["screen_at_echo"]
                .as_array()
                .expect("screen_at_echo")
                .iter()
                .map(|s| s.as_str().expect("line").to_string())
                .collect();
            (
                v["source"].as_str().unwrap_or_default().to_string(),
                v["cols"].as_u64().expect("cols") as usize,
                v["rows"].as_u64().expect("rows") as usize,
                lines,
            )
        })
        .collect()
}

fn echo_of(lines: &[String], cols: usize, rows: usize) -> (State, bool) {
    let r = classify_bytes(&paint(lines, rows), cols, rows, 0, Rules::SHIPPED);
    (r.state, echo_confirmed(&r).confirmed)
}

#[test]
fn every_ecl1_screen_at_echo_confirms() {
    let all = screens();
    assert_eq!(all.len(), 60);
    for (source, cols, rows, lines) in &all {
        let (state, ok) = echo_of(lines, *cols, *rows);
        assert_eq!(state, State::Draft, "{source}");
        assert!(ok, "{source}: the recorded echo screen did not confirm");
    }
}

#[test]
fn a_short_echo_does_not_confirm() {
    for (source, cols, rows, lines) in screens() {
        let short: Vec<String> = lines
            .iter()
            .map(|l| {
                if l == "\u{276f}\u{a0}/exit" {
                    "\u{276f}\u{a0}/exi".to_string()
                } else {
                    l.clone()
                }
            })
            .collect();
        assert_ne!(short, lines, "{source}: no composer row to shorten");
        let (state, ok) = echo_of(&short, cols, rows);
        assert_eq!(state, State::Draft, "{source}");
        assert!(!ok, "{source}: `/exi` confirmed");
    }
    for text in ["/exitx", "x/exit", "/ex it", "/EXIT"] {
        let rule = "\u{2500}".repeat(120);
        let lines = vec![rule.clone(), format!("\u{276f}\u{a0}{text}"), rule];
        assert!(!echo_of(&lines, 120, 30).1, "{text} confirmed");
    }
}

/// The hazard: Claude Code's slash menu row names `/exit`, but the composer
/// holds `foo`. Only the composer counts.
#[test]
fn a_menu_row_naming_exit_is_not_the_echo() {
    let rule = "\u{2500}".repeat(120);
    let lines = vec![
        rule.clone(),
        "\u{276f}\u{a0}foo".to_string(),
        rule,
        "  \u{276f} /exit                       Exit the CLI".to_string(),
        "    /context                    Show what fills the context".to_string(),
    ];
    let r = classify_bytes(&paint(&lines, 30), 120, 30, 0, Rules::SHIPPED);
    assert_eq!(r.state, State::Draft);
    assert_eq!(r.input_text, "foo");
    assert!(!echo_confirmed(&r).confirmed);
}

#[test]
fn a_dim_or_doubled_exit_does_not_confirm() {
    let rule = "\u{2500}".repeat(120);
    // `/exit` drawn dim is placeholder text, not an echo.
    let dim = format!(
        "{ESC}[2J{ESC}[28;1H{rule}{ESC}[29;1H\u{276f}\u{a0}{ESC}[2m/exit{ESC}[22m{ESC}[30;1H{rule}{ESC}[29;3H"
    );
    let r = classify_bytes(dim.as_bytes(), 120, 30, 0, Rules::SHIPPED);
    assert_ne!(r.state, State::Draft);
    assert!(!echo_confirmed(&r).confirmed);
    // Two composers both reading `/exit`: ambiguous, never confirmed.
    let lines = vec![
        rule.clone(),
        "\u{276f}\u{a0}/exit".to_string(),
        rule.clone(),
        rule.clone(),
        "\u{276f}\u{a0}/exit".to_string(),
        rule,
    ];
    let r = classify_bytes(&paint(&lines, 30), 120, 30, 0, Rules::SHIPPED);
    assert_eq!(r.state, State::Unknown);
    assert!(!echo_confirmed(&r).confirmed);
}

// ---------------------------------------------------------------------------
// Review follow-ups: extended colours never read as DIM (A1), geometry caps (A7)
// ---------------------------------------------------------------------------

/// A composer (rule, prompt row, rule) at rows 0-2 of a 120x30 screen, the
/// draft drawn under `sgr`, the cursor on the composer's first input cell.
fn coloured_composer(sgr: &str, draft: &str) -> Vec<u8> {
    let rule = "\u{2500}".repeat(120);
    format!(
        "{ESC}[2J{ESC}[1;1H{ESC}[38;2;136;136;136m{rule}{ESC}[39m\r\n\u{276f}\u{a0}{ESC}[{sgr}m{draft}{ESC}[39m\r\n{ESC}[38;2;136;136;136m{rule}{ESC}[39m{ESC}[2;3H"
    )
    .into_bytes()
}

#[test]
fn a_truecolor_draft_reads_draft_never_clear() {
    for sgr in [
        "38;2;200;2;2",
        "38;2;0;0;0",
        "48;2;2;2;2",
        "38;5;2",
        "48;5;2",
        "58;2;2;2;2",
    ] {
        let r = classify_bytes(&coloured_composer(sgr, "hello"), 120, 30, 0, Rules::SHIPPED);
        assert_eq!(r.state, State::Draft, "SGR {sgr}: {r:?}");
        assert_eq!(r.input_text, "hello", "SGR {sgr}");
    }
    // A real SGR 2 inside the same sequence still marks placeholder text.
    let r = classify_bytes(
        &coloured_composer("2;38;2;9;9;9", "hint"),
        120,
        30,
        0,
        Rules::SHIPPED,
    );
    assert_eq!(r.state, State::Clear, "{r:?}");
}

#[test]
fn a_truecolor_typed_capture_after_a_cursor_home_reads_draft() {
    // The captured typed draft, recoloured truecolor from here on, with the
    // cursor sent to the composer's first input cell.
    let mut data = TYPED.to_vec();
    data.extend_from_slice(format!("{ESC}[38;2;2;2;2m{ESC}[37;3H").as_bytes());
    let r = classify_bytes(&data, COLS, ROWS, 0, Rules::SHIPPED);
    assert_eq!(r.state, State::Draft, "{r:?}");
}

#[test]
fn a_truecolor_exit_echo_confirms() {
    for sgr in ["38;2;255;255;255", "38;5;2"] {
        let r = classify_bytes(&coloured_composer(sgr, "/exit"), 120, 30, 0, Rules::SHIPPED);
        assert!(echo_confirmed(&r).confirmed, "SGR {sgr}: {r:?}");
    }
}

#[test]
fn geometry_over_the_caps_is_unknown_and_never_rendered() {
    for (c, r) in [(1001, 10), (10, 1001), (1000, 501), (0, 40), (120, 0)] {
        let got = classify_bytes(TYPED, c, r, 0, Rules::SHIPPED);
        assert_eq!(got.state, State::Unknown, "{c}x{r}");
        assert!(
            got.reason == "geometry_over_cap" || got.reason == "invalid_geometry",
            "{c}x{r}: {}",
            got.reason
        );
    }
    // At the cap itself it renders (whatever it then reads).
    let at_cap = classify_bytes(TYPED, 1000, 500, 0, Rules::SHIPPED);
    assert!(!at_cap.reason.contains("geometry"), "{}", at_cap.reason);
}
