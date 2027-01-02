//! Regression gate: **the runner must not author `coord.*` schema.**
//!
//! `alembic` (in `qontinui-web/backend/alembic/versions/`) is the *sole*
//! author of the `coord.*` schema. The runner asserts the schema is present at
//! boot via `PgDb::require_table` and hard-fails if a migration hasn't run — it
//! never silently self-heals. This was a deliberate posture change (plan
//! `2026-05-29-delete-stale-rust-table-self-heals.md`, resolved on
//! *robustness*): dual-authoring made the live schema race-determined
//! ("whichever DDL runs first wins"), the exact mechanism that detonated as the
//! live `coord.tenant_policies` 500.
//!
//! This test scans `src/` (i.e. `src-tauri/src/`) and FAILS if production
//! (non-`#[cfg(test)]`) Rust authors `coord.*` schema. Unlike the coord repo,
//! the runner's production code now authors **zero** `coord.*` schema, so the
//! allowlist is **EMPTY** — the gate enforces "no `coord.*` schema authoring in
//! runner production code at all". The last `#[cfg(test)]` occurrence — the
//! `create_tasks_identity_hash_for_test` fixture in `database/pg/tasks.rs`,
//! which the gate correctly ignored — went with the plan/task board in Phase 4
//! of `2026-09-12-consolidate-local-orchestration-onto-conductor`, so there is
//! no `coord.*` DDL left in this repo at all.
//!
//! # The allowlist
//!
//! Empty, and it must stay empty: any NEW `coord.*` DDL in production runner
//! Rust fails the gate. (If a genuinely single-authored coord-internal runner
//! table ever appears with no alembic migration, add it here with
//! justification and track it in the follow-up migration plan — but the
//! runner has none today.)
//!
//! # What is detected (case-sensitive, on `coord.` targets)
//!
//! - `CREATE TABLE ... coord.<table>`
//! - `ALTER TABLE coord.<table>` (token carries the `ADD COLUMN IF NOT EXISTS`
//!   column when present)
//! - `CREATE INDEX ... ON coord.<table>` / `CREATE UNIQUE INDEX ... ON coord.`
//! - `CREATE SCHEMA IF NOT EXISTS coord` (collapsed to one `SCHEMA` entry/file)
//!
//! # What is IGNORED (legitimate, not schema authoring)
//!
//! - Lines inside a `#[cfg(test)]` region (tracked via brace depth from the
//!   `#[cfg(test)]` attribute) — test self-provisioning against an ephemeral
//!   throwaway PG is the blessed pattern (`canonical-db-behind-alembic-head`).
//! - Pure comment lines (`//`, `//!`, `*` doc-comment continuations, `/*`).

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

// The shared `is_test_only_file` predicate (plan
// `2026-10-01-oversized-source-files-owe-a-decomposition` Phase 2b): one
// definition, compiled into this gate by path rather than copied into it.
#[path = "../../../src-tauri/src/source_lex.rs"]
mod source_lex;

/// Frozen baseline: EMPTY for the runner. The runner's production code authors
/// no `coord.*` schema. Keep it empty; any new entry needs a justification and
/// a follow-up-plan tracking note.
const ALLOWLIST: &[(&str, &str)] = &[];

/// Directory (relative to the crate root, i.e. `src-tauri/`) that the gate
/// scans.
const SRC_DIR: &str = "src";

