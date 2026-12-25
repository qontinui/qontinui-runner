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
/// Options with an OPTIONAL value (`-w [name]`, `-d [filter]`, …) are
/// deliberately not modelled: commander gives them only tokens that are NOT
/// options (longer than `-` and starting with it), and every session choice is
/// an option, so they can never hide one
/// (`every_session_choice_token_is_option_shaped` pins that). A VARIADIC
/// option (`--add-dir <dirs...>`, [`CLAUDE_VARIADIC_FLAGS`]) is a required one
/// first: commander takes its FIRST value whatever it looks like, so in
/// `--add-dir -c` the `-c` is a directory, and the scan skips it. A choice read
/// out of a short-option cluster counts (`-pc` is `-p -c`); see
/// [`claude_argv_scanned_tokens`] for the walk. The `.cmd` script shim reads
/// a choice out of a cluster (`-pc`, `-rabc`, and a dash re-read as a long
/// option, `-p-resume`, `-c-resume`), ends the options at a boolean cluster
/// that ends in a dash, and skips the word a variadic option, a cluster's
/// re-read `-n` or a re-read value flag takes; any other cluster is taken
/// only as possibly taking the next word (`CMD_GRAMMAR_RESIDUAL_CASES` pins
/// the known rows where it differs).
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
    claude_argv_scanned_tokens(args).into_iter().any(|a| {
        let t = a.to_ascii_lowercase();
        CLAUDE_SESSION_CHOICE_FLAGS.contains(&t.as_str())
            || CLAUDE_SESSION_CHOICE_INLINE_PREFIXES
                .iter()
                .any(|p| t.starts_with(p))
    })
}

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
    // 2.1.334: "Deprecated alias for --cloud" (a hidden root option).
    "--remote",
];

/// The inline `--flag=value` spellings of the value-taking session choices:
/// a lower-cased token that starts with one of these chooses a session.
pub const CLAUDE_SESSION_CHOICE_INLINE_PREFIXES: &[&str] = &[
    "--session-id=",
    "--resume=",
    "--from-pr=",
    "--teleport=",
    "--cloud=",
    "--remote=",
];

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
    claude_argv_scanned_options(args)
        .into_iter()
        .map(|(token, _)| token)
        .collect()
}

/// [`claude_argv_scanned_tokens`], each token paired with the value Claude
/// Code gives it: the NEXT argv entry for a [`CLAUDE_VALUE_FLAGS`] member
/// (whatever it looks like, `--` included; `None` when the argv ends first),
/// the rest of the cluster for a value-taking short letter, and `None`
/// otherwise (a variadic option's values are skipped, not returned). The
/// identity shim's `keeps_policy_delivered_sha` (`bin/qontinui_shim.rs`) reads
/// the `--append-system-prompt-file` value from this, so
/// `--name --append-system-prompt-file <f>` is a session NAMED
/// `--append-system-prompt-file` that reads no file, and in
/// `--name -- --append-system-prompt-file <f>` the `--` is the name and the
/// file IS read.
pub fn claude_argv_scanned_options<S: AsRef<str>>(args: &[S]) -> Vec<(String, Option<String>)> {
    scan_claude_argv(args).0
}

/// The index of the argv entry at which Claude Code's options END: the
/// terminator commander reads, a bare `--` that is no option's value or a
/// short cluster that re-reads one (`-p-`), or `args.len()` when there is
/// none. Everything from that entry on is positional, so the identity shim
/// inserts its own flags BEFORE it (`identity_argv` in `bin/qontinui_shim.rs`;
/// the bash twin reads the same walk). The FIRST literal `--` is the wrong
/// place when it is a value: in `--name -- --append-system-prompt-file <f>`
/// the `--` is the session's name, and flags inserted there would hand
/// `--name` our `--settings` and push the file past the real terminator.
pub fn claude_argv_options_end<S: AsRef<str>>(args: &[S]) -> usize {
    scan_claude_argv(args).1
}

/// [`claude_argv_scanned_options`] and [`claude_argv_options_end`] in one
/// walk.
fn scan_claude_argv<S: AsRef<str>>(args: &[S]) -> (Vec<(String, Option<String>)>, usize) {
    let mut scanned = Vec::new();
    let mut tokens = args.iter().map(AsRef::as_ref).enumerate().peekable();
    // The rest of a short-option cluster, re-read as a token of its own.
    let mut pending: Option<String> = None;
    // The argv entry being read (a cluster's re-read rest is still its own).
    let mut current = 0;
    loop {
        let a = match pending.take() {
            Some(rest) => rest,
            None => match tokens.next() {
                Some((i, t)) => {
                    current = i;
                    t.to_string()
                }
                None => return (scanned, args.len()),
            },
        };
        // `--` ends the options, so nothing after it is scanned. A `--` that
        // is an option's VALUE (`--name -- -c`, `--add-dir -- -c`) never
        // reaches here: it is consumed below, as commander consumes it, and
        // the scan goes on.
        if a == "--" {
            return (scanned, current);
        }
        // An option's value is never itself an option. Inline `--flag=value`
        // carries its value in the same token, so only the bare spelling
        // consumes what follows.
        if CLAUDE_VALUE_FLAGS.contains(&a.as_str()) {
            let value = tokens.next().map(|(_, v)| v.to_string());
            scanned.push((a, value));
        } else if CLAUDE_VARIADIC_FLAGS.contains(&a.as_str()) {
            scanned.push((a, None));
            // A variadic option is a required one first: its FIRST value is
            // taken unconditionally (`--betas -h` is a beta named `-h`,
            // `--add-dir -- -h` a directory named `--`). It then takes every
            // following token that is not option-looking (longer than `-`
            // and starting with it), so a `resume` or a lone `-` in that run
            // is a value. A `--` is option-looking, so it ends the run and is
            // then read as the terminator.
            tokens.next();
            while tokens
                .next_if(|(_, v)| !(v.len() > 1 && v.starts_with('-')))
                .is_some()
            {}
        } else if let Some((short, rest)) = short_option_cluster(&a) {
            if CLAUDE_SHORT_FLAGS.contains(&short) {
                // A boolean letter: commander re-reads the rest as a token.
                scanned.push((short.to_string(), None));
                pending = Some(format!("-{rest}"));
            } else {
                // A value-taking letter: the rest of the cluster is its value.
                scanned.push((short.to_string(), Some(rest.to_string())));
            }
        } else {
            scanned.push((a, None));
        }
    }
}

