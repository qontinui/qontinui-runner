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

/// Did a `claude` argv (everything after the program) already choose a
/// session? Then nothing may add a second one. A token chooses one when,
/// lower-cased, it is in [`CLAUDE_SESSION_CHOICE_FLAGS`] (`--session-id`,
/// `--resume`, `-r`, `--continue`, `-c`, `--from-pr`, `--teleport`,
/// `--cloud`) or starts with one of [`CLAUDE_SESSION_CHOICE_INLINE_PREFIXES`]
/// (`--session-id=…`, `--resume=…`, `--from-pr=…`, `--teleport=…`,
/// `--cloud=…`). `--from-pr`, `--teleport` and `--cloud` resume or attach a
/// session that is not the runner's pin (Claude Code 2.1.334 `--help`), so a
/// pin beside them would name a session the process is not running. A bare
/// `resume` is NOT a choice: Claude Code 2.1.334 has no `resume` subcommand,
/// so it is a prompt word. A merely-prefixed token (`--session-id-ish`) does
/// NOT match, and neither does anything after a `--`, which is positional.
/// Nor does the VALUE of a Claude Code option that takes exactly one
/// ([`CLAUDE_VALUE_FLAGS`]): in `--name --resume` or `--model -c` the token
/// names a session title or a model, not a session choice, and reading it as
/// one would leave the pane unpinned.
///
/// Options with an OPTIONAL value (`-w [name]`, `-d [filter]`, …) and
/// variadic options (`--add-dir <dirs...>`, …) are deliberately not modelled:
/// commander gives them only tokens that are NOT options (longer than `-` and
/// starting with it), and every session choice is an option, so they can
/// never hide one (`every_session_choice_token_is_option_shaped` pins that).
///
/// The Rust spelling of that set, shared by every Rust reader: the native
/// identity shim (`bin/qontinui_shim.rs`) decides from it whether to append
/// `--session-id $QONTINUI_PINNED_SESSION_ID`, the runner's terminal seam
/// decides from it whether a pane started without that shim lost its pin, and
/// the launch-template composer (`claude_session::launch_spec`) drops a
/// template unit it matches when the spec pins the session (plan
/// `2026-11-21-a-live-claude-session-loses-its-sessions-pid-json-record`,
/// Phase 2). The `.bash` and `.cmd` script shims
/// (`resources/intercept/identity_shim.bash` / `.cmd`) carry their own copies
/// of the lists, which `script_shims_carry_the_same_option_lists` pins to
/// these, and every scan is held to one argv table (`SCAN_CASES`).
pub fn claude_argv_chooses_session<S: AsRef<str>>(args: &[S]) -> bool {
    let mut tokens = args.iter().map(AsRef::as_ref);
    while let Some(a) = tokens.next() {
        // `--` ends the options, so nothing after it is a session choice. A
        // `--` that is an option's VALUE (`--name -- -c`) never reaches here:
        // it is consumed below, as commander consumes it, and the scan goes on.
        if a == "--" {
            return false;
        }
        let t = a.to_ascii_lowercase();
        if CLAUDE_SESSION_CHOICE_FLAGS.contains(&t.as_str())
            || CLAUDE_SESSION_CHOICE_INLINE_PREFIXES
                .iter()
                .any(|p| t.starts_with(p))
        {
            return true;
        }
        // An option's value is never a session choice. Inline `--flag=value`
        // carries its value in the same token, so only the bare spelling
        // consumes what follows.
        if CLAUDE_VALUE_FLAGS.contains(&a) {
            tokens.next();
        }
    }
    false
}

/// Does a `claude` argv name a SUBCOMMAND (`claude mcp list`, `claude doctor`)?
/// Then the program-level options the identity shims add (`--settings`,
/// `--mcp-config`, `--session-id`) must not be appended: a subcommand rejects
/// each of them as an unknown option (Claude Code 2.1.334, measured), so the
/// command that worked without the shim would fail through it.
///
/// The rule is deliberately the conservative one: `argv[0]` is one of
/// [`CLAUDE_SUBCOMMANDS`]. Only `argv[0]` is read, so an option-led session
/// (`--name x logs`) is never taken for a subcommand. The list is Claude Code
/// 2.1.334's: on an OLDER claude that lacks one of the newer entries (`logs`,
/// `kill`, `rm`, `attach`, ...) a bare prompt whose first word is that entry
/// (`claude logs for the failing build`) is read as a subcommand and starts with
/// no pin, hook or MCP config; `mcp`, `doctor` and `update` exist in every
/// version. The residuals, pinned in `SUBCOMMAND_CASES`: a subcommand after an
/// option (`--verbose mcp list`) is not detected and still gets the flags
/// appended, as it did before; and the .cmd shim, when it cannot capture argv
/// at all, fails open to the session-chosen path and appends its settings flags.
///
/// Kept separate from [`claude_argv_chooses_session`], whose other readers
/// (the pane-pin predicate, the launch-template composer) mean "the user
/// picked a session", not "this is not a session".
pub fn claude_argv_names_subcommand<S: AsRef<str>>(args: &[S]) -> bool {
    args.first()
        .is_some_and(|a| CLAUDE_SUBCOMMANDS.contains(&a.as_ref()))
}

