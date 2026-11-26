//! Renders the identity shims' "did the user already choose a session?" check
//! from the ONE token list in `claude_env` (plan
//! `2026-11-22-runner-one-shot-claude-spawns-carry-a-session-id-and-the-identity-shims-share-one-token-list`,
//! Phase 2).
//!
//! `claude_env::claude_argv_chooses_session` is the spec. The `.bash` and
//! `.cmd` templates carry the placeholders [`BASH_PLACEHOLDER`] and
//! [`CMD_PLACEHOLDER`] instead of a hand copy of the list; this module is the
//! pure renderer for both, and [`hash_rendered_blocks`] folds the rendered text
//! into the identity build tag so a changed token list changes the
//! materialised directory's name.
//!
//! - **bash**: a `case` pattern list. Every letter becomes a `[xX]` class, so
//!   the match is case-insensitive like the Rust function WITHOUT `${a,,}`
//!   (bash 4+ only) or a subprocess per argument. Inline prefixes end in `*`.
//! - **cmd**: one guarded `if /I` line per bare token and one per inline
//!   prefix (a `!TOK:~0,N!` substring test), plus a `--` stop (a `SEEN_DD`
//!   flag), because the batch `for` loop has no early exit. The prefix lines
//!   matter for a QUOTED token (`"--session-id=x"`, which is how a program
//!   spawned with an argv array reaches a `.cmd`): `for %%A in (%*)` splits an
//!   unquoted token on `=` but not a quoted one. One cmd limitation remains and
//!   is documented rather than hidden: an unquoted `--continue=x` splits to
//!   `--continue` and reads as a choice, which the Rust function would not.

use std::hash::Hash;

use qontinui_runner_lib::claude_env::{SESSION_CHOICE_INLINE_PREFIXES, SESSION_CHOICE_TOKENS};

/// The `.bash` template's placeholder: a `case` pattern list, no parenthesis.
pub(super) const BASH_PLACEHOLDER: &str = "@@SESSION_CHOICE_CASE@@";
/// The `.cmd` template's placeholder: the guarded `if /I` lines.
pub(super) const CMD_PLACEHOLDER: &str = "@@SESSION_CHOICE_CMD@@";