#[test]
fn rust_does_not_author_coord_schema() {
    let root = common::runner_src_tauri();
    let src = root.join(SRC_DIR);
    let mut files = Vec::new();
    collect_rs(&src, &mut files);
    files.sort();

    let mut live: BTreeSet<(String, String)> = BTreeSet::new();
    for file in &files {
        let rel = file
            .strip_prefix(&src)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(file)
            .unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        for token in scan_production_ddl(&text) {
            live.insert((rel.clone(), token));
        }
    }

    let allow: BTreeSet<(String, String)> = ALLOWLIST
        .iter()
        .map(|(p, t)| (p.to_string(), t.to_string()))
        .collect();

    let new: Vec<_> = live.difference(&allow).collect();
    let removed: Vec<_> = allow.difference(&live).collect();

    if !new.is_empty() || !removed.is_empty() {
        let mut msg = String::new();
        if !new.is_empty() {
            msg.push_str(
                "\nRust must not author coord.* schema; alembic is the sole author.\n\
                 If this is a genuinely single-authored coord-internal table with no\n\
                 alembic migration, add it to the ALLOWLIST with justification and\n\
                 track it in the follow-up migration plan.\n\n\
                 NEW coord.* schema authoring detected in production Rust:\n",
            );
            for (p, t) in &new {
                msg.push_str(&format!("    (\"{p}\", \"{t}\"),\n"));
            }
        }
        if !removed.is_empty() {
            msg.push_str(
                "\nALLOWLIST entries no longer present in src/ — shrink the allowlist\n\
                 (it must trend to zero as the follow-up migration plan moves these\n\
                 to alembic). Remove these stale entries:\n",
            );
            for (p, t) in &removed {
                msg.push_str(&format!("    (\"{p}\", \"{t}\"),\n"));
            }
        }
        panic!("{msg}");
    }
}