/// The `claude` subcommands and their aliases, from `claude --help` on Claude
/// Code 2.1.334 (`help` is not one). Case-sensitive, as the CLI is. The script
/// shims carry the same list (`script_shims_carry_the_same_option_lists`).
pub const CLAUDE_SUBCOMMANDS: &[&str] = &[
    "agents",
    "attach",
    "auth",
    "auto-mode",
    "doctor",
    "gateway",
    "import",
    "install",
    "logs",
    "mcp",
    "plugin",
    "plugins",
    "purge",
    "respawn",
    "rm",
    "setup-token",
    "stop",
    "kill",
    "ultrareview",
    "update",
    "upgrade",
];

/// The exact tokens that choose a session (matched lower-cased). Every one is
/// option-shaped; see [`claude_argv_chooses_session`] for why that matters.
pub const CLAUDE_SESSION_CHOICE_FLAGS: &[&str] = &[
    "--session-id",
    "--resume",
    "-r",
    "--continue",
    "-c",
    "--from-pr",
    "--teleport",
    "--cloud",
];

/// The inline `--flag=value` spellings of the value-taking session choices:
/// a lower-cased token that starts with one of these chooses a session.
pub const CLAUDE_SESSION_CHOICE_INLINE_PREFIXES: &[&str] = &[
    "--session-id=",
    "--resume=",
    "--from-pr=",
    "--teleport=",
    "--cloud=",
];

