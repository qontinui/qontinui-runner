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
    let mut in_block = false;
    for line in text.lines() {
        let mut rest = line.trim();
        loop {
            if in_block {
                match rest.split_once("*/") {
                    Some((_, after)) => {
                        in_block = false;
                        rest = after.trim_start();
                    }
                    None => {
                        rest = "";
                        break;
                    }
                }
            }
            match rest.strip_prefix("/*") {
                Some(after) => {
                    in_block = true;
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
        let Some(rest) = line.trim_start().strip_prefix(TEST_ATTR) else {
            continue;
        };
        // The item the attribute applies to: the first text after it that is
        // not blank, a comment or another attribute.
        let mut j = i;
        let mut item = rest.trim();
        loop {
            if item.starts_with("#[") {
                item = item.split_once(']').map_or("", |(_, after)| after).trim();
                continue;
            }
            if !item.is_empty() && !item.starts_with("//") {
                break;
            }
            j += 1;
            match lines.get(j) {
                Some(next) => item = next.trim(),
                None => break,
            }
        }
        if let Some(name) = inline_mod_name(item) {
            out.push((j + 1, name.to_string()));
        }
    }
    out
}

/// The in-file test attribute [`inline_test_modules`] keys on.
const TEST_ATTR: &str = "#[cfg(test)]";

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
    use super::{inline_test_modules, is_test_only_file};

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
