//! Claude Code process-topology env markers, and the strip rule for them.
//!
//! Claude Code sets a small number of env vars that describe a process's place
//! in a session tree. They are inherited by the entire process tree and nothing
//! clears them, so a long-lived daemon that happens to have been launched from
//! a Claude Code session passes them down forever — and every `claude` it
//! eventually spawns claims to be a nested session of something that exited
//! months ago.
//!
//! The rule, per `qontinui-runner/CLAUDE.md` "Claude CLI Spawning": **every
//! spawn site strips every marker in [`INHERITED_SESSION_MARKERS`]**. This
//! module exists so the spawn-site strips, the startup warning
//! ([`inherited_session_markers`]) and the `coord doctor` check share one
//! spelling of each name — a typo in any one of them is silent, removing
//! nothing while appearing to.
//!
//! ## The markers
//!
//! - [`CLAUDECODE_ENV`] — "you are running inside Claude Code". Long-standing;
//!   stripped at eleven spawn sites before this module existed.
//! - [`CLAUDE_CHILD_SESSION_ENV`] — "you are a child/nested session". Added by
//!   plan `2026-07-28-runner-transcript-persistence-env-leak`, which found it
//!   leaking into every fleet session.
//!
//! ## What the child-session marker does NOT do
//!
//! It was believed to disable transcript persistence. Vetting on 2026-08-03
//! **refuted** that by direct observation: a session with the marker set was
//! writing its JSONL transcript incrementally. So this strip is env hygiene —
//! removing a lie about process topology that the CLI is entitled to act on
//! however it likes — and NOT a fix for lost transcripts. Do not re-justify it
//! as data recovery; see §0 of that plan.

/// "You are running inside Claude Code."
pub const CLAUDECODE_ENV: &str = "CLAUDECODE";

/// "You are a child/nested Claude Code session."
pub const CLAUDE_CHILD_SESSION_ENV: &str = "CLAUDE_CODE_CHILD_SESSION";

/// Every marker a spawn site must strip, and the startup check must report.
///
/// Adding a marker here does NOT automatically strip it at spawn sites — those
/// call `env_remove` directly on their own `Command`/`CommandBuilder` types,
/// which share no trait. This slice is the canonical list the startup warning
/// and `coord doctor` iterate; keep new spawn-site strips in step with it.
pub const INHERITED_SESSION_MARKERS: &[&str] = &[CLAUDECODE_ENV, CLAUDE_CHILD_SESSION_ENV];

/// Which of [`INHERITED_SESSION_MARKERS`] this process inherited, in order.
///
/// A marker counts as inherited whenever it is **present**, including when set
/// to the empty string — `env_remove` is what clears one, not assigning `""`.
pub fn inherited_session_markers() -> Vec<&'static str> {
    INHERITED_SESSION_MARKERS
        .iter()
        .copied()
        .filter(|name| std::env::var_os(name).is_some())
        .collect()
}

/// One-line, operator-readable summary of an inherited-marker set.
///
/// Kept next to the detection so the runner startup warning and the
/// `coord doctor` check render the same sentence.
pub fn inherited_markers_detail(markers: &[&str]) -> String {
    format!(
        "inherited Claude Code session marker(s): {} — this process is mislabelled as a nested \
         session. They are stripped from every terminal/CLI spawn, so panes are unaffected; the \
         markers reach this process from whatever launched it (usually the supervisor, which \
         inherits them from a Claude Code session).",
        markers.join(", ")
    )
}

/// The bare argv tokens that choose a session, compared case-insensitively:
/// `--session-id`, `--resume`, `-r`, the `resume` subcommand, `--continue`,
/// `-c`. Spelled ONCE, here; the identity shim scripts are generated from it
/// (`install_effects_producer::intercept::session_choice`).
pub const SESSION_CHOICE_TOKENS: &[&str] = &[
    "--session-id",
    "--resume",
    "-r",
    "resume",
    "--continue",
    "-c",
];

/// The inline `flag=value` prefixes that choose a session, compared
/// case-insensitively. A bare `--session-id=` with nothing after it still
/// matches; a merely-prefixed flag (`--session-id-ish`) does not.
pub const SESSION_CHOICE_INLINE_PREFIXES: &[&str] = &["--session-id=", "--resume="];

/// Did a `claude` argv (everything after the program) already choose a
/// session? Then nothing may add a second one. Exact token match,
/// case-insensitive, over [`SESSION_CHOICE_TOKENS`], plus the
/// [`SESSION_CHOICE_INLINE_PREFIXES`] forms. A merely-prefixed token
/// (`--session-id-ish`) does NOT match, and neither does anything after a
/// `--`, which is positional.
///
/// The one spelling of that set: the native identity shim
/// (`bin/qontinui_shim.rs`) decides from it whether to append
/// `--session-id $QONTINUI_PINNED_SESSION_ID`, the runner's terminal seam
/// decides from it whether a pane started without that shim lost its pin, the
/// launch-template composer (`claude_session::launch_spec`) drops a template
/// unit it matches when the spec pins the session, and the `.bash` / `.cmd`
/// script shims are GENERATED from the two consts above (plan
/// `2026-11-22-runner-one-shot-claude-spawns-carry-a-session-id-and-the-identity-shims-share-one-token-list`),
/// then proven against this function by [`SESSION_CHOICE_ARGV_CASES`].
pub fn claude_argv_chooses_session<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter()
        .map(AsRef::as_ref)
        .take_while(|a| *a != "--")
        .any(|a| {
            let t = a.to_ascii_lowercase();
            SESSION_CHOICE_TOKENS.contains(&t.as_str())
                || SESSION_CHOICE_INLINE_PREFIXES
                    .iter()
                    .any(|prefix| t.starts_with(prefix))
        })
}

