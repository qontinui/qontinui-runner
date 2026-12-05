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
/// session? Then nothing may add a second one. Exact token match,
/// case-insensitive: `--session-id`, `--resume`, `-r`, `--continue`, `-c`,
/// plus the `--session-id=…` / `--resume=…` inline forms, and a `-c` / `-r`
/// read out of a short-option cluster (`-pc`, `-rabc`, `-pr x`; see
/// [`claude_argv_scanned_tokens`]). A bare `resume` is
/// NOT one: Claude Code 2.1.334 neither registers a `resume` command nor
/// dispatches the word before parsing, so `claude resume` is a prompt and is
/// pinned (plan-library edge `23d2295f-98d4-4eaa-a999-ab2927ae0e4f`). A merely-prefixed token (`--session-id-ish`) does NOT match,
/// and neither does anything after a `--`, which is positional. Nor does the
/// VALUE of a Claude Code option that takes one ([`CLAUDE_VALUE_FLAGS`],
/// [`CLAUDE_VARIADIC_FLAGS`]): in `--name resume` or `--model -c` the token
/// names a session title or a model, not a session choice, and reading it as
/// one would leave the pane unpinned.
///
/// The Rust spelling of that set, shared by every Rust reader: the native
/// identity shim (`bin/qontinui_shim.rs`) decides from it whether to append
/// `--session-id $QONTINUI_PINNED_SESSION_ID`, the runner's terminal seam
/// decides from it whether a pane started without that shim lost its pin, and
/// the launch-template composer (`claude_session::launch_spec`) drops a
/// template unit it matches when the spec pins the session (plan
/// `2026-11-21-a-live-claude-session-loses-its-sessions-pid-json-record`,
/// Phase 2). It is NOT yet the only spelling: the `.bash` and `.cmd` script
/// shims (`resources/intercept/identity_shim.bash` / `.cmd`) carry their own
/// copies of the list — a recorded follow-up, plan-library edge
/// `2ce2a5a6-da43-4585-a372-d533fb50b7e7`.
pub fn claude_argv_chooses_session<S: AsRef<str>>(args: &[S]) -> bool {
    claude_argv_scanned_tokens(args).into_iter().any(|a| {
        let t = a.to_ascii_lowercase();
        matches!(
            t.as_str(),
            "--session-id" | "--resume" | "-r" | "--continue" | "-c"
        ) || t.starts_with("--session-id=")
            || t.starts_with("--resume=")
    })
}

