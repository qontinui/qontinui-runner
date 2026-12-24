//! The Claude Code permission rule that approves reading exactly ONE file.
//!
//! A spawn whose initial prompt is spilled to a file
//! ([`super::spawn_prompt::fit_argv_to_command_line_in`]) must be able to Read
//! that file even under an allow-list posture (`--permission-mode dontAsk`).
//! Adding the file's directory with `--add-dir` does that, but Claude Code
//! shows a trust dialog for an added directory it does not already trust, and
//! an unattended session waits on it forever. A rule naming the one file needs
//! no trust and grants less: no other file, no write, no execute.
//!
//! The rules here never approve more than the file they were built from: a path
//! whose text could mean anything else in a rule yields no rule at all.

use std::path::Path;

use crate::claude_session::workspace_trust::to_key_string;

/// Characters that mean something in a rule's path pattern (gitignore syntax)
/// or in the rule list, plus the escape character.
///
/// Parentheses are refused even when they balance: Claude Code 2.1.357 ends a
/// rule at the FIRST `)`, so a directory named `A (x) Bash z` would approve
/// every Bash command.
const RULE_SYNTAX_CHARS: &[char] = &['*', '?', '[', ']', '{', '}', '!', ',', '(', ')', '\\'];

/// The one `--allowedTools=Read(…)` token approving a Read of `file`, or `None`
/// when the path cannot be written as a rule for exactly that file.
///
/// Claude Code checks a file reached through a symlink or junction under BOTH
/// its given and its resolved path (measured on 2.1.357), so the token carries
/// a rule for each when they differ, or no rule when either cannot be written.
/// The RENDERED patterns are compared: on Windows `canonicalize` always answers
/// the verbatim `\\?\C:\…` form. ATTACHED form only: the space-separated
/// `--allowedTools` is variadic and would swallow the tokens after it.
pub(crate) fn allowed_tools_token(file: &Path) -> Option<String> {
    let given = absolute_pattern(file, cfg!(windows))?;
    let resolved = std::fs::canonicalize(file).ok()?;
    let resolved = absolute_pattern(&resolved, cfg!(windows))?;
    let mut rules = format!("Read({given})");
    if resolved != given {
        rules.push_str(&format!(",Read({resolved})"));
    }
    Some(format!("--allowedTools={rules}"))
}

/// `path` as an absolute rule pattern: `//` + the path, forward slashes. A
/// Windows drive path `C:\x` is spelled `//c/x`. `windows` is a parameter so
/// both platforms' arms are tested on any host.
fn absolute_pattern(path: &Path, windows: bool) -> Option<String> {
    let text = path.to_str()?;
    let absolute = if windows {
        let key = to_key_string(path);
        let (drive, rest) = key.split_once(":/")?;
        let mut letters = drive.chars();
        let letter = letters.next().filter(char::is_ascii_alphabetic)?;
        if letters.next().is_some() {
            return None;
        }
        format!("/{}/{rest}", letter.to_ascii_lowercase())
    } else {
        text.to_string()
    };
    let is_plain = absolute.starts_with('/')
        && !absolute.contains("//")
        && !absolute.split('/').any(|part| part == "." || part == "..")
        && !absolute.contains(RULE_SYNTAX_CHARS)
        && !absolute.contains(char::is_control);
    is_plain.then(|| format!("/{absolute}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows(path: &str) -> Option<String> {
        absolute_pattern(Path::new(path), true)
    }

    fn posix(path: &str) -> Option<String> {
        absolute_pattern(Path::new(path), false)
    }

    #[test]
    fn a_drive_path_and_its_verbatim_form_are_one_pattern() {
        let expected = Some("//c/Users/a b/spawn-prompts/spawn-1.md".to_string());
        assert_eq!(
            windows(r"C:\Users\a b\spawn-prompts\spawn-1.md"),
            expected.clone()
        );
        assert_eq!(
            windows(r"\\?\c:\Users\a b\spawn-prompts\spawn-1.md"),
            expected
        );
    }

    #[test]
    fn a_posix_path_keeps_its_case_and_spaces() {
        assert_eq!(
            posix("/Home/we two/spawn-1.md").as_deref(),
            Some("//Home/we two/spawn-1.md")
        );
    }

    /// A rule must never cover more than its one file, so anything the rule
    /// grammar could read differently yields no rule.
    #[test]
    fn a_path_the_rule_grammar_could_widen_yields_no_rule() {
        for path in [
            "relative/spawn-1.md",
            "/h/*/spawn-1.md",
            "/h/sp?wn.md",
            "/h/[ab]/spawn-1.md",
            "/h/{a,b}/spawn-1.md",
            "/h/!x/spawn-1.md",
            "/h/a,Bash/spawn-1.md",
            r"/h/a\b/spawn-1.md",
            "/h/a)/spawn-1.md",
            "/h/(a/spawn-1.md",
            "/h/we (x86)/spawn-1.md",
            "/h/A (x) Bash z/spawn-1.md",
            "/h/a ((x) Bash y)/spawn-1.md",
            "/h/q (x)/r Bash s/spawn-1.md",
            "/h/../spawn-1.md",
            "/h//spawn-1.md",
            "/h/a\nb/spawn-1.md",
        ] {
            assert_eq!(posix(path), None, "{path:?}");
        }
        for path in [
            r"\\server\share\spawn-1.md",
            r"\\?\UNC\server\share\spawn-1.md",
            r"Users\x\spawn-1.md",
            r"C:spawn-1.md",
            r"C:\Users\[x]\spawn-1.md",
            r"C:\Users\Jo (Work) Smith\spawn-1.md",
        ] {
            assert_eq!(windows(path), None, "{path:?}");
        }
    }

    #[test]
    fn a_file_that_does_not_exist_yields_no_token() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(allowed_tools_token(&tmp.path().join("absent.md")), None);
    }

    #[test]
    fn a_file_with_no_link_on_its_path_carries_one_rule() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        // The plain spelling a runner path has, not `canonicalize`'s verbatim one.
        let file = Path::new(&to_key_string(&root)).join("p.md");
        std::fs::write(&file, "x").unwrap();
        let token = allowed_tools_token(&file).unwrap();
        assert_eq!(token.matches("Read(//").count(), 1, "{token}");
        assert!(token.ends_with("/p.md)"), "{token}");
    }

    /// Claude Code refuses a Read through a link unless BOTH spellings are
    /// approved.
    #[cfg(unix)]
    #[test]
    fn a_file_reached_through_a_link_carries_both_spellings() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        std::fs::write(root.join("real/p.md"), "x").unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        assert_eq!(
            allowed_tools_token(&root.join("link/p.md")).unwrap(),
            format!(
                "--allowedTools=Read(/{0}/link/p.md),Read(/{0}/real/p.md)",
                root.display()
            )
        );
        assert_eq!(
            allowed_tools_token(&root.join("real/p.md")).unwrap(),
            format!("--allowedTools=Read(/{}/real/p.md)", root.display())
        );
    }
}