/// Claude Code options that take exactly ONE value, which is consumed even
/// when it starts with `-`, `--` included (commander's rule for a required
/// option-argument). The script identity shims (`resources/intercept/
/// identity_shim.bash` / `.cmd`) carry the same list; a test pins them.
/// Case-sensitive, as the CLI is. A flag missing from this list only costs
/// the old behaviour for its value (it is scanned as a token, so a value
/// spelled like a session choice leaves the pane unpinned), so the list errs
/// toward the options a runner or an operator template actually sends. Only a
/// REQUIRED single-value option needs listing: because every session choice
/// is option-shaped, an option with an optional or variadic value never
/// takes one as its value.
pub const CLAUDE_VALUE_FLAGS: &[&str] = &[
    "--name",
    "-n",
    "--model",
    "--fallback-model",
    "--permission-mode",
    "--permission-prompt-tool",
    "--append-system-prompt",
    "--append-system-prompt-file",
    "--system-prompt",
    "--system-prompt-file",
    "--output-format",
    "--input-format",
    "--settings",
    "--setting-sources",
    "--agent",
    "--agents",
    "--effort",
    "--max-turns",
    "--max-budget-usd",
    "--json-schema",
    "--plugin-dir",
    "--autocompact",
    "--debug-file",
    "--environment",
    "--permission-prompts",
    "--plugin-url",
    "--remote-control-session-name-prefix",
    "--system-prompt-snapshot",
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
    fn session_choice_tokens_are_recognised() {
        for argv in [
            &["--session-id", "x"][..],
            &["--resume"],
            &["-r", "x"],
            &["--continue"],
            &["-c"],
            &["--Session-Id=x"],
            &["--resume=x"],
            &["--from-pr", "12"],
            &["--from-pr"],
            &["--from-pr=12"],
            &["--teleport"],
            &["--teleport=s"],
            &["--cloud", "x"],
            &["--cloud=x"],
            &["--model", "opus", "-c"],
            &["--add-dir", "a", "b", "--continue"],
            &["--name", "--", "-c"],
            &["-w", "-c"],
        ] {
            assert!(
                claude_argv_chooses_session(argv),
                "{argv:?} chooses a session"
            );
        }
    }

    #[test]
    fn an_option_value_is_not_a_session_choice() {
        for argv in [
            // Claude Code has no `resume` subcommand (2.1.334), so a bare
            // `resume` is a prompt word, not a session choice.
            &["resume"][..],
            &["--verbose", "resume"],
            &["-w", "resume"],
            &["--name", "--resume"],
            &["-n", "-c"],
            &["--model", "-r"],
            &["--name", "--from-pr", "--verbose"],
            &["--add-dir", "a", "--", "-c"],
            &["--allowedTools", "Bash", "--", "-c"],
            &["--session-id-ish"],
            &["--", "-c"],
            &["--name=--resume"],
            &["--plugin-dir", "p", "--verbose"],
            &["-w", "--", "-c"],
        ] {
            assert!(
                !claude_argv_chooses_session(argv),
                "{argv:?} chooses no session"
            );
        }
    }

    /// Every session choice is option-shaped (longer than `-` and starting
    /// with it, commander's option test). That is what makes optional-value
    /// and variadic options harmless to the scans: commander gives those
    /// options only NON-option tokens, so none of them can swallow a choice,
    /// a [`CLAUDE_VALUE_FLAGS`] member or a `--`, and no scan models them. A
    /// bare-word choice (a future `resume` subcommand, say) turns this red,
    /// and then that modelling has to come back in all three scans.
    #[test]
    fn every_session_choice_token_is_option_shaped() {
        for t in CLAUDE_SESSION_CHOICE_FLAGS
            .iter()
            .chain(CLAUDE_SESSION_CHOICE_INLINE_PREFIXES)
        {
            assert!(
                t.len() > 1 && t.starts_with('-'),
                "session choice {t:?} is not option-shaped"
            );
            assert_eq!(
                *t,
                t.to_ascii_lowercase(),
                "session choice {t:?} must be lower-case (the scan lower-cases the token)"
            );
        }
        for p in CLAUDE_SESSION_CHOICE_INLINE_PREFIXES {
            let flag = p.strip_suffix('=').expect("an inline prefix ends with `=`");
            assert!(
                CLAUDE_SESSION_CHOICE_FLAGS.contains(&flag),
                "inline prefix {p:?} has no bare spelling in the choice set"
            );
        }
    }

    /// One argv table every session-choice scan is held to: the Rust scan
    /// here, and the bash / .cmd identity shim loops below. `true` = the argv
    /// already chooses a session, so the shim must not pin.
    const SCAN_CASES: &[(&[&str], bool)] = &[
        (&["--session-id", "x"], true),
        (&["--resume"], true),
        (&["-r", "x"], true),
        (&["--continue"], true),
        (&["-c"], true),
        (&["--model", "opus", "-c"], true),
        (&["--add-dir", "a", "b", "--continue"], true),
        (&["--name", "--", "-c"], true),
        (&["--name", "", "-c"], true),
        (&["--name", "--resume"], false),
        (&["-n", "-c"], false),
        (&["--model", "-r"], false),
        (&["--add-dir", "a", "-c"], true),
        (&["--add-dir", "", "-c"], true),
        (&["--allowedTools", "Bash", "-c", "--", "-c"], true),
        (&["--", "-c"], false),
        (&["--add-dir", "a", "--", "-c"], false),
        (&["--plugin-dir", "p", "--verbose"], false),
        (&["--add-dir", "a", "-", "-c"], true),
        (&["-p", "hi"], false),
        (&["--file", "a", "-c"], true),
        (&["--file", "a", "b", "-c"], true),
        (&["--system-prompt-snapshot", "-c"], false),
        (&["--autocompact", "-c"], false),
        (&["--environment", "-r", "--continue"], true),
        (&["--name", "Why?", "-c"], true),
        (&["--name", "x*", "-c"], true),
        // Flip rows (plan 2026-12-03-session-choice-scans-…): a bare `resume`
        // is a prompt word, and an optional-value option before it changes
        // nothing; `--from-pr`, `--teleport` and `--cloud` resume or attach a
        // session that is not the runner's pin.
        (&["resume"], false),
        (&["--verbose", "resume"], false),
        (&["-w", "resume"], false),
        (&["-d", "resume"], false),
        (&["--remote-control", "resume"], false),
        (&["--from-pr", "12"], true),
        (&["--from-pr"], true),
        (&["--from-pr=12"], true),
        (&["--teleport"], true),
        (&["--cloud", "x"], true),
        (&["--cloud=x"], true),
        // Guard rows: an optional-value option never swallows an
        // option-shaped token, so no scan models one.
        (&["-w", "-c"], true),
        (&["-w", "--", "-c"], false),
        (&["-w"], false),
        (&["--name", "--from-pr"], false),
        // Lower-case only: the bash `case` matches case-sensitively while the
        // Rust and .cmd scans do not. Claude Code itself refuses `--Resume` as
        // an unknown option (2.1.334), so a mixed-case row has no right answer
        // to share; `session_choice_tokens_are_recognised` keeps the Rust one.
        (&["--resume=x"], true),
        (&["--session-id=x"], true),
        // cmd splits an unquoted argument on `=`, `,` and `;`; the .cmd scan
        // reads the raw command line instead, so these agree everywhere.
        (&["--name", "a=-c"], false),
        (&["--model", "o;-r"], false),
        (&["--name", "a,-c"], false),
        (&["--add-dir=a", "-c"], true),
        // cmd metacharacters inside a QUOTED value (the space makes the
        // harness quote it; unquoted, the harness's own `cmd /c` eats them).
        (&["--name", "a!b c", "-c"], true),
        (&["--name", "a&b c", "-c"], true),
        (&["--name", "a^b c", "-c"], true),
        // cmd metacharacters that reach the .cmd shim's raw command line
        // UNQUOTED (no space, so the harness does not quote them; its own
        // `cmd /c` turns `^&` into `&`). Capturing that line must never run
        // them: an echo would print, a redirect would leave a file behind.
        (&["--name", "a^&echo", "INJECTED"], false),
        (&["--name", "a^|echo", "PIPED"], false),
        (&["--name", "a^>injected.txt"], false),
        // REM's `/?` help, which a capture through REM must not trip.
        (&["/?"], false),
        (&[], false),
    ];

    /// Rows where the .cmd scan's verdict DIFFERS from the Rust one, pinned to
    /// the verdict the .cmd scan gives today so drift is visible in both
    /// directions. The .cmd walk does not model the `\"` escapes Rust's
    /// `Command` (and the MSVCRT rule) use for a literal quote inside a value.
    /// A row the .cmd scan starts to agree on moves to [`SCAN_CASES`].
    ///
    /// The two directions differ in harm. A false CHOICE (cmd 1, Rust 0) only
    /// costs the pin: the pane runs unpinned. A missed choice (cmd 0, Rust 1)
    /// is the harmful one: the shim appends `--session-id` beside the user's
    /// real `-c`, and Claude Code refuses the pair, so the pane fails to start.
    #[cfg(windows)]
    const CMD_SPLIT_RESIDUAL_CASES: &[(&[&str], bool)] = &[
        // False choice (unpinned pane): the escaped quote ends cmd's quoted run.
        (&["--name", "a\" -c"], true),
        // MISSED choice (pane fails to start): the real `-c` lands inside a
        // quoted run cmd opened at the escaped quote.
        (&["--name", "q\"x y", "-c"], false),
        // False choice (unpinned pane).
        (&["--name", "a\"b", " -c"], true),
    ];

    /// One argv table for the SUBCOMMAND check, held to the same three scans as
    /// [`SCAN_CASES`]. `true` = the argv names a `claude` subcommand, so no
    /// shim may append `--settings`, `--mcp-config` or `--session-id`.
    const SUBCOMMAND_CASES: &[(&[&str], bool)] = &[
        (&["mcp", "list"], true),
        (&["mcp"], true),
        (&["doctor"], true),
        (&["plugins", "list"], true),
        (&["plugin", "list"], true),
        (&["update"], true),
        (&["upgrade"], true),
        (&["kill", "abc"], true),
        (&["stop", "abc"], true),
        (&["auto-mode"], true),
        (&["setup-token"], true),
        (&["ultrareview"], true),
        // `-d [filter]` takes `mcp` as its optional value (commander), so
        // this is a session start with a debug filter, not a subcommand.
        (&["-d", "mcp", "list"], false),
        // Residual, pinned: a subcommand after an option is NOT detected, so
        // the flags are still appended and the command fails as it did before.
        (&["--model", "opus", "mcp", "list"], false),
        (&["--verbose", "mcp"], false),
        // `--` ends the options; what follows is a prompt.
        (&["--", "mcp", "list"], false),
        // Whole-token, case-sensitive match on the FIRST token only.
        (&["mcpx"], false),
        (&["MCP", "list"], false),
        (&["resume"], false),
        (&["help"], false),
        (&["hello", "mcp"], false),
        (&["-p", "doctor"], false),
        (&["--name", "mcp"], false),
        (&[""], false),
        (&[], false),
    ];

    #[test]
    fn the_rust_subcommand_check_matches_the_shared_table() {
        let wrong: Vec<_> = SUBCOMMAND_CASES
            .iter()
            .filter(|(argv, want)| claude_argv_names_subcommand(argv) != *want)
            .collect();
        assert!(
            wrong.is_empty(),
            "rows the Rust check gets wrong: {wrong:?}"
        );
    }

    /// A subcommand is never a session choice and never a value flag, so the
    /// two predicates cannot disagree about one token.
    #[test]
    fn no_subcommand_is_a_session_choice_or_a_value_flag() {
        for s in CLAUDE_SUBCOMMANDS {
            assert!(!CLAUDE_SESSION_CHOICE_FLAGS.contains(s), "{s}");
            assert!(!CLAUDE_VALUE_FLAGS.contains(s), "{s}");
            assert!(!s.starts_with('-'), "{s} is option-shaped");
        }
    }

    #[test]
    fn the_rust_scan_matches_the_shared_table() {
        let wrong: Vec<_> = SCAN_CASES
            .iter()
            .filter(|(argv, want)| claude_argv_chooses_session(argv) != *want)
            .collect();
        assert!(wrong.is_empty(), "rows the Rust scan gets wrong: {wrong:?}");
    }

    /// Run `script` (one shim's scan, extracted verbatim, plus a line printing
    /// its verdict) over every row of `cases` and compare what it prints with
    /// the table. A failure names the exit status and stderr, so a script
    /// that errored reads as an error, not as a bare 0-vs-1 mismatch. The
    /// script runs in its own empty directory, and a row that leaves any other
    /// file there (a redirect the scan executed) fails too.
    ///
    /// The `cmd /c` line holds more than two quotes on the empty-argument
    /// rows, so a temp dir whose path contains a space would break it (cmd
    /// strips the first and last quote); CI and default Windows temp paths
    /// have none.
    fn assert_script_scan_matches(
        program: &str,
        pre_args: &[&str],
        file_name: &str,
        script: &str,
        cases: &[(&[&str], bool)],
    ) {
        let dir = tempfile::tempdir().unwrap();
        // TEMP / TMP point at a second empty dir, so a capture dir the .cmd
        // scan leaks (or one it writes anywhere but there) fails the row.
        let tmp = tempfile::tempdir().unwrap();
        let path = dir.path().join(file_name);
        std::fs::write(&path, script).unwrap();
        let mut wrong = Vec::new();
        for (argv, want) in cases {
            let out = std::process::Command::new(program)
                .args(pre_args)
                .arg(&path)
                .args(argv.iter())
                .current_dir(dir.path())
                .env("TEMP", tmp.path())
                .env("TMP", tmp.path())
                .output()
                .unwrap_or_else(|e| panic!("{program} did not start: {e}"));
            let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let want = if *want { "1" } else { "0" };
            if got != want {
                wrong.push(format!(
                    "{argv:?}: want {want}, got {got:?} (status {:?}, stderr {:?})",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            for entry in std::fs::read_dir(dir.path()).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() != file_name {
                    wrong.push(format!("{argv:?}: left {:?} behind", entry.file_name()));
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            for entry in std::fs::read_dir(tmp.path()).unwrap() {
                let entry = entry.unwrap();
                wrong.push(format!("{argv:?}: left {:?} in TEMP", entry.file_name()));
                let _ = std::fs::remove_dir_all(entry.path());
                let _ = std::fs::remove_file(entry.path());
            }
        }
        assert!(
            wrong.is_empty(),
            "{program} scan disagrees with the shared table on {} row(s):\n{}",
            wrong.len(),
            wrong.join("\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_bash_shim_scan_matches_the_shared_table() {
        const BASH: &str = include_str!("../resources/intercept/identity_shim.bash");
        let start = BASH
            .find("user_chose_session=0\n")
            .expect("bash shim has the scan");
        let end = BASH
            .get(start..)
            .and_then(|rest| rest.find("\ndone\n"))
            .expect("bash scan loop closes")
            + start
            + "\ndone\n".len();
        let body = BASH.get(start..end).expect("scan slice");
        let script = format!("{body}echo \"$user_chose_session\"\n");
        assert_script_scan_matches("bash", &[], "scan.sh", &script, SCAN_CASES);
    }

    #[cfg(unix)]
    #[test]
    fn the_bash_shim_subcommand_check_matches_the_shared_table() {
        const BASH: &str = include_str!("../resources/intercept/identity_shim.bash");
        // Its own anchor: the first-token check is a separate block from the
        // session-choice loop, so the loop's extraction never reaches it.
        let start = BASH
            .find("user_ran_subcommand=0\n")
            .expect("bash shim has the subcommand check");
        let end = BASH
            .get(start..)
            .and_then(|rest| rest.find("\nesac\n"))
            .expect("bash subcommand check closes")
            + start
            + "\nesac\n".len();
        let body = BASH.get(start..end).expect("subcommand slice");
        let script = format!("{body}echo \"$user_ran_subcommand\"\n");
        assert_script_scan_matches("bash", &[], "sub.sh", &script, SUBCOMMAND_CASES);
    }

    /// The .cmd shim's scan, extracted verbatim from `set "USER_CHOSE=0"` to
    /// the `:scan_args_done` label, as a runnable script that ends by echoing
    /// `echo_vars` (delayed-expansion spellings, e.g. `!USER_CHOSE!`).
    #[cfg(windows)]
    fn cmd_scan_script(echo_vars: &str) -> String {
        const CMD: &str = include_str!("../resources/intercept/identity_shim.cmd");
        let start = CMD
            .find("set \"USER_CHOSE=0\"")
            .expect("cmd shim has the scan");
        // Anchor on the LABEL line, which closes the scan's raw-argv walk.
        const LABEL: &str = "\n:scan_args_done";
        let end = CMD
            .get(start..)
            .and_then(|rest| rest.find(LABEL))
            .expect("cmd scan closes")
            + start
            + LABEL.len();
        let body = CMD.get(start..end).expect("scan slice");
        format!(
            "@echo off\r\nsetlocal EnableDelayedExpansion\r\n{}\r\necho {echo_vars}\r\n",
            body.replace("\r\n", "\n").replace('\n', "\r\n")
        )
    }

    #[cfg(windows)]
    #[test]
    fn the_cmd_shim_scan_matches_the_shared_table() {
        let script = cmd_scan_script("!USER_CHOSE!");
        assert_script_scan_matches("cmd.exe", &["/d", "/c"], "scan.cmd", &script, SCAN_CASES);
    }

    #[cfg(windows)]
    #[test]
    fn the_cmd_shim_subcommand_check_matches_the_shared_table() {
        let script = cmd_scan_script("!SUBCOMMAND!");
        assert_script_scan_matches(
            "cmd.exe",
            &["/d", "/c"],
            "scan.cmd",
            &script,
            SUBCOMMAND_CASES,
        );
    }

    /// The .cmd scan's known divergences stay exactly as pinned: each row
    /// gives the pinned verdict under cmd, and the Rust scan still disagrees
    /// with it (else the row has stopped being a residual and belongs in
    /// [`SCAN_CASES`]).
    #[cfg(windows)]
    #[test]
    fn the_cmd_shim_scan_residual_is_pinned() {
        for (argv, cmd_verdict) in CMD_SPLIT_RESIDUAL_CASES {
            assert_ne!(
                claude_argv_chooses_session(argv),
                *cmd_verdict,
                "{argv:?} is no longer a cmd-only residual; move it to SCAN_CASES"
            );
        }
        let script = cmd_scan_script("!USER_CHOSE!");
        assert_script_scan_matches(
            "cmd.exe",
            &["/d", "/c"],
            "scan.cmd",
            &script,
            CMD_SPLIT_RESIDUAL_CASES,
        );
    }

    /// The .cmd capture fails OPEN (session treated as chosen, no pin,
    /// `CAPTURE_FAILED=1`) and never writes to or removes a dir it did not
    /// create: when every `md` loses the race to a peer (simulated by letting
    /// `md` create the dir and then reporting failure, as a peer's earlier md
    /// would), and when neither TEMP nor TMP is an existing dir (no parent
    /// chain is created for them).
    #[cfg(windows)]
    #[test]
    fn the_cmd_shim_capture_fails_open_without_touching_a_peers_dir() {
        const MD: &str = "md \"%ARGV_TRY%\" 2>nul || goto :scan_argv_dir";
        let script = cmd_scan_script("!USER_CHOSE! !CAPTURE_FAILED!");
        assert_eq!(script.matches(MD).count(), 1, "the capture's md line");
        let run = |script: &str, temp: &std::path::Path, tmp: &std::path::Path| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("scan.cmd");
            std::fs::write(&path, script).unwrap();
            let out = std::process::Command::new("cmd.exe")
                .args(["/d", "/c"])
                .arg(&path)
                .args(["-p", "hi"])
                .env("TEMP", temp)
                .env("TMP", tmp)
                .output()
                .expect("cmd.exe starts");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        // Every md "loses": the dir exists (a peer's) but md reports failure.
        let peers = tempfile::tempdir().unwrap();
        let raced = script.replace(
            MD,
            "md \"%ARGV_TRY%\" 2>nul & cmd /d /c exit 1 || goto :scan_argv_dir",
        );
        assert_eq!(run(&raced, peers.path(), peers.path()), "1 1");
        let dirs: Vec<_> = std::fs::read_dir(peers.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(dirs.len(), 20, "20 attempts, each a peer's dir: {dirs:?}");
        for d in &dirs {
            assert!(
                d.is_dir() && std::fs::read_dir(d).unwrap().next().is_none(),
                "a peer's dir was written to or removed: {d:?}"
            );
        }

        // Neither TEMP nor TMP exists: fail open, and create no parents.
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        assert_eq!(
            run(&script, &missing.join("temp"), &missing.join("tmp")),
            "1 1"
        );
        assert!(!missing.exists(), "md created a parent chain");

        // TEMP missing, TMP usable: the capture works through TMP and cleans up.
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(run(&script, &missing, tmp.path()), "0 0");
        assert!(std::fs::read_dir(tmp.path()).unwrap().next().is_none());
    }

    /// The .cmd scan's policy-delivery flags: the delivered file passed to
    /// `--append-system-prompt-file` in EITHER spelling keeps the marker, any
    /// other file does not, and a replacement prompt in either spelling is
    /// seen. With `=` no longer split by cmd, the inline spelling needs its
    /// own check (`.bash` does the same with `${a#--append-system-prompt-file=}`).
    #[cfg(windows)]
    #[test]
    fn the_cmd_shim_scan_keeps_the_policy_sha_only_for_the_delivered_file() {
        const FILE: &str = r"C:\policy\delivered.md";
        let inline = format!("--append-system-prompt-file={FILE}");
        let cases: &[(&[&str], &str)] = &[
            (&["--append-system-prompt-file", FILE], "1 0"),
            (&[inline.as_str()], "1 0"),
            (&["--append-system-prompt-file", "other.md"], "0 0"),
            (&["--append-system-prompt-file=other.md"], "0 0"),
            (&["--name", "x"], "0 0"),
            (&["--system-prompt=x"], "0 1"),
            (&["--system-prompt", "x"], "0 1"),
            (&["--system-prompt-file=x"], "0 1"),
            (&["--system-prompt-file", "x"], "0 1"),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.cmd");
        std::fs::write(
            &path,
            cmd_scan_script("!KEEP_POLICY_SHA! !REPLACEMENT_PROMPT!"),
        )
        .unwrap();
        let mut wrong = Vec::new();
        for (argv, want) in cases {
            let out = std::process::Command::new("cmd.exe")
                .args(["/d", "/c"])
                .arg(&path)
                .args(argv.iter())
                .env("QONTINUI_POLICY_DELIVERED_FILE", FILE)
                .output()
                .expect("cmd.exe starts");
            let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if got != *want {
                wrong.push(format!(
                    "{argv:?}: want {want:?} (KEEP_POLICY_SHA REPLACEMENT_PROMPT), got {got:?}, stderr {:?}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The script shims carry their own copies of the value-option list and
    /// of the session-choice set. Every option the Rust scan skips must be
    /// skipped by both scripts too, and every choice it recognises must be
    /// recognised by both, or a script-shim pane is pinned (or left unpinned)
    /// where the runner predicts otherwise (review round 5, A1).
    #[test]
    fn script_shims_carry_the_same_option_lists() {
        const BASH: &str = include_str!("../resources/intercept/identity_shim.bash");
        const CMD: &str = include_str!("../resources/intercept/identity_shim.cmd");
        // The `case` pattern line that starts with `first|` (the whole pattern,
        // first flag included).
        let bash_list = |first: &str| -> Vec<String> {
            let marker = format!("{first}|");
            let line = BASH
                .lines()
                .find(|l| l.trim_start().starts_with(&marker))
                .unwrap_or_else(|| panic!("bash shim has no `{marker}` pattern line"));
            line.trim()
                .trim_end_matches(')')
                .split('|')
                .map(|f| f.trim().to_string())
                .collect()
        };
        let cmd_list = |var: &str| -> Vec<String> {
            let prefix = format!("set \"{var}= ");
            let line = CMD
                .lines()
                .find(|l| l.trim_start().starts_with(&prefix))
                .unwrap_or_else(|| panic!("cmd shim has no `{var}` list"));
            line.trim_start()
                .trim_start_matches(&prefix)
                .trim_end_matches(" \"")
                .split(' ')
                .map(str::to_string)
                .collect()
        };
        let sorted = |v: &[&str]| -> Vec<String> {
            let mut v: Vec<String> = v.iter().map(|s| s.to_string()).collect();
            v.sort();
            v
        };
        // The bash choice line mixes both sets: `X=*` is an inline prefix `X=`.
        let (bash_prefixes, bash_choices): (Vec<String>, Vec<String>) = bash_list("--session-id")
            .into_iter()
            .partition(|f| f.ends_with("=*"));
        let bash_prefixes: Vec<String> = bash_prefixes
            .into_iter()
            .map(|f| f.trim_end_matches('*').to_string())
            .collect();
        // The .cmd scan checks each inline prefix on its own line,
        // `if /I "!TOK:~0,N!"=="<prefix>" set "USER_CHOSE=1"`; N must be the
        // prefix's length, or the line can never match.
        let cmd_prefixes: Vec<String> = CMD
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("if /I \"!TOK:~0,") && l.ends_with("set \"USER_CHOSE=1\""))
            .map(|l| {
                let rest = l.trim_start_matches("if /I \"!TOK:~0,");
                let (n, rest) = rest.split_once("!\"==\"").expect("prefix check shape");
                let prefix = rest.split('"').next().expect("quoted prefix");
                assert_eq!(
                    n.parse::<usize>().ok(),
                    Some(prefix.len()),
                    "cmd prefix check for {prefix:?} slices {n} chars"
                );
                prefix.to_string()
            })
            .collect();
        for (got, want, which) in [
            (bash_list("--name"), CLAUDE_VALUE_FLAGS, "bash value"),
            (cmd_list("VALUE_FLAGS"), CLAUDE_VALUE_FLAGS, "cmd value"),
            (bash_choices, CLAUDE_SESSION_CHOICE_FLAGS, "bash choice"),
            (
                cmd_list("CHOICE_FLAGS"),
                CLAUDE_SESSION_CHOICE_FLAGS,
                "cmd choice",
            ),
            (
                bash_prefixes,
                CLAUDE_SESSION_CHOICE_INLINE_PREFIXES,
                "bash inline choice",
            ),
            (
                cmd_prefixes,
                CLAUDE_SESSION_CHOICE_INLINE_PREFIXES,
                "cmd inline choice",
            ),
            (bash_list("agents"), CLAUDE_SUBCOMMANDS, "bash subcommand"),
            (
                cmd_list("SUBCOMMANDS"),
                CLAUDE_SUBCOMMANDS,
                "cmd subcommand",
            ),
        ] {
            let mut got = got;
            got.sort();
            assert_eq!(got, sorted(want), "{which} list drifted from the Rust list");
        }
    }
}

/// End-to-end forwarding through the materialized `.cmd` shim: a stub `claude.cmd`
/// that echoes the arguments it receives stands in for the real tool, so what is
/// asserted is the argv the real claude would see. Plan
/// `2026-12-03-identity-shim-appends-flags-to-claude-subcommands-and-cmd-shim-mangles-forwarded-args`
/// Phases 3 and 4: no flags appended to a subcommand, and `!`, `^` and `/?`
/// forwarded intact (CALL ate `!`, doubled `^` inside quotes and answered `/?`).
#[cfg(all(test, windows))]
mod cmd_shim_forwarding {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const CMD: &str = include_str!("../resources/intercept/identity_shim.cmd");

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qontinui-cmd-forward-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// Run the shim with `args` and return the stub's echoed argument line.
    fn forwarded(
        shim_dir: &Path,
        real_dir: &Path,
        args: &[&str],
        pin: Option<&str>,
        hook: &str,
        mcp: &str,
    ) -> String {
        let mut cmd = Command::new("cmd.exe");
        cmd.arg("/d").arg("/c").arg(shim_dir.join("claude.cmd"));
        cmd.args(args);
        let sys = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        cmd.env("PATH", format!("{};{sys}\\System32", real_dir.display()));
        for k in [
            "QONTINUI_INSTALL_INTERCEPT_GUARD",
            "QONTINUI_INSTALL_INTERCEPT_PORT",
            "QONTINUI_PINNED_SESSION_ID",
        ] {
            cmd.env_remove(k);
        }
        cmd.env("QONTINUI_CLAUDE_HOOK_SETTINGS", hook);
        cmd.env("QONTINUI_MCP_CONFIG", mcp);
        cmd.env("QONTINUI_SHIM_RESOLVE_WAIT_SECS", "0");
        if let Some(p) = pin {
            cmd.env("QONTINUI_PINNED_SESSION_ID", p);
        }
        let out =
            crate::process_helpers::output_with_timeout(cmd, std::time::Duration::from_secs(60))
                .expect("run cmd.exe");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        stdout
            .lines()
            .find_map(|l| {
                l.trim_end()
                    .strip_prefix("ARGV[")
                    .and_then(|l| l.strip_suffix(']'))
            })
            // The empty SETTINGS/MCPCFG slots leave spaces; they are not argv.
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_else(|| {
                format!(
                    "<no stub output> stdout={stdout:?} stderr={:?}",
                    String::from_utf8_lossy(&out.stderr)
                )
            })
    }

    #[test]
    fn the_cmd_shim_forwards_arguments_intact_and_appends_nothing_to_a_subcommand() {
        let root = scratch("fwd");
        let shim_dir = root.join("shim");
        let real_dir = root.join("real");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let shim = CMD
            .replace("@@TOOL@@", "claude")
            .replace("@@SHIM_DIR@@", &shim_dir.display().to_string())
            .replace("\r\n", "\n")
            .replace('\n', "\r\n");
        std::fs::write(shim_dir.join("claude.cmd"), shim).unwrap();
        std::fs::write(
            real_dir.join("claude.cmd"),
            "@echo off\r\necho ARGV[%*]\r\n",
        )
        .unwrap();

        // The hook settings and MCP config exist, so a subcommand that wrongly
        // got them appended would show here (the old shim did).
        std::fs::write(root.join("hook.json"), "{}").unwrap();
        std::fs::write(root.join("mcp.json"), "{}").unwrap();

        // (argv, pin, what the real claude must receive)
        let cases: &[(&[&str], Option<&str>, &str)] = &[
            // Defect 1: nothing appended to a subcommand, pinned or not.
            (&["mcp", "list"], Some("pin-1"), "mcp list"),
            (&["mcp", "list"], None, "mcp list"),
            (
                &["--resume", "abc"],
                None,
                "--resume abc --settings HOOK --mcp-config MCP",
            ),
            (&["doctor"], Some("pin-1"), "doctor"),
            // The pin is still appended to a real session.
            (
                &["--name", "x"],
                Some("pin-1"),
                "--name x --settings HOOK --mcp-config MCP --session-id pin-1",
            ),
            // Defect 2: `!` survives.
            (
                &["--name", "a!b c", "-p", "hello!"],
                None,
                "--name \"a!b c\" -p hello! --settings HOOK --mcp-config MCP",
            ),
            // `^` inside quotes is not doubled.
            (
                &["-p", "a^b c"],
                None,
                "-p \"a^b c\" --settings HOOK --mcp-config MCP",
            ),
            // Defect 3: `/?` reaches claude, not CALL.
            (&["/?"], None, "/? --settings HOOK --mcp-config MCP"),
        ];
        let hook = root.join("hook.json").display().to_string();
        let mcp = root.join("mcp.json").display().to_string();
        let mut failures = Vec::new();
        for (args, pin, want) in cases {
            let want = want
                .replace("HOOK", &format!("\"{hook}\""))
                .replace("MCP", &format!("\"{mcp}\""));
            let got = forwarded(&shim_dir, &real_dir, args, *pin, &hook, &mcp);
            if got != want {
                failures.push(format!(
                    "argv {args:?} pin {pin:?}: got {got:?}, want {want:?}"
                ));
            }
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