/// The tokens of a `claude` argv that Claude Code reads as options or
/// commands, in order: every token before the first `--` that is not itself
/// the VALUE of an option in [`CLAUDE_VALUE_FLAGS`] / [`CLAUDE_VARIADIC_FLAGS`]
/// (commander's rules, below), with each short-option cluster expanded into
/// the options commander reads from it (`-pc` is `-p`, `-c`). Tokens are
/// returned as written (case kept). [`claude_argv_chooses_session`] reads a
/// session choice from these, and the identity shim's `non_session_invocation`
/// (`bin/qontinui_shim.rs`) reads `--version` / `--help` from them, so
/// `--model -v` is a model named `-v`, not the version flag, on both.
///
/// The walk is the 2.1.334 bundle's own `parseOptions`:
/// `if(b.required){if(h++===e.length)…}else if(b.optional&&_n(e,h))h++;
/// while(b.variadic&&_n(e,h))h++`, where `_n` is "a next token exists and is
/// not option-looking" and option-looking is `kn(v)`:
/// `v.length>1&&v[0]==="-"`. So a REQUIRED option takes its FIRST value
/// unconditionally, even `-h`, `--` or `-c`, and a variadic one then goes on
/// taking tokens while they are not option-looking. A token commander does not
/// find whole that starts with ONE dash is a short-option cluster
/// (`k=this.#o.get(v.slice(0,2))`): a boolean letter is read as its option and
/// commander re-reads `-<rest>` as the next token, while the first letter
/// that takes a value (required or optional) takes the rest of the cluster as
/// that value. A re-read `-<rest>` is a whole token again: `-pn` reads `-n`,
/// which takes the next token; `-p-` re-reads `--`, the terminator. A cluster
/// whose first letter is not a root short option stays one token (commander
/// files it as unknown; Claude Code refuses it, or prints help for a re-read
/// `-h`).
pub fn claude_argv_scanned_tokens<S: AsRef<str>>(args: &[S]) -> Vec<String> {
    let mut scanned = Vec::new();
    let mut tokens = args.iter().map(AsRef::as_ref).peekable();
    // The rest of a short-option cluster, re-read as a token of its own.
    let mut pending: Option<String> = None;
    loop {
        let a = match pending.take() {
            Some(rest) => rest,
            None => match tokens.next() {
                Some(t) => t.to_string(),
                None => break,
            },
        };
        // `--` ends the options, so nothing after it is scanned. A `--` that
        // is an option's VALUE (`--name -- -c`, `--add-dir -- -c`) never
        // reaches here: it is consumed below, as commander consumes it, and
        // the scan goes on.
        if a == "--" {
            break;
        }
        // An option's value is never itself an option. Inline `--flag=value`
        // carries its value in the same token, so only the bare spelling
        // consumes what follows.
        if CLAUDE_VALUE_FLAGS.contains(&a.as_str()) {
            scanned.push(a);
            tokens.next();
        } else if CLAUDE_VARIADIC_FLAGS.contains(&a.as_str()) {
            scanned.push(a);
            // A variadic option is a required one first: its FIRST value is
            // taken unconditionally (`--betas -h` is a beta named `-h`,
            // `--add-dir -- -h` a directory named `--`). It then takes every
            // following token that is not option-looking (longer than `-`
            // and starting with it), so a `resume` or a lone `-` in that run
            // is a value. A `--` is option-looking, so it ends the run and is
            // then read as the terminator.
            tokens.next();
            while tokens
                .next_if(|v| !(v.len() > 1 && v.starts_with('-')))
                .is_some()
            {}
        } else if let Some((short, rest)) = short_option_cluster(&a) {
            scanned.push(short.to_string());
            if CLAUDE_SHORT_FLAGS.contains(&short) {
                // A boolean letter: commander re-reads the rest as a token.
                pending = Some(format!("-{rest}"));
            }
            // A value-taking letter: the rest of the cluster is its value.
        } else {
            scanned.push(a);
        }
    }
    scanned
}

/// A short-option cluster (`-pc`, `-rabc`): one dash, at least two letters,
/// and a first letter that is a root short option. Returns that option's
/// spelling and the rest of the cluster after its letter. `-d2e` (the
/// boolean `--debug-to-stderr`) is the one multi-letter short option, which
/// commander finds whole; it reads here as `-d` with the value `2e`, which is
/// neither a session choice nor an info flag, so no verdict changes.
fn short_option_cluster(a: &str) -> Option<(&'static str, &str)> {
    let letters = a.strip_prefix('-')?;
    if letters.starts_with('-') || letters.len() < 2 {
        return None;
    }
    let short = CLAUDE_SHORT_FLAGS
        .iter()
        .chain(CLAUDE_SHORT_VALUE_OPTIONS)
        .copied()
        .find(|s| letters.as_bytes().first() == s.as_bytes().get(1))?;
    // The matched first byte is ASCII, so index 1 is a char boundary.
    Some((short, letters.get(1..)?))
}

/// The root command's BOOLEAN short options, read from the 2.1.334 bundle's
/// root option chain (2026-12-06): `-c, --continue`, `-p, --print` and
/// `-v, --version` (registered through `.version(…, "-v, --version", …)`).
/// In a cluster each is read as itself and the rest is re-read. `-h, --help`
/// is NOT one: it is the command's `helpFlag`, kept outside the option map,
/// so commander files a re-read `-h` (`-ph`) as unknown and Claude Code then
/// prints help (`g.some((T)=>T===A.short||T===A.long)`); the walk keeps that
/// `-h` as a token, which the identity shim reads as the help flag.
/// `identity_shim.bash` carries the same letters (a test pins them).
pub const CLAUDE_SHORT_FLAGS: &[&str] = &["-c", "-p", "-v"];

/// The root command's short options that TAKE a value, from the same chain:
/// `-n, --name <name>` (required), and `-d, --debug [filter]`,
/// `-r, --resume [value]`, `-w, --worktree [name]` (optional). In a cluster
/// the first of them takes the rest of the cluster as its value (`-rabc` is
/// `--resume abc`); a re-read lone one is a whole token again (`-pn x` reads
/// `-n x`).
pub const CLAUDE_SHORT_VALUE_OPTIONS: &[&str] = &["-d", "-n", "-r", "-w"];