/// The argv table every spelling of "did the user already choose a session"
/// is held to: `(argv after the program, expected answer)`. The expected
/// booleans are literals, never computed from the consts above. Read by this
/// module's own test and by the identity-shim parity tests, which run the same
/// rows through the rendered `.bash` and `.cmd` scripts.
pub const SESSION_CHOICE_ARGV_CASES: &[(&[&str], bool)] = &[
    (&[], false),
    (&["--print", "hello"], false),
    (&["--model", "opus", "--print"], false),
    (&["--session-id"], true),
    (&["--resume"], true),
    (&["-r"], true),
    (&["resume"], true),
    (&["--continue"], true),
    (&["-c"], true),
    (&["--session-id=abc"], true),
    (&["--resume=abc"], true),
    (&["--session-id", "abc"], true),
    (&["--resume", "sess-1"], true),
    (&["--RESUME"], true),
    (&["-R"], true),
    (&["Resume"], true),
    (&["--SESSION-ID"], true),
    (&["--Continue"], true),
    (&["-C"], true),
    (&["--Session-Id=abc"], true),
    (&["--session-id-ish"], false),
    (&["--session-id-ish=abc"], false),
    (&["--resumed"], false),
    (&["--continued"], false),
    (&["resumes"], false),
    (&["--", "--resume"], false),
    (&["--", "resume"], false),
    (&["-p", "hi", "--", "-c"], false),
    (&["--print", "--", "--session-id=abc"], false),
    (&["--model", "-c"], true),
    (&["--print", "--resume", "--", "x"], true),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_names_are_the_cli_spellings() {
        // A typo here is silent: a spawn would keep leaking the real marker
        // while `env_remove` deleted a variable nobody sets.
        assert_eq!(CLAUDECODE_ENV, "CLAUDECODE");
        assert_eq!(CLAUDE_CHILD_SESSION_ENV, "CLAUDE_CODE_CHILD_SESSION");
    }

    #[test]
    fn every_marker_is_listed_for_detection() {
        assert!(INHERITED_SESSION_MARKERS.contains(&CLAUDECODE_ENV));
        assert!(INHERITED_SESSION_MARKERS.contains(&CLAUDE_CHILD_SESSION_ENV));
        assert_eq!(INHERITED_SESSION_MARKERS.len(), 2);
    }

    #[test]
    fn detection_reports_present_markers_including_empty_values() {
        // `std::env` is process-global — hold the shared lock and restore on
        // drop so a sibling test can neither race this nor inherit its writes.
        let _g = crate::test_env::env_lock();
        let _restore =
            crate::test_env::EnvVarRestore::capture(&[CLAUDECODE_ENV, CLAUDE_CHILD_SESSION_ENV]);

        for name in INHERITED_SESSION_MARKERS {
            std::env::remove_var(name);
        }
        assert!(
            inherited_session_markers().is_empty(),
            "no markers set → nothing inherited"
        );

        std::env::set_var(CLAUDE_CHILD_SESSION_ENV, "1");
        assert_eq!(
            inherited_session_markers(),
            vec![CLAUDE_CHILD_SESSION_ENV],
            "a set marker is detected"
        );

        // Empty-but-set is still inherited — this is the case a naive
        // `var() == Ok(non_empty)` check would wrongly clear.
        std::env::set_var(CLAUDECODE_ENV, "");
        assert_eq!(
            inherited_session_markers(),
            vec![CLAUDECODE_ENV, CLAUDE_CHILD_SESSION_ENV],
            "empty-but-set counts, and order follows INHERITED_SESSION_MARKERS"
        );
    }

    #[test]
    fn detail_names_every_marker_it_was_given() {
        let detail = inherited_markers_detail(&[CLAUDECODE_ENV, CLAUDE_CHILD_SESSION_ENV]);
        assert!(detail.contains(CLAUDECODE_ENV));
        assert!(detail.contains(CLAUDE_CHILD_SESSION_ENV));
    }

    #[test]
    fn session_choice_table_has_the_literal_answers() {
        for (argv, expected) in SESSION_CHOICE_ARGV_CASES {
            assert_eq!(
                claude_argv_chooses_session(argv),
                *expected,
                "argv {argv:?}"
            );
        }
        // The table must exercise both answers, or it pins nothing.
        assert!(SESSION_CHOICE_ARGV_CASES.iter().any(|(_, e)| *e));
        assert!(SESSION_CHOICE_ARGV_CASES.iter().any(|(_, e)| !*e));
    }

    #[test]
    fn session_choice_consts_are_the_cli_spellings() {
        assert_eq!(
            SESSION_CHOICE_TOKENS,
            [
                "--session-id",
                "--resume",
                "-r",
                "resume",
                "--continue",
                "-c"
            ]
        );
        assert_eq!(
            SESSION_CHOICE_INLINE_PREFIXES,
            ["--session-id=", "--resume="]
        );
    }
}
