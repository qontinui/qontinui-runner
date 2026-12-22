//! Source-lexing helpers shared by the runner's source-scanning guards.
//!
//! The guards that walk `src-tauri/src` and tell production code from test code
//! (`runner_spawn_sites`, `process_helpers`, `wedge_diagnostics`,
//! `commands::tenant`'s pin-reader scan, `env_test_lock_hierarchy_guard`, and the
//! `tests/coord_schema_authorship.rs` and
//! `tests/interactive_signout_marker_guard.rs` integration gates) find test code
//! by an IN-FILE `#[cfg(test)]` span. A test module moved out of line by
//! `qontinui-claude-config/scripts/extract-rust-test-modules.py` has no such
//! span: the `#[cfg(test)]` stays on the parent's `mod tests;` line, so without
//! [`is_test_only_file`] every one of those guards would read the moved test
//! code as production. Plan `2026-10-01-oversized-source-files-owe-a-decomposition`,
//! D4 and Phase 2b.
//!
//! The predicate sees only the file itself, so it covers files that CARRY the
//! header. An out-of-line test file written by hand without it (several exist,
//! e.g. `scenarios/tests.rs`) is still scanned as production — the safe
//! direction: a spurious finding, never a hidden one. The parent's braceless
//! `#[cfg(test)] mod x;` line is the other half; the brace-tracking guards end a
//! pending `#[cfg(test)]` at such a `;` so it cannot swallow the next item.
//!
//! Owned by the lib (`pub mod source_lex;`, unconditional so the bin's test build
//! can reach it), re-exported by the bin (`pub(crate) use qontinui_runner_lib::source_lex;`
//! — `crate_roots_ratchet` forbids declaring it in both roots), and compiled into
//! the integration gates through `#[path]`, so there is ONE predicate rather than
//! a copy per guard.
//!
//! Not adopted by `ambient.rs` or `tests/workspace_assumptions_are_enumerated.rs`:
//! both already classify a file-level `#![cfg(test)]` with their own token/lexer
//! scans, which are more general (they also drop out-of-line
//! `#[cfg(test)] mod x;` targets) than this line predicate. Nor by
//! `tests/coord_auth_pin.rs`, which carries its own `is_whole_file_test_module`
//! with the same rule.

/// The header line the extraction codemod writes as a moved test file's first
/// line. Redundant for rustc; it is the file-local signal the guards key on.
const TEST_ONLY_FILE_HEADER: &str = "#![cfg(test)]";

/// True when `text`'s first non-blank, non-comment line is exactly
/// `#![cfg(test)]` — a file whose WHOLE content is test code.
///
/// File-local by design: a guard needs no parent lookup and no path convention.
/// Line (`//`, `///`, `//!`) and block (`/* … */`) comments and blank lines are
/// skipped; anything else decides. A leading byte-order mark is ignored.
pub fn is_test_only_file(text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Block comments NEST in Rust: `/* a /* b */ #![cfg(test)]\n*/` is still
    // one open comment over the header, so the depth is counted, never a flag.
    let mut depth = 0usize;
    for line in text.lines() {
        let mut rest = line.trim();
        loop {
            if depth > 0 {
                let open = rest.find("/*");
                match (open, rest.find("*/")) {
                    (Some(o), Some(c)) if o < c => {
                        depth += 1;
                        rest = rest.get(o + 2..).unwrap_or("");
                    }
                    (_, Some(c)) => {
                        depth -= 1;
                        rest = rest.get(c + 2..).unwrap_or("").trim_start();
                    }
                    (Some(o), None) => {
                        depth += 1;
                        rest = rest.get(o + 2..).unwrap_or("");
                    }
                    (None, None) => {
                        rest = "";
                        break;
                    }
                }
                continue;
            }
            match rest.strip_prefix("/*") {
                Some(after) => {
                    depth = 1;
                    rest = after;
                }
                None => break,
            }
        }
        if rest.is_empty() || rest.starts_with("//") {
            continue;
        }
        return rest.trim_end() == TEST_ONLY_FILE_HEADER;
    }
    false
}