/// Claude Code options that take exactly ONE value, which is consumed even
/// when it starts with `-`, `--` included (commander's rule for a required
/// option-argument). The script identity shims (`resources/intercept/
/// identity_shim.bash` / `.cmd`) carry the same two lists; a test pins them.
/// Case-sensitive, as the CLI is. A flag missing from this list only costs
/// the old behaviour for its value (it is scanned as a token, so a value
/// spelled like a session choice leaves the pane unpinned, and one spelled
/// `-h` / `-v` reads as an info call that the identity shim passes through
/// unpinned), so the list carries every required-value (`<value>`) root
/// option of the installed bundle (2.1.334, read from its root option chain
/// 2026-12-06), hidden ones included, EXCEPT `--session-id <uuid>`: that
/// option is the session choice itself, so the scan reads it as a choice
/// instead of skipping it as a valued option.
/// Options with an OPTIONAL value (`-d/--debug [filter]`, `-w/--worktree
/// [name]`, …), which take the next token only when it is not an option, are
/// not modelled yet and get that old behaviour (follow-up edge
/// `23d2295f-98d4-4eaa-a999-ab2927ae0e4f`).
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
    // Every other REQUIRED single-value (`--flag <value>`) option of the
    // root command, read from the 2.1.334 bundle's option chain (2026-12-06),
    // hidden ones included. A missing one lets its value be read as a flag:
    // `--prefill -h` would otherwise read as the help flag and unpin.
    "--prefill",
    "--prefill-b64",
    "--deep-link-cwd-b64",
    "--thinking",
    "--thinking-display",
    "--max-thinking-tokens",
    "--task-budget",
    "--advisor",
    "--agent-name",
    "--agent-id",
    "--agent-color",
    "--agent-type",
    "--team-name",
    "--teammate-mode",
    "--parent-session-id",
    "--lead-verify-key",
    "--append-subagent-system-prompt",
    "--append-subagent-system-prompt-file",
    "--plan-mode-instructions",
    "--inherit-permission-mode",
    "--launch-model-request",
    "--watch-artifact",
    "--watch-artifact-no-autoreact",
    "--deep-link-repo",
    "--deep-link-last-fetch",
    "--resume-session-at",
    "--resume-drops-turn",
    "--rewind-files",
    "--fast-mode",
    "--workload",
    "--client-data-url",
    "--managed-settings",
    "--project-config-root",
    "--plugin-dir-no-mcp",
    "--proactivity",
    "--messaging-socket-path",
    "--sdk-url",
    "--runner-declares",
    "--session-began-as-copy",
    "--initialize-fields",
    "--instruction-dirs",
    "--forward-home-settings",
    "--attach-serve",
    "--pool",
    "--correlation-id",
    "--metadata",
    "--ref",
    "--on-branch",
];