/// What a launch template beside a pinned session keeps of a short-option
/// cluster that chooses a session. `None` when `a` is not a cluster.
///
/// A cluster is kept, minus its choice letters, ONLY when everything else in
/// it is a BOOLEAN root short option (`-p`, `-v`): `-pc` keeps `-p`, `-vpc`
/// keeps `-vp`, `-pr <id>` keeps `-p`, `-prabc` keeps `-p`. Anything else
/// in the cluster (a value-taking letter other than the choice, a letter
/// that is no root short option, a second dash) drops it WHOLE, because a
/// remainder such as `-permission-mode=x` out of `-c-permission-mode=x`
/// would reach the spawn as `--permission-mode=x` past every check the
/// template's own flags go through (review 17 A1), and `-p-resume` would
/// still choose a session (A3). `-r` takes the rest of the cluster as its
/// value, or, at the end of the cluster, the template's next token, so
/// `drops_values` says the unit's following values were `-r`'s and go with
/// it (A2). A cluster dropped whole gives the next token away only when
/// commander would: its first value-taking letter ends the cluster (`-cn x`,
/// not `-cnfoo x`, where `-n` takes the in-cluster `foo`), or a second dash
/// re-reads a long option with no inline `=value` (`-c-resume x`, not
/// `-c-name=foo x`); a letter that is no root short option keeps the old
/// answer, since Claude Code refuses that cluster (review 20 A6).
pub fn short_cluster_without_session_choice(a: &str) -> Option<ClusterRemainder> {
    short_option_cluster(a)?;
    let whole = |drops_values| ClusterRemainder {
        kept: None,
        drops_values,
    };
    let mut kept = String::new();
    let mut letters = a.strip_prefix('-')?.chars();
    while let Some(ch) = letters.next() {
        let short = format!("-{ch}");
        let chooses = CLAUDE_SESSION_CHOICE_FLAGS.contains(&short.as_str());
        if CLAUDE_SHORT_FLAGS.contains(&short.as_str()) {
            if !chooses {
                kept.push(ch);
            }
            continue;
        }
        if chooses && CLAUDE_SHORT_VALUE_OPTIONS.contains(&short.as_str()) {
            // `-r`: the rest of the cluster is its value; with none, it took
            // the template's next token.
            let drops_values = letters.as_str().is_empty();
            return Some(ClusterRemainder {
                kept: (!kept.is_empty()).then(|| format!("-{kept}")),
                drops_values,
            });
        }
        if CLAUDE_SHORT_VALUE_OPTIONS.contains(&short.as_str()) {
            // `-n` (or `-d`, `-w`) takes the rest of the cluster as its
            // value; with none, the template's next token.
            return Some(whole(letters.as_str().is_empty()));
        }
        if ch == '-' {
            // The rest is re-read as a long option, `--<rest>`: an inline
            // `=value` keeps the next token out of it.
            return Some(whole(!letters.as_str().contains('=')));
        }
        return Some(whole(true));
    }
    Some(ClusterRemainder {
        kept: (!kept.is_empty()).then(|| format!("-{kept}")),
        drops_values: false,
    })
}