/// Recursively collect `*.rs` files under `dir`.
fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Scan one file's text and return the set of production (non-`#[cfg(test)]`,
/// non-comment) `coord.*` schema-authoring tokens it contains.
fn scan_production_ddl(text: &str) -> BTreeSet<String> {
    // A file opening `#![cfg(test)]` (an extracted test module) is test code
    // end to end: it carries no in-file `#[cfg(test)]` region to track.
    if source_lex::is_test_only_file(text) {
        return BTreeSet::new();
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut out = BTreeSet::new();

    let mut in_corpus = false;
    let mut cfg_test_active = false;
    let mut cfg_test_depth: i32 = 0;
    let mut pending_cfg_test = false;
    let mut first_item_line = false;
    let mut attr_depth = 0;
    let mut pending_depth: i32 = 0;
    let mut depth: i32 = 0;

    for (i, raw) in lines.iter().enumerate() {
        let line = *raw;
        let stripped = line.trim();

        // Mirror the coord gate's corpus carve-out so the two gates stay
        // identical in behaviour (the runner has no such const today).
        if line.contains("PG_SCHEMA_CORPUS") && line.contains("const") {
            in_corpus = true;
        }
        if stripped.starts_with("#[cfg(test)]") {
            pending_cfg_test = true;
            first_item_line = true;
            attr_depth = 0;
            pending_depth = depth;
        }
        // Part of an outer attribute, which may span lines, not of the item.
        let in_attr = pending_cfg_test && (attr_depth > 0 || stripped.starts_with("#["));
        if in_attr {
            attr_depth = source_lex::attr_depth_after(line, attr_depth);
        }

        let opens = line.matches('{').count() as i32;
        let closes = line.matches('}').count() as i32;

        if in_corpus {
            if stripped == "\";" {
                in_corpus = false;
            }
            depth += opens - closes;
            continue;
        }

        if !is_comment(line) {
            if let Some((kind, table)) = classify(line) {
                if !cfg_test_active {
                    let token = match kind {
                        Kind::Schema => "SCHEMA".to_string(),
                        Kind::Alter => match find_added_column(&lines, i) {
                            Some(col) => format!("{table}.{col}"),
                            None => table,
                        },
                        _ => table,
                    };
                    out.insert(token);
                }
            }
        }

        let new_depth = depth + opens - closes;
        if pending_cfg_test && opens > 0 {
            cfg_test_active = true;
            cfg_test_depth = depth;
            pending_cfg_test = false;
        } else if pending_cfg_test && new_depth < pending_depth {
            // The struct, enum or match around a test-only member ended, and the
            // member with it: one that spans lines has no first-line comma. (A
            // SIBLING after such a member, in the same block, still reads as test.)
            pending_cfg_test = false;
        } else if pending_cfg_test
            && !is_comment(line)
            && (line.trim_end().ends_with(';')
                || line
                    .split("//")
                    .next()
                    .unwrap_or("")
                    .trim_end()
                    .ends_with(';'))
        {
            // A braceless `#[cfg(test)]` item — `mod x;` (what the test-module
            // extraction leaves in the parent), a `use`, a `const` — ends here.
            // Left pending, it would latch onto the NEXT braced item, which is
            // production code.
            pending_cfg_test = false;
        } else if pending_cfg_test && !in_attr && !is_comment(line) && !line.trim().is_empty() {
            // The attributed item's FIRST line. A field, variant or match arm is
            // complete there; a later comma is a multi-line signature's.
            if first_item_line && source_lex::first_line_ends_at_comma(line) {
                pending_cfg_test = false;
            }
            first_item_line = false;
        }
        if cfg_test_active && new_depth <= cfg_test_depth {
            cfg_test_active = false;
        }
        depth = new_depth;
    }

    out
}

/// An extracted test module's DDL is test self-provisioning, not production
/// authoring; the same line in a production file is still caught (the control).
#[test]
fn an_extracted_test_only_file_authors_no_production_ddl() {
    let body = "fn t() {\n    let q = \"CREATE TABLE IF NOT EXISTS coord.widgets (id INT)\";\n}\n";
    let extracted = format!("#![cfg(test)]\n\nuse super::*;\n\n{body}");
    assert!(
        scan_production_ddl(&extracted).is_empty(),
        "a `#![cfg(test)]` file's DDL was read as production"
    );
    assert_eq!(
        scan_production_ddl(body),
        BTreeSet::from(["widgets".to_string()]),
        "control: the scan sees the same DDL in a production file"
    );
}

/// The parent the extraction leaves behind: `#[cfg(test)]` on a braceless
/// `mod tests;`. The production item AFTER it is still production.
#[test]
fn production_after_an_out_of_line_test_mod_is_still_scanned() {
    let parent = "#[cfg(test)]\nmod tests;\n\npub fn prod() {\n    let q = \"CREATE TABLE IF NOT EXISTS coord.widgets (id INT)\";\n}\n";
    assert_eq!(
        scan_production_ddl(parent),
        BTreeSet::from(["widgets".to_string()]),
        "the `#[cfg(test)] mod tests;` line hid the production fn after it"
    );
}

/// `#[cfg(test)]` on a struct FIELD ends at that field: the production `impl`
/// after the struct is still scanned.
#[test]
fn production_after_a_test_only_struct_field_is_still_scanned() {
    let src = "struct S {\n    #[cfg(test)]\n    attempts: u64,\n}\n\nimpl S {\n    fn prod() {\n        let q = \"CREATE TABLE IF NOT EXISTS coord.widgets (id INT)\";\n    }\n}\n";
    assert_eq!(
        scan_production_ddl(src),
        BTreeSet::from(["widgets".to_string()]),
        "the `#[cfg(test)]` field hid the production impl after it"
    );
    let multiline_fn = "#[cfg(test)]\nfn t(\n    a: u8,\n) {\n    let q = \"CREATE TABLE IF NOT EXISTS coord.widgets (id INT)\";\n}\n";
    assert!(
        scan_production_ddl(multiline_fn).is_empty(),
        "control: a parameter's comma must not end a test fn"
    );
    let attributed = "#[cfg(test)]\n#[expect(\n    clippy::string_slice,\n    reason = \"r\"\n)]\nfn t() {\n    let q = \"CREATE TABLE IF NOT EXISTS coord.widgets (id INT)\";\n}\n";
    assert!(
        scan_production_ddl(attributed).is_empty(),
        "control: a multi-line attribute must not end a test fn"
    );
}

/// The same for a test-only enum variant and a test-only match arm.
#[test]
fn production_after_a_test_only_variant_or_arm_is_still_scanned() {
    let sees_ddl = |src: &str| !scan_production_ddl(src).is_empty();
    for item in [
        "    Test,",
        "    Local(Vec<u8>),",
        "    #[allow(dead_code)]\n    Test,",
    ] {
        let src = format!("enum E {{\n    #[cfg(test)]\n{item}\n}}\n\nfn prod() {{\n    let q = \"CREATE TABLE IF NOT EXISTS coord.widgets (id INT)\";\n}}\n");
        assert!(sees_ddl(&src), "`{item}` hid the production fn after it");
    }
    let arm = "fn tag(e: E) {\n    match e {\n        #[cfg(test)]\n        E::Test => a(),\n        E::A => {\n            let q = \"CREATE TABLE IF NOT EXISTS coord.widgets (id INT)\";\n        }\n    }\n}\n";
    assert!(sees_ddl(arm), "a test-only match arm hid the arm after it");
}

/// A test-only member that spans lines ends with the block around it.
#[test]
fn production_after_a_multi_line_test_only_member_is_still_scanned() {
    for block in [
        "fn tag(e: E) -> Vec<u8> {\n    match e {\n        E::A => vec![],\n        #[cfg(test)]\n        E::Test(d) => vec![\n            d,\n        ],\n    }\n}\n",
        "struct S {\n    #[cfg(test)]\n    f: Arc<\n        Mutex<u8>,\n    >,\n}\n",
    ] {
        let src = format!("{block}\nfn prod() {{\n    let q = \"CREATE TABLE IF NOT EXISTS coord.widgets (id INT)\";\n}}\n");
        assert!(
            !scan_production_ddl(&src).is_empty(),
            "hid the production fn after it: {block}"
        );
    }
}

/// A comment that ends in `;` is not the end of a braceless test-only item.
#[test]
fn a_comment_ending_in_a_semicolon_does_not_end_a_test_item() {
    let src = "#[cfg(test)]\n// helper for x;\nfn t() {\n    let q = \"CREATE TABLE IF NOT EXISTS coord.widgets (id INT)\";\n}\n";
    assert!(scan_production_ddl(src).is_empty());
}

fn is_comment(line: &str) -> bool {
    let s = line.trim_start();
    s.starts_with("//") || s.starts_with('*') || s.starts_with("/*")
}

#[derive(Clone, Copy)]
enum Kind {
    Schema,
    Table,
    Index,
    Alter,
}

/// Classify a single line. Case-sensitive, targets `coord.` only.
fn classify(line: &str) -> Option<(Kind, String)> {
    if line.contains("CREATE SCHEMA IF NOT EXISTS coord") {
        return Some((Kind::Schema, "coord".to_string()));
    }
    if let Some(t) = table_after(line, "ON coord.") {
        if line.contains("CREATE UNIQUE INDEX") || line.contains("CREATE INDEX") {
            return Some((Kind::Index, t));
        }
    }
    if line.contains("CREATE TABLE") {
        if let Some(t) = table_after(line, "coord.") {
            return Some((Kind::Table, t));
        }
    }
    if let Some(t) = table_after(line, "ALTER TABLE coord.") {
        return Some((Kind::Alter, t));
    }
    None
}

/// Extract the `coord.<table>` identifier immediately following `marker`.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn table_after(line: &str, marker: &str) -> Option<String> {
    let idx = line.find(marker)?;
    let rest = &line[idx + marker.len()..];
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// For an `ALTER TABLE` at `start`, find the `ADD COLUMN IF NOT EXISTS <col>`
/// column on this or the next few lines.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn find_added_column(lines: &[&str], start: usize) -> Option<String> {
    let needle = "ADD COLUMN IF NOT EXISTS ";
    for line in lines.iter().skip(start).take(4) {
        if let Some(idx) = line.find(needle) {
            let rest = &line[idx + needle.len()..];
            let col: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !col.is_empty() {
                return Some(col);
            }
        }
    }
    None
}