/// Claude Code options that take one or more values: the FIRST token after
/// the option unconditionally (whatever it looks like, `--` and `-h`
/// included), then every following token up to the next one longer than `-`
/// that starts with `-` (a lone `-` is a value).
pub const CLAUDE_VARIADIC_FLAGS: &[&str] = &[
    "--add-dir",
    "--allowedTools",
    "--allowed-tools",
    "--disallowedTools",
    "--disallowed-tools",
    "--mcp-config",
    "--tools",
    "--betas",
    "--file",
    // `<servers...>` in the 2.1.334 bundle: variadic, not single-value.
    "--channels",
    "--dangerously-load-development-channels",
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
            &["--verbose", "-c"],
            &["--model", "opus", "-c"],
            &["--add-dir", "a", "b", "--continue"],
            &["--name", "--", "-c"],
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
            &["--name", "resume"][..],
            &["-n", "-c"],
            &["--model", "-r"],
            &["--name", "resume", "--verbose"],
            &["--add-dir", "a", "resume"],
            &["--allowedTools", "Bash", "resume", "--", "-c"],
            &["--session-id-ish"],
            &["--", "resume"],
            &["--name=resume"],
            &["--add-dir", "a", "--", "-c"],
            &["--plugin-dir", "p", "--verbose"],
            &["--add-dir", "a", "-", "resume"],
            // A bare `resume` is a prompt, not a session choice (review A3).
            &["resume"],
            &["--verbose", "resume"],
        ] {
            assert!(
                !claude_argv_chooses_session(argv),
                "{argv:?} chooses no session"
            );
        }
    }

    /// The scanned tokens are the option/command tokens only: no value of a
    /// valued option, nothing after a `--` that is not itself a value. The
    /// identity shim reads `--version` / `--help` from exactly these.
    #[test]
    fn scanned_tokens_skip_option_values_and_stop_at_the_terminator() {
        let cases: &[(&[&str], &[&str])] = &[
            (&[], &[]),
            (&["--version"], &["--version"]),
            (&["--model", "-v"], &["--model"]),
            (&["--model", "opus", "-v"], &["--model", "-v"]),
            (&["--name", "--", "-v"], &["--name", "-v"]),
            (
                &["--add-dir", "a", "b", "-h", "x"],
                &["--add-dir", "-h", "x"],
            ),
            (&["--add-dir", "a", "-", "mcp"], &["--add-dir"]),
            (&["-p", "--", "-v"], &["-p"]),
            (&["--model=-v"], &["--model=-v"]),
            (&["--prefill", "-h"], &["--prefill"]),
            (&["--prefill-b64", "-h"], &["--prefill-b64"]),
            (&["--deep-link-cwd-b64", "-v"], &["--deep-link-cwd-b64"]),
            (&["--channels", "a", "b", "-h"], &["--channels", "-h"]),
            // A variadic option's FIRST value is taken whatever it looks like
            // (review r15 A1).
            (&["--betas", "-h"], &["--betas"]),
            (&["--add-dir", "-v", "hi"], &["--add-dir"]),
            (&["--file", "-h"], &["--file"]),
            (&["--add-dir", "-c"], &["--add-dir"]),
            (&["--add-dir", "--", "-h"], &["--add-dir", "-h"]),
            (&["--add-dir", "--", "a", "-c"], &["--add-dir", "-c"]),
            // Short-option clusters, as commander expands them (review r15 A3).
            (&["-pc", "resume"], &["-p", "-c", "resume"]),
            (&["-cp"], &["-c", "-p"]),
            (&["-rabc", "resume"], &["-r", "resume"]),
            (&["-pr", "abc"], &["-p", "-r", "abc"]),
            (&["-pnx", "-c"], &["-p", "-n", "-c"]),
            (&["-pn", "-c"], &["-p", "-n"]),
            (&["-nc"], &["-n"]),
            (&["-dc"], &["-d"]),
            (&["-ph"], &["-p", "-h"]),
            (&["-pv"], &["-p", "-v"]),
            (&["-hp"], &["-hp"]),
            (&["-p-", "-c"], &["-p"]),
            (&["-p-x"], &["-p", "--x"]),
        ];
        for (argv, want) in cases {
            assert_eq!(claude_argv_scanned_tokens(argv), *want, "{argv:?}");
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
        // A bare `resume` is a PROMPT (review A3): 2.1.334 has no such
        // command, so it is pinned.
        (&["resume"], false),
        (&["--verbose", "resume"], false),
        (&["resume", "-c"], true),
        (&["--model", "opus", "-c"], true),
        (&["--add-dir", "a", "b", "--continue"], true),
        (&["--name", "--", "-c"], true),
        (&["--name", "", "-c"], true),
        (&["--name", "resume"], false),
        (&["-n", "-c"], false),
        (&["--model", "-r"], false),
        (&["--add-dir", "a", "resume"], false),
        (&["--add-dir", "", "resume"], false),
        (&["--allowedTools", "Bash", "resume", "--", "-c"], false),
        (&["--", "resume"], false),
        (&["--add-dir", "a", "--", "-c"], false),
        (&["--plugin-dir", "p", "--verbose"], false),
        (&["--add-dir", "a", "-", "resume"], false),
        (&["-p", "hi"], false),
        (&["--file", "a", "resume"], false),
        (&["--file", "a", "b", "-c"], true),
        (&["--system-prompt-snapshot", "-c"], false),
        (&["--autocompact", "resume"], false),
        (&["--environment", "-r", "--continue"], true),
        (&["--name", "Why?", "-c"], true),
        (&["--name", "x*", "-c"], true),
        // Options added from the 2.1.334 bundle (review A4): their value is
        // never a session choice.
        (&["--prefill", "-c"], false),
        (&["--agent-name", "resume"], false),
        (&["--prefill", "x", "-c"], true),
        (&["--channels", "a", "resume"], false),
        (&["--channels", "a", "--continue"], true),
        (&["--prefill-b64", "-c"], false),
        (&["--deep-link-cwd-b64", "-r"], false),
        (&["--prefill-b64", "x", "-c"], true),
        // An EMPTY inline value is a value: the `-c` after it is a choice
        // (cmd splits the `=` off and must still read it so).
        (&["--add-dir=", "-c"], true),
        (&["--add-dir", "--", "resume"], false),
        // Short-option clusters (review r15 A3): commander reads `-pc` as
        // `-p -c`, and the first value-taking letter takes the rest of the
        // cluster (`-rabc` is `--resume abc`), else the next token.
        (&["-pc", "resume"], true),
        (&["-cp", "resume"], true),
        (&["resume", "-pc"], true),
        (&["-pr", "abc", "resume"], true),
        (&["-rabc", "resume"], true),
        (&["-pc"], true),
        (&["-nc"], false),
        (&["-dc"], false),
        (&["-wc"], false),
        (&["-pn", "-c"], false),
        (&["-pnx", "-c"], true),
        (&["-p-", "-c"], false),
        (&["-xc"], false),
        (&["-PC"], false),
    ];

    /// A variadic option takes its FIRST value whatever it looks like
    /// (commander; review r15 A1), then continues while tokens are not
    /// option-looking. The Rust and bash scans follow that; the .cmd scan
    /// deliberately does not (see `CMD_VARIADIC_FIRST_VALUE_CASES`).
    const VARIADIC_FIRST_VALUE_CASES: &[(&[&str], bool)] = &[
        (&["--add-dir", "-c"], false),
        (&["--betas", "-r", "x"], false),
        (&["--add-dir", "--", "-c"], true),
    ];

    /// The same argvs as the .cmd scan reads them: it keeps the previous
    /// release's variadic handling (a variadic run ends at the first
    /// option-looking token, the first value included), because cmd splits
    /// `--add-dir= -c` into `--add-dir -c`, and taking the first value
    /// unconditionally there would pin a `--continue` that Claude Code then
    /// refuses. The cost is the previous release's: the first two leave a new
    /// session unpinned, the third pins a `--continue`.
    #[cfg(windows)]
    const CMD_VARIADIC_FIRST_VALUE_CASES: &[(&[&str], bool)] = &[
        (&["--add-dir", "-c"], true),
        (&["--betas", "-r", "x"], true),
        (&["--add-dir", "--", "-c"], false),
    ];

    #[test]
    fn the_rust_scan_matches_the_shared_table() {
        for (argv, want) in SCAN_CASES.iter().chain(VARIADIC_FIRST_VALUE_CASES) {
            assert_eq!(claude_argv_chooses_session(argv), *want, "{argv:?}");
        }
    }

    /// Run `script` (one shim's scan, extracted verbatim, plus a line printing
    /// its verdict) over every row of `cases` and compare what it prints with
    /// the table. A failure names the exit status and stderr, so a script
    /// that errored reads as an error, not as a bare 0-vs-1 mismatch.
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
        cases: &[&[(&[&str], bool)]],
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file_name);
        std::fs::write(&path, script).unwrap();
        for (argv, want) in cases.iter().copied().flatten() {
            let out = std::process::Command::new(program)
                .args(pre_args)
                .arg(&path)
                .args(argv.iter())
                .output()
                .unwrap_or_else(|e| panic!("{program} did not start: {e}"));
            let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let want = if *want { "1" } else { "0" };
            assert_eq!(
                got,
                want,
                "{program} scan of {argv:?} (status {:?}, stderr {:?})",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
        }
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
        assert_script_scan_matches(
            "bash",
            &[],
            "scan.sh",
            &script,
            &[SCAN_CASES, VARIADIC_FIRST_VALUE_CASES],
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_cmd_shim_scan_matches_the_shared_table() {
        const CMD: &str = include_str!("../resources/intercept/identity_shim.cmd");
        let start = CMD
            .find("set \"USER_CHOSE=0\"")
            .expect("cmd shim has the scan");
        // Anchor on the LABEL line: the text `:scan_args_done` first appears
        // in the loop's own `goto :scan_args_done`, and a slice ending there
        // would drop the loop body (review round 3, A1).
        const LABEL: &str = "\n:scan_args_done";
        let end = CMD
            .get(start..)
            .and_then(|rest| rest.find(LABEL))
            .expect("cmd scan loop closes")
            + start
            + LABEL.len();
        let body = CMD.get(start..end).expect("scan slice");
        // ARGS_END is cleared at the top of the shim, outside this slice; the
        // scan's bare read ends in ` %ARGS_END%` and must expand to nothing.
        let script = format!(
            "@echo off\r\nsetlocal EnableDelayedExpansion\r\nset \"ARGS_END=\"\r\n{}\r\necho !USER_CHOSE!\r\n",
            body.replace("\r\n", "\n").replace('\n', "\r\n")
        );
        assert_script_scan_matches(
            "cmd.exe",
            &["/d", "/c"],
            "scan.cmd",
            &script,
            &[SCAN_CASES, CMD_VARIADIC_FIRST_VALUE_CASES],
        );
    }

    /// The script shims carry their own copies of the two option lists. Every
    /// option the Rust scan skips must be skipped by both scripts too, or a
    /// script-shim pane is left unpinned where the runner predicts a pin
    /// (review round 5, A1).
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
        let mut want_value: Vec<String> =
            CLAUDE_VALUE_FLAGS.iter().map(|s| s.to_string()).collect();
        let mut want_variadic: Vec<String> = CLAUDE_VARIADIC_FLAGS
            .iter()
            .map(|s| s.to_string())
            .collect();
        want_value.sort();
        want_variadic.sort();
        for (got, want, which) in [
            (bash_list("--name"), &want_value, "bash value"),
            (bash_list("--add-dir"), &want_variadic, "bash variadic"),
            (cmd_list("VALUE_FLAGS"), &want_value, "cmd value"),
            (cmd_list("VARIADIC_FLAGS"), &want_variadic, "cmd variadic"),
        ] {
            let mut got = got;
            got.sort();
            assert_eq!(&got, want, "{which} list drifted from the Rust list");
        }
    }

    /// The script shims carry their own copies of the short-option letters
    /// the cluster walk reads (review r15 A3): bash in its two cluster `case`
    /// arms, cmd as the letters that continue its cluster walk.
    #[test]
    fn script_shims_carry_the_same_short_option_letters() {
        const BASH: &str = include_str!("../resources/intercept/identity_shim.bash");
        const CMD: &str = include_str!("../resources/intercept/identity_shim.cmd");
        let letters = |list: &[&str]| -> String {
            list.iter()
                .map(|s| s.strip_prefix('-').expect("a short option"))
                .collect()
        };
        for list in [CLAUDE_SHORT_FLAGS, CLAUDE_SHORT_VALUE_OPTIONS] {
            assert!(
                list.iter().all(|s| s.len() == 2),
                "{list:?}: one letter each"
            );
        }
        // bash: a boolean letter re-reads the rest, a value letter takes it.
        for want in [
            format!("-[{}]?*) pending=", letters(CLAUDE_SHORT_FLAGS)),
            format!("-[{}]?*) a=", letters(CLAUDE_SHORT_VALUE_OPTIONS)),
        ] {
            assert!(
                BASH.lines().any(|l| l.trim_start().starts_with(&want)),
                "identity_shim.bash lacks the cluster arm `{want}`"
            );
        }
        // cmd: exactly the boolean letters continue the cluster walk.
        let mut cont: Vec<String> = CMD
            .lines()
            .filter_map(|l| {
                l.trim()
                    .strip_prefix("if \"!CL!\"==\"")?
                    .strip_suffix("\" set \"CL_DONE=0\"")
                    .map(str::to_string)
            })
            .collect();
        cont.sort();
        let mut want: Vec<String> = letters(CLAUDE_SHORT_FLAGS)
            .chars()
            .map(String::from)
            .collect();
        want.sort();
        assert_eq!(cont, want, "identity_shim.cmd boolean cluster letters");
        // `r` is the value letter that chooses a session, and `n` the one
        // whose value is REQUIRED (it alone is in CLAUDE_VALUE_FLAGS), so a
        // last `n` takes the next token.
        assert!(CLAUDE_SHORT_VALUE_OPTIONS.contains(&"-r"));
        let required: Vec<&str> = CLAUDE_SHORT_VALUE_OPTIONS
            .iter()
            .copied()
            .filter(|s| CLAUDE_VALUE_FLAGS.contains(s))
            .collect();
        assert_eq!(required, ["-n"]);
        for line in [
            "if \"!CL!\"==\"r\" set \"USER_CHOSE=1\"",
            "if \"!CL_REST!\"==\"n\" set \"SKIP_VALUES=1\"",
        ] {
            assert!(
                CMD.lines().any(|l| l.trim() == line),
                "identity_shim.cmd lacks `{line}`"
            );
        }
    }
}