/// The inline `#[cfg(test)] mod <name> {` blocks in `text`, as
/// `(1-based line of the mod item, name)`.
///
/// What the extraction codemod moves out, so a hub file that has been
/// extracted can refuse a new one (plan
/// `2026-12-12-runner-shared-wiring-files-serialize-concurrent-prs` D5). A
/// braceless `#[cfg(test)] mod x;` — the line the codemod leaves behind — is
/// NOT inline and is not reported. Other attributes and comments between the
/// `#[cfg(test)]` and the `mod` line are skipped, and a `pub`/`pub(..)`
/// visibility is accepted. Line based: an attribute written inside a string
/// literal at the start of a line would be read as code (a spurious finding,
/// never a hidden one).
pub fn inline_test_modules(text: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(after_attr) = test_cfg_attr_rest(line.trim_start()) else {
            continue;
        };
        // The item the attribute applies to: the first text after it that is
        // not blank, a `//` or `/* */` comment, or another attribute (which
        // may span several lines). Bounded so a malformed file cannot run on.
        let window_end = (i + 1 + ITEM_SEARCH_LINES).min(lines.len());
        let mut rest = after_attr.to_string();
        for next in &lines[i + 1..window_end] {
            rest.push('\n');
            rest.push_str(next);
        }
        let (skipped_newlines, item) = skip_to_item(&rest);
        if let Some(name) = inline_mod_name(item.lines().next().unwrap_or("").trim()) {
            out.push((i + skipped_newlines + 1, name.to_string()));
        }
    }
    out
}

/// How many lines after a test attribute [`inline_test_modules`] looks for
/// the item it applies to.
const ITEM_SEARCH_LINES: usize = 64;

/// Does an item whose FIRST line is `line` end on it at a comma — a struct
/// field, an enum variant, a match arm (a trailing `// …` allowed)? Judged raw
/// OR comment-stripped, because stripping also cuts at a string's `//`. Skip
/// attribute lines first ([`attr_depth_after`]): `dead_code,` inside one looks
/// exactly like a variant.
pub fn first_line_ends_at_comma(line: &str) -> bool {
    let code = line.split("//").next().unwrap_or("");
    line.trim_end().ends_with(',') || code.trim_end().ends_with(',')
}

/// The `[`…`]` depth after `line`, starting from `depth`, ignoring brackets in
/// string literals. An outer attribute runs from its `#[` line until this is 0.
///
/// Limit: a string literal that itself spans lines (`note = "a \` … `b"`) is
/// not followed, so such an attribute can read as never closing.
pub fn attr_depth_after(line: &str, depth: i32) -> i32 {
    let (mut depth, mut in_str, mut escaped) = (depth, false, false);
    for c in line.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_str => escaped = true,
            '"' => in_str = !in_str,
            '[' if !in_str => depth += 1,
            ']' if !in_str => depth -= 1,
            _ => {}
        }
    }
    depth.max(0)
}

/// The text after a test-gating `#[cfg(..)]` at the start of `line`, or `None`.
/// `#[cfg(test)]` and any `#[cfg(..)]` naming `test` as a word count, except a
/// negated `not(test)` (which is production code).
fn test_cfg_attr_rest(line: &str) -> Option<&str> {
    if !line.starts_with("#[cfg(") {
        return None;
    }
    let (inner, after) = split_bracket(line.strip_prefix('#')?)?;
    let names_test = inner
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|w| w == "test");
    let negated = inner.replace(' ', "").contains("not(test)");
    (names_test && !negated).then_some(after)
}

/// For `s` starting with `[`, the text inside the matching `]` and the text
/// after it; `None` when it is not closed.
fn split_bracket(s: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    for (k, c) in s.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some((s.get(1..k)?, s.get(k + 1..)?));
                }
            }
            _ => {}
        }
    }
    None
}

/// Skip blanks, comments and attributes at the start of `s`; returns how many
/// newlines were skipped and the remaining text.
fn skip_to_item(mut s: &str) -> (usize, &str) {
    let mut newlines = 0;
    loop {
        let trimmed = s.trim_start();
        newlines += s
            .get(..s.len() - trimmed.len())
            .unwrap_or("")
            .matches('\n')
            .count();
        s = trimmed;
        let (consumed, rest) = if s.starts_with("//") {
            match s.find('\n') {
                Some(k) => s.split_at_checked(k).unwrap_or((s, "")),
                None => (s, ""),
            }
        } else if s.starts_with("/*") {
            match block_comment_len(s) {
                Some(k) => s.split_at_checked(k).unwrap_or((s, "")),
                None => (s, ""),
            }
        } else if s.starts_with("#[") {
            match s.strip_prefix('#').and_then(split_bracket) {
                Some((_, after)) => s.split_at_checked(s.len() - after.len()).unwrap_or((s, "")),
                None => (s, ""),
            }
        } else {
            return (newlines, s);
        };
        newlines += consumed.matches('\n').count();
        s = rest;
    }
}