/// See [`short_cluster_without_session_choice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterRemainder {
    /// The boolean letters kept (`-p`), or `None`: drop the unit whole.
    pub kept: Option<String>,
    /// The unit's following values belonged to the dropped choice.
    pub drops_values: bool,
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
/// identity_shim.bash` / `.cmd`) carry the same list; a test pins them.
/// Case-sensitive, as the CLI is. A flag missing from this list only costs
/// the old behaviour for its value (it is scanned as a token, so a value
/// spelled like a session choice leaves the pane unpinned, and one spelled
/// `-h` / `-v` reads as an info call that the identity shim passes through
/// unpinned), so the list carries every required-value (`<value>`) root
/// option of the installed bundle (2.1.334, read from its root option chain
/// 2026-12-06), hidden ones included, EXCEPT `--session-id <uuid>`: that
/// option is the session choice itself, so the scan reads it as a choice
/// instead of skipping it as a valued option. An option with an OPTIONAL value
/// never takes an option-shaped token, so it needs no listing; a variadic one
/// is in [`CLAUDE_VARIADIC_FLAGS`].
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
            &["--from-pr", "12"],
            &["--from-pr"],
            &["--from-pr=12"],
            &["--teleport"],
            &["--teleport=s"],
            &["--cloud", "x"],
            &["--cloud=x"],
            &["--remote", "x"],
            &["--remote=x"],
            &["--model", "opus", "-c"],
            &["--add-dir", "a", "b", "--continue"],
            &["--name", "--", "-c"],
            &["-w", "-c"],
            // A choice read out of a short-option cluster, and a `--` that is
            // a variadic option's first VALUE (commander; review r15).
            &["-pc"],
            &["-rabc"],
            &["--add-dir", "--", "-c"],
        ] {
            assert!(
                claude_argv_chooses_session(argv),
                "{argv:?} chooses a session"
            );
        }
    }

    #[test]
    fn a_cluster_loses_only_its_session_choice_letters() {
        let r = |kept: Option<&str>, drops_values| {
            Some(ClusterRemainder {
                kept: kept.map(str::to_string),
                drops_values,
            })
        };
        for (token, want) in [
            ("-pc", r(Some("-p"), false)),
            ("-cp", r(Some("-p"), false)),
            ("-vpc", r(Some("-vp"), false)),
            ("-prabc", r(Some("-p"), false)),
            ("-pr", r(Some("-p"), true)),
            ("-cc", r(None, false)),
            ("-rabc", r(None, false)),
            // Anything but boolean letters drops the cluster whole (review
            // 17 A1, A3): no remainder may reach the spawn unchecked.
            // It gives the next token away only when commander does (review
            // 20 A6): `-n` takes the in-cluster `foo` of `-cnfoo`, an inline
            // `=` keeps `-c-name=foo` to itself.
            ("-pcnx", r(None, false)),
            ("-pxc", r(None, true)),
            ("-c-permission-mode=bypassPermissions", r(None, false)),
            ("-c-dangerously-skip-permissions", r(None, true)),
            ("-pc-plugin-dir=d", r(None, false)),
            ("-cnfoo", r(None, false)),
            ("-c-name=foo", r(None, false)),
            ("-cn", r(None, true)),
            ("-cw", r(None, true)),
            ("-p-resume", r(None, true)),
            ("-c-resume", r(None, true)),
            ("-c", None),
            ("--continue", None),
            ("hi", None),
        ] {
            assert_eq!(short_cluster_without_session_choice(token), want, "{token}");
        }
        // Whatever is kept is boolean letters only, and chooses no session.
        for token in ["-pc", "-vpc", "-prabc", "-pr"] {
            let kept = short_cluster_without_session_choice(token)
                .and_then(|r| r.kept)
                .unwrap();
            assert!(
                kept.chars().skip(1).all(|c| "pv".contains(c)),
                "{token} -> {kept}"
            );
            assert!(
                !claude_argv_chooses_session(&[kept.as_str()]),
                "{token} -> {kept}"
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
            // A variadic option's FIRST value is taken whatever it looks like
            // (commander; review r15 A1): a directory or a beta named `-c`.
            &["--add-dir", "-c"],
            &["--betas", "-r", "x"],
            // A value letter in a cluster takes the rest, and `-n` the next
            // token; a re-read `-` after `-p` is the terminator.
            &["-nc"],
            &["-pn", "-c"],
            &["-p-", "-c"],
        ] {
            assert!(
                !claude_argv_chooses_session(argv),
                "{argv:?} chooses no session"
            );
        }
    }

    /// Every session choice is option-shaped (longer than `-` and starting
    /// with it, commander's option test). That is what makes optional-value
    /// options harmless to the scans: commander gives them only NON-option
    /// tokens, so none can swallow a choice, a [`CLAUDE_VALUE_FLAGS`] member or
    /// a `--`, and no scan models them. (A variadic option's FIRST value is
    /// taken whatever it looks like, so the Rust and bash scans model those,
    /// [`CLAUDE_VARIADIC_FLAGS`].) A bare-word choice (a future `resume`
    /// subcommand, say) turns this red, and then optional-value modelling has
    /// to come in, in all three scans.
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
        (&["--remote", "x"], true),
        (&["--remote=x"], true),
        // Guard rows: an optional-value option never swallows an
        // option-shaped token, so no scan models one.
        (&["-w", "-c"], true),
        (&["-w", "--", "-c"], false),
        (&["-w"], false),
        (&["--name", "--from-pr"], false),
        // A cluster ending in a dash (review 36 A7): a `c` or `r` before its
        // first value letter chooses; a value letter takes the rest.
        (&["-c-"], true),
        (&["-r-"], true),
        (&["-pr-", "x"], true),
        (&["-nc-"], false),
        (&["-pv-"], false),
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
        // Options added from the 2.1.334 bundle (review A4): their value is
        // never a session choice.
        (&["--prefill", "-c"], false),
        (&["--agent-name", "--resume"], false),
        (&["--prefill", "x", "-c"], true),
        (&["--channels", "a", "resume"], false),
        (&["--channels", "a", "--continue"], true),
        (&["--prefill-b64", "-c"], false),
        (&["--deep-link-cwd-b64", "-r"], false),
        (&["--prefill-b64", "x", "-c"], true),
        // An EMPTY inline value is a value: the `-c` after it is a choice.
        (&["--add-dir=", "-c"], true),
        (&["--add-dir", "--", "resume"], false),
        // Clusters every scan reads alike: a value letter takes the rest, an
        // unknown first letter is one unknown token, and the scans read
        // choices lower-case only (`-PC` is no cluster and no choice).
        (&["-nc"], false),
        (&["-dc"], false),
        (&["-wc"], false),
        (&["-pnx", "-c"], true),
        (&["-xc"], false),
        (&["-PC"], false),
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

    /// Commander's grammar beyond whole tokens (review r15 A1, A3), which the
    /// Rust and bash scans model: a short-option cluster is read letter by
    /// letter (`-pc` is `-p -c`; the first letter that takes a value takes the
    /// rest of the cluster, `-rabc` is `--resume abc`,
    /// or a lone re-read `-n` the next token), and a variadic option takes its
    /// FIRST value whatever it looks like. The .cmd scan reads the letters of
    /// a cluster, a dash after the boolean letters as a long option re-read
    /// (`-p-resume` is `--resume`; review 37 A4, review 38 A1, review 39 A1),
    /// and the NEXT word a variadic option, a re-read `-n` or a re-read value
    /// flag takes (review 39 A2); the known rows where it differs are
    /// [`CMD_GRAMMAR_RESIDUAL_CASES`].
    const GRAMMAR_CASES: &[(&[&str], bool)] = &[
        (&["-pc", "resume"], true),
        (&["-cp", "resume"], true),
        (&["resume", "-pc"], true),
        (&["-pr", "abc", "resume"], true),
        (&["-rabc", "resume"], true),
        (&["-pc"], true),
        (&["-vc"], true),
        (&["-cx"], true),
        (&["-vr", "x"], true),
        (&["-pxc"], false),
        (&["-p-c"], false),
        (&["-p-resume"], true),
        (&["-p-continue"], true),
        (&["-p-resume=abc"], true),
        (&["-v-session-id=abc"], true),
        (&["-pv-from-pr"], true),
        (&["-p--resume"], false),
        (&["-p-name", "-c"], false),
        (&["-n-"], false),
        (&["-pn", "-c"], false),
        (&["-pn", "-c-"], false),
        (&["-p-", "-c"], false),
        (&["--add-dir", "-c"], false),
        (&["--betas", "-r", "x"], false),
        (&["--add-dir", "--", "-c"], true),
        // Review 39 A2: a `--` a value takes ends nothing, after a cluster's
        // re-read `-n` or a re-read value flag or variadic option too.
        (&["-pn", "--", "-c"], true),
        (&["-cpn", "-c"], true),
        (&["-p-name", "--", "-c"], true),
        (&["-p-model", "--", "--resume", "x"], true),
        (&["-p-add-dir", "--", "-c"], true),
        // Review 39 A1: the re-read starts past the whole boolean run.
        (&["-c-resume"], true),
        (&["-pc-resume=abc"], true),
        // A `!` in a cluster: `--res!ume` is no option Claude Code knows.
        (&["-p-res!ume"], false),
        // Review 40 A1: a `!` after the `n` makes it take the rest of the
        // cluster, so the next word is free.
        (&["-n!x!", "-c"], true),
        (&["-pn!", "-c"], true),
        // Review 40 A4: only boolean letters before the last dash re-read
        // the terminator.
        (&["-C-", "-c"], true),
        (&["-p--", "-c"], true),
        (&["-p-c-", "-c"], true),
    ];

    /// The rows of [`GRAMMAR_CASES`] the .cmd scan reads the other way, each
    /// with its .cmd verdict; every other row it reads as the table does.
    /// Since review 39 (A2) the .cmd scan gives a variadic option, a
    /// cluster's re-read `-n` and a re-read value flag the next word as
    /// their value, and ends the options at a boolean cluster ending in a
    /// dash, which closed every row once listed here (`-pn -c`, `-p- -c`,
    /// `--add-dir -c`, `--betas -r x`, and the harmful `--add-dir -- -c`,
    /// where cmd pinned beside a real choice). What is left is a `!` in a
    /// cluster, which the cluster walk's FOR /F copies (TC, TQ) expand
    /// again. Only the choice letter and the dash re-read are read from
    /// those copies, so the re-read changes TC and TLONG only for a token
    /// Claude Code refuses, here as a false choice (cmd 1), which only
    /// leaves the pane unpinned. The two cluster rules, a last dash and a
    /// last `n`, read the token itself (review 40 A1); a re-read value flag
    /// reads TLONG, as the choice flags do, so a `!` changes it only in a
    /// name Claude Code refuses.
    #[cfg(windows)]
    const CMD_GRAMMAR_RESIDUAL_CASES: &[(&[&str], bool)] = &[(&["-p-res!ume"], true)];

    #[test]
    fn the_rust_scan_matches_the_shared_table() {
        let wrong: Vec<_> = SCAN_CASES
            .iter()
            .chain(GRAMMAR_CASES)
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
            let mut cmd = std::process::Command::new(program);
            cmd.args(pre_args)
                .arg(&path)
                .args(argv.iter())
                .current_dir(dir.path())
                .env("TEMP", tmp.path())
                .env("TMP", tmp.path());
            own_console(&mut cmd);
            let out = cmd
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

    /// A spawned script gets its own hidden console on Windows
    /// (CREATE_NO_WINDOW): the .cmd scan switches the console code page while
    /// it captures, and parallel tests sharing one console would switch it
    /// under each other.
    fn own_console(cmd: &mut std::process::Command) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        #[cfg(not(windows))]
        let _ = cmd;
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
        assert_script_scan_matches("bash", &[], "scan.sh", &script, GRAMMAR_CASES);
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
        // The scan CALLs its capture subroutine, which sits at the end of the
        // template: carry it over, behind an exit so it runs only when called.
        let capture = CMD
            .find("\n:scan_argv_capture")
            .and_then(|at| CMD.get(at..))
            .expect("cmd shim has the capture subroutine");
        let crlf = |s: &str| s.replace("\r\n", "\n").replace('\n', "\r\n");
        format!(
            "@echo off\r\nsetlocal EnableDelayedExpansion\r\n{}\r\necho {echo_vars}\r\nexit /b 0\r\n{}",
            crlf(body),
            crlf(capture)
        )
    }

    #[cfg(windows)]
    #[test]
    fn the_cmd_shim_scan_matches_the_shared_table() {
        let script = cmd_scan_script("!USER_CHOSE!");
        assert_script_scan_matches("cmd.exe", &["/d", "/c"], "scan.cmd", &script, SCAN_CASES);
    }

    /// The .cmd scan's known divergences stay exactly as pinned: each row
    /// gives the pinned verdict under cmd, and the Rust scan still disagrees
    /// with it (else the row has stopped being a residual and belongs in
    /// [`SCAN_CASES`]). Every [`GRAMMAR_CASES`] row that is not a residual
    /// gives the table's verdict under cmd.
    #[cfg(windows)]
    #[test]
    fn the_cmd_shim_scan_residual_is_pinned() {
        let residual: Vec<&[&str]> = CMD_GRAMMAR_RESIDUAL_CASES
            .iter()
            .map(|(argv, _)| *argv)
            .collect();
        for argv in &residual {
            assert!(
                GRAMMAR_CASES.iter().any(|(g, _)| g == argv),
                "{argv:?}: a cmd grammar residual row that is not in GRAMMAR_CASES"
            );
        }
        let cmd_agrees: Vec<(&[&str], bool)> = GRAMMAR_CASES
            .iter()
            .filter(|(argv, _)| !residual.contains(argv))
            .copied()
            .collect();
        for (argv, cmd_verdict) in CMD_SPLIT_RESIDUAL_CASES
            .iter()
            .chain(CMD_GRAMMAR_RESIDUAL_CASES)
        {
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
        assert_script_scan_matches(
            "cmd.exe",
            &["/d", "/c"],
            "scan.cmd",
            &script,
            CMD_GRAMMAR_RESIDUAL_CASES,
        );
        assert_script_scan_matches("cmd.exe", &["/d", "/c"], "scan.cmd", &script, &cmd_agrees);
    }

    /// A failed .cmd capture leaves the scan flags failed OPEN (session
    /// treated as chosen, no pin), and the operator check then refuses the
    /// run (`QSHIM_OPS=2`: arguments it could not read are not dispatched,
    /// review 19 A4). It never writes to or removes a dir it did not create:
    /// when every `md` loses the race to a peer (simulated by letting `md`
    /// create the dir and then reporting failure, as a peer's earlier md
    /// would), and when neither TEMP, TMP nor the shim dir is an existing dir
    /// (no parent chain is created for them). A base whose 20 md's all fail
    /// hands over to the next one (review 20 A4), and a base equal to one
    /// already tried is not tried again. With TEMP and TMP missing, the
    /// shim's own dir takes the capture.
    #[cfg(windows)]
    #[test]
    fn the_cmd_shim_capture_failure_refuses_without_touching_a_peers_dir() {
        const MD: &str = "md \"%ARGV_TRY%\" 2>nul || goto :scan_argv_dir";
        let script = cmd_scan_script("!USER_CHOSE! !QSHIM_OPS!");
        assert_eq!(script.matches(MD).count(), 1, "the capture's md line");
        let run_in = |script: &str,
                      temp: &std::path::Path,
                      tmp: &std::path::Path,
                      shim_dir: Option<&std::path::Path>| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("scan.cmd");
            std::fs::write(&path, script).unwrap();
            let mut cmd = std::process::Command::new("cmd.exe");
            cmd.args(["/d", "/c"])
                .arg(&path)
                .args(["-p", "hi"])
                .env("TEMP", temp)
                .env("TMP", tmp)
                .env_remove("SHIM_DIR");
            if let Some(d) = shim_dir {
                cmd.env("SHIM_DIR", d);
            }
            own_console(&mut cmd);
            let out = cmd.output().expect("cmd.exe starts");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let run = |script: &str, temp: &std::path::Path, tmp: &std::path::Path| {
            run_in(script, temp, tmp, None)
        };

        // Every md "loses": the dir exists (a peer's) but md reports failure.
        let peers = tempfile::tempdir().unwrap();
        let raced = script.replace(
            MD,
            "md \"%ARGV_TRY%\" 2>nul & cmd /d /c exit 1 || goto :scan_argv_dir",
        );
        let peers_tmp = tempfile::tempdir().unwrap();
        let assert_peers_untouched = |base: &std::path::Path| {
            let dirs: Vec<_> = std::fs::read_dir(base)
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
        };
        // TEMP and TMP the same dir: tried once.
        assert_eq!(run(&raced, peers.path(), peers.path()), "1 2");
        assert_peers_untouched(peers.path());
        for d in std::fs::read_dir(peers.path()).unwrap() {
            std::fs::remove_dir(d.unwrap().path()).unwrap();
        }
        // Two dirs: TEMP's 20 failures hand over to TMP.
        assert_eq!(run(&raced, peers.path(), peers_tmp.path()), "1 2");
        assert_peers_untouched(peers.path());
        assert_peers_untouched(peers_tmp.path());

        // Neither TEMP nor TMP exists: fail open, and create no parents.
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        assert_eq!(
            run(&script, &missing.join("temp"), &missing.join("tmp")),
            "1 2"
        );
        assert_eq!(
            run_in(
                &script,
                &missing.join("temp"),
                &missing.join("tmp"),
                Some(&missing.join("shim"))
            ),
            "1 2"
        );
        assert!(!missing.exists(), "md created a parent chain");

        // TEMP missing, TMP usable: the capture works through TMP and cleans up.
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(run(&script, &missing, tmp.path()), "0 0");
        assert!(std::fs::read_dir(tmp.path()).unwrap().next().is_none());

        // TEMP and TMP missing, the shim dir usable: it takes the capture.
        let shim = tempfile::tempdir().unwrap();
        assert_eq!(
            run_in(&script, &missing, &missing, Some(shim.path())),
            "0 0"
        );
        assert!(std::fs::read_dir(shim.path()).unwrap().next().is_none());
    }

    /// The .cmd scan's policy-delivery flags: the delivered file passed to
    /// `--append-system-prompt-file` in EITHER spelling keeps the marker, any
    /// other file does not, and a replacement prompt in either spelling is
    /// seen. With `=` no longer split by cmd, the inline spelling needs its
    /// own check (`.bash` does the same with `${a#--append-system-prompt-file=}`).
    /// A delivered path holding `=` never matches (review 31 A2): the sha is
    /// dropped, the safe direction, a pinned residual.
    #[cfg(windows)]
    #[test]
    fn the_cmd_shim_scan_keeps_the_policy_sha_only_for_the_delivered_file() {
        const FILE: &str = r"C:\policy\delivered.md";
        let inline = format!("--append-system-prompt-file={FILE}");
        let mixed_case = format!("--Append-system-prompt-file={FILE}");
        let fe66 = format!("--append-system-prompt-file\u{fe66}{FILE}");
        let backslash_quote = format!("a\" --append-system-prompt-file {FILE} \"b");
        let cases: &[(&[&str], &str)] = &[
            (&["--append-system-prompt-file", FILE], "1 0 0"),
            (&[inline.as_str()], "1 0 0"),
            (&["--append-system-prompt-file", "other.md"], "0 0 0"),
            (&["--append-system-prompt-file=other.md"], "0 0 0"),
            // Review 30 A1: exact, case aside; a lookalike path keeps no sha.
            (
                &["--append-system-prompt-file", r"C:\POLICY\Delivered.MD"],
                "1 0 0",
            ),
            (
                &[
                    "--append-system-prompt-file",
                    "C:\\policy\\deliv\u{feff}ered.md",
                ],
                "0 0 0",
            ),
            (
                &["--append-system-prompt-file=C:\\policy\\deliv\u{ad}ered.md"],
                "0 0 0",
            ),
            // Review 31 A1: the flag is matched exactly, and not past `--`.
            (&["\u{feff}--append-system-prompt-file", FILE], "0 0 0"),
            (&["\u{2060}--append-system-prompt-file", FILE], "0 0 0"),
            (&["--append-system-prompt\u{ad}-file", FILE], "0 0 0"),
            (&["--", "--append-system-prompt-file", FILE], "0 0 0"),
            // Review 32 A3: past `--`, as a value flag's value, in another
            // case, or with a lookalike `=`, the flag is not read.
            (&["--", inline.as_str()], "0 0 0"),
            (&["--name", "--append-system-prompt-file", FILE], "0 0 0"),
            (&["-n", inline.as_str()], "0 0 0"),
            // Review 34 finding 4: a `--` that is `--name`'s value ends
            // nothing, so the flag after it is read (the exe and bash shims
            // carry the same two argvs, and the one above).
            (
                &["--name", "--", "--append-system-prompt-file", FILE],
                "1 0 0",
            ),
            (&["-n", "--", inline.as_str()], "1 0 0"),
            // Review 35 A8: a short cluster's value letter or a variadic
            // option's first value takes the flag, so no file is read. The
            // walk models neither, so a flag right after any cluster or
            // variadic option is not counted. After `-pd` Claude Code does
            // read the file (`-d` takes an optional value, never an
            // option-looking one), and the exe and bash shims keep the
            // marker: cmd drops it, the safe direction (review 36). After
            // `-pv` it reads none (`-v` prints the version and exits).
            (&["-pn", "--append-system-prompt-file", FILE, "hi"], "0 0 0"),
            (&["--add-dir", "--append-system-prompt-file", FILE], "0 0 0"),
            (
                &["--betas", "--append-system-prompt-file", FILE, "hi"],
                "0 0 0",
            ),
            (&["-pv", "--append-system-prompt-file", FILE], "0 0 0"),
            (&["-pd", "--append-system-prompt-file", FILE], "0 0 0"),
            (
                &["--add-dir", "d1", "--append-system-prompt-file", FILE],
                "1 0 0",
            ),
            (
                &["--name", "-pn", "--append-system-prompt-file", FILE],
                "1 0 0",
            ),
            // A cluster ending in a dash may end the options (`-p-`), or
            // give its value letter `-` (`-n-`): dropped either way.
            (&["-p-", "--append-system-prompt-file", FILE], "0 0 0"),
            (&["-n-", "--append-system-prompt-file", FILE], "0 0 0"),
            // Review 36 A1: a backslash before a quote. The CRT reads this
            // argv as ONE prompt argument (`\"` a literal quote), where the
            // walk reads three words and the flag among them.
            (&[backslash_quote.as_str()], "0 0 0"),
            (
                &["--model", "--", "--", "--append-system-prompt-file", FILE],
                "0 0 0",
            ),
            // Review 35 A7: the option is not variadic, so its LAST value is
            // the one read.
            (
                &[
                    "--append-system-prompt-file",
                    FILE,
                    "--append-system-prompt-file",
                    "./eval.md",
                ],
                "0 0 0",
            ),
            (
                &[
                    "--append-system-prompt-file",
                    "./eval.md",
                    "--append-system-prompt-file",
                    FILE,
                ],
                "1 0 0",
            ),
            (
                &[inline.as_str(), "--append-system-prompt-file=./eval.md"],
                "0 0 0",
            ),
            (
                &[
                    "--append-system-prompt-file",
                    FILE,
                    "--append-system-prompt-file",
                ],
                "0 0 0",
            ),
            (
                &[
                    "--append-system-prompt-file",
                    FILE,
                    "--name",
                    "--append-system-prompt-file",
                    "./eval.md",
                ],
                "1 0 0",
            ),
            // Replacement prompts are read ahead of the terminator only, as
            // the exe and bash shims read them: past a `--` that ends the
            // options the word is prompt text, past one that is a value it
            // is an option.
            (
                &["--append-system-prompt-file", FILE, "--", "--system-prompt"],
                "1 0 0",
            ),
            (
                &[
                    "--name",
                    "--",
                    "--system-prompt",
                    "x",
                    "--append-system-prompt-file",
                    FILE,
                ],
                "1 1 0",
            ),
            (&["--APPEND-SYSTEM-PROMPT-FILE", FILE], "0 0 0"),
            (&[mixed_case.as_str()], "0 0 0"),
            (&[fe66.as_str()], "0 0 0"),
            (&["--name", "x"], "0 0 0"),
            (&["--system-prompt=x"], "0 1 0"),
            (&["--system-prompt", "x"], "0 1 0"),
            (&["--system-prompt-file=x"], "0 1 0"),
            (&["--system-prompt-file", "x"], "0 1 0"),
            // Review 38 A2: a cluster's dash re-read is a long option, and a
            // replacement prompt there withholds the sha as the exe and bash
            // shims withhold it (KEEP_POLICY_SHA may read 1 here: the
            // dispatch drops it for REPLACEMENT_PROMPT, as in the `--name --`
            // row above). Any re-read drops the sha where it stands
            // (the safe direction for `-p-append-system-prompt-file x`); a
            // later delivered flag counts again unless a cluster took it.
            (
                &["-p-system-prompt", "x", "--append-system-prompt-file", FILE],
                "1 1 0",
            ),
            (&["-v-system-prompt-file=x", inline.as_str()], "0 1 0"),
            (
                &[
                    "--append-system-prompt-file",
                    FILE,
                    "-p-append-system-prompt-file",
                    "./eval.md",
                ],
                "0 0 0",
            ),
            (&["-p-resume", inline.as_str()], "0 0 0"),
            // Review 40 A1: `-n!` takes `!` as its value, so the `--` ends
            // the options and the flag after it is prompt text.
            (&["-n!", "--", "--append-system-prompt-file", FILE], "0 0 0"),
            (
                &["-cpn!!", "--", "--append-system-prompt-file", FILE],
                "0 0 0",
            ),
            // Review 39 A1: the re-read starts past the whole boolean run, a
            // `c` included.
            (
                &[
                    "--append-system-prompt-file",
                    FILE,
                    "-c-append-system-prompt-file=./eval.md",
                ],
                "0 0 0",
            ),
            (
                &["--append-system-prompt-file", FILE, "-pc-system-prompt=x"],
                "0 1 0",
            ),
            (
                &["-c-system-prompt", "x", "--append-system-prompt-file", FILE],
                "1 1 0",
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.cmd");
        // Every row echoes the capture's own verdict too (review 34 finding
        // 7): a refused capture keeps no sha and would pass a "0 0" row
        // while testing nothing; one can even echo `1 0 6`.
        std::fs::write(
            &path,
            cmd_scan_script("!KEEP_POLICY_SHA! !REPLACEMENT_PROMPT! !QSHIM_OPS!"),
        )
        .unwrap();
        let mut wrong = Vec::new();
        for (argv, want) in cases {
            let mut cmd = std::process::Command::new("cmd.exe");
            cmd.args(["/d", "/c"])
                .arg(&path)
                .args(argv.iter())
                .env("QONTINUI_POLICY_DELIVERED_FILE", FILE);
            own_console(&mut cmd);
            let out = cmd.output().expect("cmd.exe starts");
            let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if got != *want {
                wrong.push(format!(
                    "{argv:?}: want {want:?} (KEEP_POLICY_SHA REPLACEMENT_PROMPT QSHIM_OPS), got {got:?}, stderr {:?}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
        }
        // Review 35 A1: the dispatch puts the hook, the MCP config and the
        // pin BEFORE the arguments (QSHIM_BARE=1) when a `--` ends the
        // options, or a cluster of boolean letters ending in a dash does; a
        // `--` that is an option's value ends nothing, so they are appended
        // after it, and so is a cluster whose value letter takes the dash
        // (`-n-`, `-r-`), where a --settings of the user's own still wins
        // (review 36).
        let bare_path = dir.path().join("policy_bare.cmd");
        std::fs::write(&bare_path, cmd_scan_script("!QSHIM_BARE! !QSHIM_OPS!")).unwrap();
        for (argv, want) in [
            (&["--", "x"][..], "1 0"),
            (&["--name", "--", "x"][..], "0 0"),
            (&["--name", "--", "x", "--", "y"][..], "1 0"),
            (&["-p-", "x"][..], "1 0"),
            (&["-pv", "x"][..], "0 0"),
            (&["--name", "-p-", "x"][..], "0 0"),
            (&["-pv-", "x"][..], "1 0"),
            (&["-c-", "x"][..], "1 0"),
            // Review 40: a `!` after the `n` leaves the `--` free (A1); a
            // re-read `-n` or value flag past a `c` takes it (A3); a dash
            // after anything but boolean letters ends nothing (A4).
            (&["-n!", "--", "x"][..], "1 0"),
            (&["-cpn!!", "--", "x"][..], "1 0"),
            (&["-cpn", "--", "x"][..], "0 0"),
            (&["-c-name", "--", "x"][..], "0 0"),
            (&["-pc-model", "--", "x"][..], "0 0"),
            (&["-C-", "x"][..], "0 0"),
            (&["-p--", "x"][..], "0 0"),
            (&["-p-c-", "x"][..], "0 0"),
            (&["-n-", "x"][..], "0 0"),
            (&["-r-", "x"][..], "0 0"),
            (&["-pn-", "x"][..], "0 0"),
        ] {
            let mut cmd = std::process::Command::new("cmd.exe");
            cmd.args(["/d", "/c"]).arg(&bare_path).args(argv.iter());
            own_console(&mut cmd);
            let out = cmd.output().expect("cmd.exe starts");
            let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if got != want {
                wrong.push(format!(
                    "{argv:?}: want {want:?} (QSHIM_BARE QSHIM_OPS), got {got:?}"
                ));
            }
        }
        // Review 36 A6: a literal `--` anywhere, an option's value included,
        // is where a tool other than claude splits (QSHIM_DD; the dispatch
        // reads it for such a tool in place of QSHIM_BARE).
        let dd_path = dir.path().join("policy_dd.cmd");
        std::fs::write(&dd_path, cmd_scan_script("!QSHIM_DD! !QSHIM_OPS!")).unwrap();
        for (argv, want) in [
            (&["--name", "--", "x"][..], "1 0"),
            (&["x", "--", "y"][..], "1 0"),
            (&["-p-", "x"][..], "0 0"),
            (&["x", "---"][..], "0 0"),
            (&["x"][..], "0 0"),
        ] {
            let mut cmd = std::process::Command::new("cmd.exe");
            cmd.args(["/d", "/c"]).arg(&dd_path).args(argv.iter());
            own_console(&mut cmd);
            let out = cmd.output().expect("cmd.exe starts");
            let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if got != want {
                wrong.push(format!(
                    "{argv:?}: want {want:?} (QSHIM_DD QSHIM_OPS), got {got:?}"
                ));
            }
        }
        // Review 31 A2: a delivered path holding `=` is never matched (the
        // substitution ends its search text at the first `=`): no sha.
        const EQ_FILE: &str = r"C:\policy\a=b.md";
        let inline_eq = format!("--append-system-prompt-file={EQ_FILE}");
        for argv in [
            &["--append-system-prompt-file", EQ_FILE][..],
            &[inline_eq.as_str()][..],
        ] {
            let mut cmd = std::process::Command::new("cmd.exe");
            cmd.args(["/d", "/c"])
                .arg(&path)
                .args(argv.iter())
                .env("QONTINUI_POLICY_DELIVERED_FILE", EQ_FILE);
            own_console(&mut cmd);
            let out = cmd.output().expect("cmd.exe starts");
            let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if got != "0 0 0" {
                wrong.push(format!(
                    "{argv:?} (delivered {EQ_FILE}): want \"0 0 0\", got {got:?}"
                ));
            }
        }
        // Review 32 A1: with no console the capture is not read in UTF-8
        // (CP_OK=0), where a best-fitted lookalike (U+FF0D U+FF0D, U+FF1D
        // for `=`) may read as the flag: no sha there, even for the exact
        // spelling. The capture's own verdict is echoed too (review 33 A3):
        // a failed capture also keeps no sha, and must not pass for this.
        let ops_path = dir.path().join("policy_ops.cmd");
        std::fs::write(
            &ops_path,
            cmd_scan_script("!KEEP_POLICY_SHA! !REPLACEMENT_PROMPT! !QSHIM_OPS!"),
        )
        .unwrap();
        let fullwidth_dashes = "\u{ff0d}\u{ff0d}append-system-prompt-file";
        let fullwidth_eq = format!("--append-system-prompt-file\u{ff1d}{FILE}");
        for argv in [
            &["--append-system-prompt-file", FILE][..],
            &[inline.as_str()][..],
            &[fullwidth_dashes, FILE][..],
            &[fullwidth_eq.as_str()][..],
        ] {
            let mut cmd = std::process::Command::new("cmd.exe");
            cmd.args(["/d", "/c"])
                .arg(&ops_path)
                .args(argv.iter())
                .env("QONTINUI_POLICY_DELIVERED_FILE", FILE);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0000_0008); // DETACHED_PROCESS: no console
            }
            let out = cmd.output().expect("cmd.exe starts");
            let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if got != "0 0 0" {
                wrong.push(format!(
                    "{argv:?} (no console): want \"0 0 0\" (KEEP_POLICY_SHA REPLACEMENT_PROMPT QSHIM_OPS), got {got:?}"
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
            (
                bash_list("--add-dir"),
                CLAUDE_VARIADIC_FLAGS,
                "bash variadic",
            ),
            (cmd_list("VALUE_FLAGS"), CLAUDE_VALUE_FLAGS, "cmd value"),
            (
                cmd_list("VARIADIC_FLAGS"),
                CLAUDE_VARIADIC_FLAGS,
                "cmd variadic",
            ),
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
        ] {
            let mut got = got;
            got.sort();
            assert_eq!(got, sorted(want), "{which} list drifted from the Rust list");
        }
    }

    /// The script shims carry their own copies of the short-option letters
    /// (review r15 A3). bash has them in its two cluster `case` arms. The
    /// .cmd scan has three sets (review 37 A5): the boolean letters it strips
    /// to tell a cluster of them alone (`c p v`, the BARE rule), the boolean
    /// letters that do not choose, which its choice search skips (`p v`), and
    /// the letters that choose a session (`c r`). Any other first letter
    /// after the skipped ones ends the search without a choice, as the Rust
    /// walk stops at a value letter or an unknown one.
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
        // `r` is the value letter that chooses a session, and `n` the one
        // whose value is REQUIRED (it alone is in CLAUDE_VALUE_FLAGS), so a
        // last `n` takes the next token.
        assert!(CLAUDE_SHORT_VALUE_OPTIONS.contains(&"-r"));
        // cmd: the FOR /F that tells whether everything between the leading
        // dash and the last character is boolean letters (review 40 A1, A4),
        // then the FOR /F delims of the choice search: the boolean letters
        // that do not choose (skipped, and the first of them as `eol`, which
        // a delimiter can never start), then the choosing letters.
        let booleans = letters(CLAUDE_SHORT_FLAGS);
        let mut want_lines = vec![format!(
            "for /f \"eol={} delims={booleans}\" %%A in (\"!TOK:~1,-1!\") do set \"TMB=1\"",
            booleans.get(..1).unwrap_or_default()
        )];
        let all_short = || CLAUDE_SHORT_FLAGS.iter().chain(CLAUDE_SHORT_VALUE_OPTIONS);
        let choosing: String = all_short()
            .filter(|s| CLAUDE_SESSION_CHOICE_FLAGS.contains(s))
            .filter_map(|s| s.get(1..))
            .collect();
        let skipped: String = CLAUDE_SHORT_FLAGS
            .iter()
            .filter(|s| !CLAUDE_SESSION_CHOICE_FLAGS.contains(s))
            .filter_map(|s| s.get(1..))
            .collect();
        assert_eq!(choosing, "cr", "the choosing letters");
        let eol = skipped.get(..1).unwrap_or_default();
        let cmd_lines: Vec<&str> = CMD.lines().map(str::trim).collect();
        want_lines.push(format!(
            "for /f \"tokens=* eol={eol} delims={skipped}\" %%A in (\"!TOK:~1!\") do set \"TC=%%A\""
        ));
        want_lines.push(format!(
            "if defined TC for /f \"tokens=2 delims={choosing}\" %%A in (\"x!TC:~0,1!y\") \
             do set \"TR=%%A\""
        ));
        // The re-read: past the whole boolean run (review 39 A1).
        want_lines.push(format!(
            "for /f \"tokens=* eol={} delims={booleans}\" %%A in (\"!TOK:~1!\") \
             do set \"TQ=%%A\"",
            booleans.get(..1).unwrap_or_default()
        ));
        for want in &want_lines {
            assert!(
                cmd_lines.contains(&want.as_str()),
                "identity_shim.cmd lacks the cluster line `{want}`"
            );
        }
        let required: Vec<&str> = CLAUDE_SHORT_VALUE_OPTIONS
            .iter()
            .copied()
            .filter(|s| CLAUDE_VALUE_FLAGS.contains(s))
            .collect();
        assert_eq!(required, ["-n"]);
        // A last required value letter after boolean letters alone takes
        // the next word, read from the token itself (review 40 A1).
        let want = format!(
            "if not defined TMB for /f \"tokens=2 delims={}\" %%A in (\"x!TOK:~-1!y\") \
             do set \"SKIP_VALUE=1\"",
            required[0].trim_start_matches('-')
        );
        assert!(
            cmd_lines.contains(&want.as_str()),
            "identity_shim.cmd lacks the cluster line `{want}`"
        );
    }
}