/// One pattern: every ASCII letter as a `[xX]` class, everything else literal.
fn case_insensitive_glob(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphabetic() {
                format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase())
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// The bash `case` pattern list for `tokens` and `inline_prefixes`.
pub(super) fn render_bash_case_for(tokens: &[&str], inline_prefixes: &[&str]) -> String {
    tokens
        .iter()
        .map(|t| case_insensitive_glob(t))
        .chain(
            inline_prefixes
                .iter()
                .map(|p| format!("{}*", case_insensitive_glob(p))),
        )
        .collect::<Vec<_>>()
        .join("|")
}

/// One guarded cmd line: set `USER_CHOSE` when `lhs` equals `rhs` before any
/// `--` has been seen.
fn cmd_choice_line(lhs: &str, rhs: &str) -> String {
    format!("if not defined SEEN_DD if /I \"{lhs}\"==\"{rhs}\" set \"USER_CHOSE=1\"")
}

/// The cmd lines for `tokens` and `inline_prefixes`, joined with `newline` and
/// indented to sit inside the template's `for` body (the first line takes the
/// template's own indentation, so every later line is prefixed with two
/// spaces).
pub(super) fn render_cmd_for(tokens: &[&str], inline_prefixes: &[&str], newline: &str) -> String {
    let mut lines: Vec<String> = tokens.iter().map(|t| cmd_choice_line("!TOK!", t)).collect();
    lines.extend(
        inline_prefixes
            .iter()
            .map(|p| cmd_choice_line(&format!("!TOK:~0,{}!", p.len()), p)),
    );
    lines.push("if \"!TOK!\"==\"--\" set \"SEEN_DD=1\"".to_string());
    lines.join(&format!("{newline}  "))
}

/// The bash pattern list for the shipped token list.
pub(super) fn render_bash_case() -> String {
    render_bash_case_for(SESSION_CHOICE_TOKENS, SESSION_CHOICE_INLINE_PREFIXES)
}

/// The cmd block for the shipped token list.
pub(super) fn render_cmd(newline: &str) -> String {
    render_cmd_for(
        SESSION_CHOICE_TOKENS,
        SESSION_CHOICE_INLINE_PREFIXES,
        newline,
    )
}

/// Substitute both placeholders in `body`. The cmd block uses the line ending
/// the template itself uses (the `.cmd` is checked out CRLF), so a rendered
/// batch file never mixes endings.
pub(super) fn substitute(body: &str) -> String {
    let newline = if body.contains("\r\n") { "\r\n" } else { "\n" };
    body.replace(BASH_PLACEHOLDER, &render_bash_case())
        .replace(CMD_PLACEHOLDER, &render_cmd(newline))
}

/// Fold the RENDERED blocks for `tokens` / `inline_prefixes` into `h`. The
/// identity build tag hashes the templates, which now hold only placeholders,
/// so without this a token added to `claude_env` would leave the tag — and the
/// materialised directory — unchanged and old shims would keep the old list.
pub(super) fn hash_rendered_blocks<H: std::hash::Hasher>(
    h: &mut H,
    tokens: &[&str],
    inline_prefixes: &[&str],
) {
    render_bash_case_for(tokens, inline_prefixes).hash(h);
    render_cmd_for(tokens, inline_prefixes, "\n").hash(h);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_case_is_a_literal_case_insensitive_pattern_list() {
        assert_eq!(
            render_bash_case_for(&["-c", "resume"], &["--resume="]),
            "-[cC]|[rR][eE][sS][uU][mM][eE]|--[rR][eE][sS][uU][mM][eE]=*"
        );
    }

    #[test]
    fn shipped_bash_case_covers_every_token_and_inline_prefix() {
        let case = render_bash_case();
        assert_eq!(
            case,
            "--[sS][eE][sS][sS][iI][oO][nN]-[iI][dD]|--[rR][eE][sS][uU][mM][eE]|-[rR]|\
             [rR][eE][sS][uU][mM][eE]|--[cC][oO][nN][tT][iI][nN][uU][eE]|-[cC]|\
             --[sS][eE][sS][sS][iI][oO][nN]-[iI][dD]=*|--[rR][eE][sS][uU][mM][eE]=*"
        );
    }

    /// Pure text check of the generated `.cmd` block, so a Linux lane (which
    /// cannot run cmd.exe) still sees the generator's output.
    #[test]
    fn generated_cmd_block_is_guarded_by_the_double_dash_stop() {
        let block = render_cmd_for(&["--resume", "-c"], &["--resume="], "\n");
        let expected = [
            r#"if not defined SEEN_DD if /I "!TOK!"=="--resume" set "USER_CHOSE=1""#,
            r#"  if not defined SEEN_DD if /I "!TOK!"=="-c" set "USER_CHOSE=1""#,
            r#"  if not defined SEEN_DD if /I "!TOK:~0,9!"=="--resume=" set "USER_CHOSE=1""#,
            r#"  if "!TOK!"=="--" set "SEEN_DD=1""#,
        ]
        .join("\n");
        assert_eq!(block, expected);
    }

    #[test]
    fn shipped_cmd_block_has_a_guarded_line_per_token_and_prefix() {
        let block = render_cmd("\n");
        for token in SESSION_CHOICE_TOKENS {
            let line =
                format!(r#"if not defined SEEN_DD if /I "!TOK!"=="{token}" set "USER_CHOSE=1""#);
            assert!(block.contains(&line), "missing {line:?} in {block}");
        }
        for prefix in SESSION_CHOICE_INLINE_PREFIXES {
            let line = format!(
                r#"if not defined SEEN_DD if /I "!TOK:~0,{}!"=="{prefix}" set "USER_CHOSE=1""#,
                prefix.len()
            );
            assert!(block.contains(&line), "missing {line:?} in {block}");
        }
        assert_eq!(
            block.lines().count(),
            9,
            "six tokens, two inline prefixes, and the `--` stop"
        );
    }

    #[test]
    fn substitute_matches_the_templates_line_ending() {
        let crlf = substitute("a\r\n  @@SESSION_CHOICE_CMD@@\r\nb\r\n");
        assert!(!crlf.contains("@@"));
        assert_eq!(crlf.matches('\n').count(), crlf.matches("\r\n").count());
        let lf = substitute("a\n  @@SESSION_CHOICE_CMD@@\n");
        assert!(!lf.contains('\r'));
    }

    #[test]
    fn an_added_token_reaches_both_renderings_and_the_hash() {
        use std::hash::Hasher;
        let tokens: Vec<&str> = SESSION_CHOICE_TOKENS
            .iter()
            .copied()
            .chain(["--zz-probe"])
            .collect();
        assert!(
            render_bash_case_for(&tokens, SESSION_CHOICE_INLINE_PREFIXES)
                .contains("--[zZ][zZ]-[pP][rR][oO][bB][eE]")
        );
        assert!(
            render_cmd_for(&tokens, SESSION_CHOICE_INLINE_PREFIXES, "\n")
                .contains(r#""--zz-probe""#)
        );
        let digest = |t: &[&str], p: &[&str]| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            hash_rendered_blocks(&mut h, t, p);
            h.finish()
        };
        let shipped = digest(SESSION_CHOICE_TOKENS, SESSION_CHOICE_INLINE_PREFIXES);
        assert_ne!(shipped, digest(&tokens, SESSION_CHOICE_INLINE_PREFIXES));
        assert_ne!(
            shipped,
            digest(
                SESSION_CHOICE_TOKENS,
                &["--session-id=", "--resume=", "--x="]
            )
        );
    }
}