/// The byte length of the block comment `s` opens with (`s` starts with
/// `/*`), counting nested `/* … */` pairs as rustc does; `None` when it is
/// never closed.
fn block_comment_len(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut at = 0;
    loop {
        let rest = s.get(at..)?;
        let open = rest.find("/*");
        match (open, rest.find("*/")) {
            (Some(o), Some(c)) if o < c => {
                depth += 1;
                at += o + 2;
            }
            (_, Some(c)) => {
                depth = depth.checked_sub(1)?;
                at += c + 2;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => return None,
        }
    }
}

/// `name` when `item` is `[pub[(..)]] mod name {…`, else `None`.
fn inline_mod_name(item: &str) -> Option<&str> {
    let mut rest = item;
    if let Some(after) = rest.strip_prefix("pub") {
        rest = match after.trim_start().strip_prefix('(') {
            Some(vis) => vis.split_once(')')?.1,
            None => after,
        };
        rest = rest.trim_start();
    }
    let rest = rest.strip_prefix("mod")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let (name, tail) = rest.split_at(end);
    (!name.is_empty() && tail.trim_start().starts_with('{')).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::{
        attr_depth_after, first_line_ends_at_comma, inline_test_modules, is_test_only_file,
    };

    #[test]
    fn the_codemod_header_marks_a_test_only_file() {
        // Exactly what `extract-rust-test-modules.py` writes.
        assert!(is_test_only_file(
            "#![cfg(test)]\n\nuse super::*;\n\n#[test]\nfn t() {}\n"
        ));
        // Comments and blank lines before it do not hide it.
        assert!(is_test_only_file(
            "\n// moved\n//! doc\n/* a\n   block */\n  #![cfg(test)]\nfn t() {}\n"
        ));
        assert!(is_test_only_file("/* one-line */ #![cfg(test)]\n"));
        assert!(is_test_only_file("/* a /* nested */ c */ #![cfg(test)]\n"));
        assert!(is_test_only_file("\u{feff}#![cfg(test)]\n"));
    }

    #[test]
    fn anything_else_first_is_production() {
        assert!(!is_test_only_file(""));
        assert!(!is_test_only_file("// only a comment\n"));
        // An in-file span is the guards' OTHER rule, not this one.
        assert!(!is_test_only_file("#[cfg(test)]\nmod tests {}\n"));
        assert!(!is_test_only_file("#![cfg(not(test))]\nfn f() {}\n"));
        assert!(!is_test_only_file("#![cfg(any(test, debug_assertions))]\n"));
        // Only the FIRST code line counts.
        assert!(!is_test_only_file("use x;\n#![cfg(test)]\n"));
        assert!(!is_test_only_file("#![allow(dead_code)]\n#![cfg(test)]\n"));
        // Inside a comment it is prose.
        assert!(!is_test_only_file("// #![cfg(test)]\nfn f() {}\n"));
        assert!(!is_test_only_file("/*\n#![cfg(test)]\n*/\nfn f() {}\n"));
        // Block comments nest: the header is still inside the outer comment.
        assert!(!is_test_only_file(
            "/* a /* b */ #![cfg(test)]\n*/\nfn prod() {}\n"
        ));
    }

    #[test]
    fn a_comma_ends_an_item_and_an_attribute_ends_at_its_bracket() {
        for ends in [
            "    attempts: Arc<AtomicU64>,",
            "    Test, // only here",
            "    Self::Test => \"test\",",
            "    u: \"http://x\",",
        ] {
            assert!(first_line_ends_at_comma(ends), "{ends}");
        }
        for open in ["fn t(", "mod t;", "    attempts: Vec<"] {
            assert!(!first_line_ends_at_comma(open), "{open}");
        }

        assert_eq!(attr_depth_after("#[cfg(test)]", 0), 0);
        let d = attr_depth_after("#[expect(", 0);
        assert_eq!(d, 1);
        assert_eq!(attr_depth_after("    clippy::string_slice,", d), 1);
        assert_eq!(attr_depth_after("    reason = \"a ] \\\" ]\"", d), 1);
        assert_eq!(attr_depth_after(")]", d), 0);
    }

    #[test]
    fn an_inline_test_module_is_found_and_a_braceless_one_is_not() {
        let text = "fn prod() {}\n\
            #[cfg(test)]\nmod tests;\n\
            #[cfg(test)]\nmod inline {\n    fn t() {}\n}\n\
            #[cfg(test)]\n#[allow(dead_code)]\n// why\npub(crate) mod vis_one {}\n\
            #[cfg(test)] mod same_line { }\n\
            #[cfg(test)]\nfn helper() {}\n\
            #[cfg(test)]\nmod another_braceless; // trailing\n\
            mod not_test {\n}\n";
        assert_eq!(
            inline_test_modules(text),
            vec![
                (5, "inline".to_string()),
                (11, "vis_one".to_string()),
                (12, "same_line".to_string()),
            ]
        );
        assert!(inline_test_modules("#[cfg(test)]\nmod tests;\n").is_empty());
        assert!(inline_test_modules("#[cfg(test)]\nmodule_fn {\n").is_empty());
        // A nested block comment between the attribute and the item is skipped
        // whole: rustc does not close it at the first `*/`.
        assert_eq!(
            inline_test_modules("#[cfg(test)]\n/* a /* b */ c */\nmod nested {}\n"),
            vec![(3, "nested".to_string())]
        );
        assert!(inline_test_modules("#[cfg(test)]\n/* a /* b */\nmod hidden {}\n*/\n").is_empty());
    }

    /// Attribute layouts rustfmt produces, and test gates other than a bare
    /// `cfg(test)`, still name an inline module; a negated gate does not.
    #[test]
    fn an_inline_test_module_behind_any_attribute_layout_is_found() {
        let text =
            "#[cfg(test)]\n#[allow(\n    clippy::a,\n    clippy::b,\n)]\nmod multi_line_attr {}\n\
            #[cfg(test)]\n/* why\n   this */\nmod after_block_comment {}\n\
            #[cfg(all(test, unix))]\nmod all_gate {}\n\
            #[cfg(not(test))]\nmod production {}\n";
        assert_eq!(
            inline_test_modules(text),
            vec![
                (6, "multi_line_attr".to_string()),
                (10, "after_block_comment".to_string()),
                (12, "all_gate".to_string()),
            ]
        );
    }

    /// The hub files whose inline test modules have been moved out to sibling
    /// files (plan `2026-12-12-runner-shared-wiring-files-serialize-concurrent-prs`
    /// D5, Phase 4a for `agent_runtime.rs`). A test-only change to one of them
    /// must not touch it again, so a new inline `#[cfg(test)] mod <name> { … }`
    /// is refused: write the test in the file's `<stem>/tests.rs` (or another
    /// `<stem>/<name>.rs` opening `#![cfg(test)]`) and declare it braceless.
    /// Phases 4b and 4c append `mcp_api.rs` and `commands/terminal.rs`.
    const HUB_FILES_WITHOUT_INLINE_TESTS: &[(&str, &str)] =
        &[("agent_runtime.rs", include_str!("agent_runtime.rs"))];

    #[test]
    fn hub_files_hold_no_inline_test_module() {
        let offenders: Vec<String> = HUB_FILES_WITHOUT_INLINE_TESTS
            .iter()
            .flat_map(|(rel, text)| {
                inline_test_modules(text)
                    .into_iter()
                    .map(move |(line, name)| format!("src/{rel}:{line}: mod {name} {{"))
            })
            .collect();
        assert!(
            offenders.is_empty(),
            "inline `#[cfg(test)] mod … {{` block(s) in a hub file whose tests live in \
             sibling files:\n{}\n\nMove the test into `<stem>/tests.rs` (or a new \
             `<stem>/<name>.rs` opening `#![cfg(test)]`, declared `#[cfg(test)] mod <name>;`), \
             or run qontinui-claude-config/scripts/extract-rust-test-modules.py on the file.",
            offenders.join("\n")
        );
    }
}
