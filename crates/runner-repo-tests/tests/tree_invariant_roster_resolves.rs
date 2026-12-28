//! `.qontinui/tree-invariant-tests.toml` lists the tests
//! `scripts/dry-candidate-check.sh` runs against a merge candidate's tip. An
//! entry that names no test would silently stop being checked, so this test
//! resolves every entry to a real, un-ignored `#[test]` function in the file it
//! cites, under the exact path libtest prints. Plan
//! 2026-12-06-runner-merge-candidates-are-admitted-with-no-dry-check-of-their-rebased-tip-so-its-catch-rate-is-unmeasured,
//! Phase 1.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

const ROSTER: &str = ".qontinui/tree-invariant-tests.toml";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Roster {
    schema: String,
    classes: BTreeSet<String>,
    empty_class: Vec<EmptyClass>,
    test: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyClass {
    class: String,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    target: String,
    test: String,
    class: String,
    source: String,
}

/// The module path a source file contributes to its target's test names, or
/// why the file cannot belong to that target.
fn module_prefix(target: &str, source: &str) -> Result<String, String> {
    if let Some(rest) = source.strip_prefix("crates/runner-repo-tests/tests/") {
        return if rest.strip_suffix(".rs") == Some(target) {
            Ok(String::new())
        } else {
            Err(format!("target `{target}` is not `{source}`'s file stem"))
        };
    }
    let rest = source
        .strip_prefix("src-tauri/src/")
        .and_then(|r| r.strip_suffix(".rs"))
        .ok_or_else(|| format!("`{source}` is outside the packages the script builds"))?;
    let root = match target {
        "qontinui-runner" => "main",
        "qontinui_runner_lib" => "lib",
        _ => return Err(format!("`{target}` is not a target of src-tauri")),
    };
    if rest == root {
        return Ok(String::new());
    }
    let module = rest.strip_suffix("/mod").unwrap_or(rest);
    Ok(format!("{}::", module.replace('/', "::")))
}

/// Every `#[test]` fn in `items`, as `path -> ignored`, descending into inline
/// modules.
fn collect_tests(items: &[syn::Item], prefix: &str, out: &mut BTreeMap<String, bool>) {
    for item in items {
        match item {
            syn::Item::Fn(f) => {
                let has = |name: &str| f.attrs.iter().any(|a| a.path().is_ident(name));
                if has("test") {
                    out.insert(format!("{prefix}{}", f.sig.ident), has("ignore"));
                }
            }
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    collect_tests(inner, &format!("{prefix}{}::", m.ident), out);
                }
            }
            _ => {}
        }
    }
}

/// The problems with one entry against the text of the file it cites.
fn check_entry(entry: &Entry, source: &str) -> Result<(), String> {
    let prefix = module_prefix(&entry.target, &entry.source)?;
    let file = syn::parse_file(source).map_err(|e| format!("cannot parse the source: {e}"))?;
    let mut tests = BTreeMap::new();
    collect_tests(&file.items, &prefix, &mut tests);
    match tests.get(&entry.test) {
        Some(false) => Ok(()),
        Some(true) => Err("the test is #[ignore]d, so the script would never run it".into()),
        None => Err("names no #[test] function in the file it cites".into()),
    }
}

/// The script's own awk rules, line by line.
fn pairs_the_script_reads(text: &str) -> Vec<(String, String)> {
    let mut target = String::new();
    let mut pairs = Vec::new();
    for line in text.lines() {
        let quoted = || line.split('"').nth(1).unwrap_or_default().to_string();
        if line.starts_with("[[test]]") {
            target.clear();
        } else if line.starts_with("target = \"") {
            target = quoted();
        } else if line.starts_with("test = \"") {
            pairs.push((target.clone(), quoted()));
        }
    }
    pairs
}

#[test]
fn reordered_keys_are_not_what_the_script_reads() {
    let pair = |target: &str| vec![(target.to_string(), "t".to_string())];
    assert_eq!(
        pairs_the_script_reads("[[test]]\ntarget = \"x\"\ntest = \"t\"\n"),
        pair("x")
    );
    assert_eq!(
        pairs_the_script_reads("[[test]]\ntest = \"t\"\ntarget = \"x\"\n"),
        pair("")
    );
}

#[test]
fn tree_invariant_roster_resolves() {
    let root = common::repo_root();
    let path = root.join(ROSTER);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let roster: Roster =
        toml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
    let mut problems = Vec::new();

    if roster.schema != "tree-invariant-tests/v1" {
        problems.push(format!("unknown schema `{}`", roster.schema));
    }

    let mut seen = BTreeSet::new();
    for entry in &roster.test {
        let name = format!("{}::{}", entry.target, entry.test);
        if !seen.insert(name.clone()) {
            problems.push(format!("{name}: listed twice"));
        }
        let verdict = std::fs::read_to_string(root.join(&entry.source))
            .map_err(|e| format!("cannot read `{}`: {e}", entry.source))
            .and_then(|source| check_entry(entry, &source));
        if let Err(why) = verdict {
            problems.push(format!("{name}: {why} ({})", entry.source));
        }
    }

    // The script reads the file with awk, not a TOML parser. An entry its line
    // rules miss (reordered keys, other quoting) would silently never run.
    let parsed: Vec<_> = roster
        .test
        .iter()
        .map(|t| (t.target.clone(), t.test.clone()))
        .collect();
    let read = pairs_the_script_reads(&text);
    if read != parsed {
        problems.push(format!(
            "scripts/dry-candidate-check.sh reads other entries than the file declares; write \
             `target = \"…\"` then `test = \"…\"`, each on its own line. Missed: {:?}",
            parsed
                .iter()
                .filter(|p| !read.contains(p))
                .collect::<Vec<_>>()
        ));
    }

    // Every class is either populated or recorded as empty, never both.
    let used: BTreeSet<&str> = roster.test.iter().map(|t| t.class.as_str()).collect();
    let empty: BTreeSet<&str> = roster
        .empty_class
        .iter()
        .map(|c| c.class.as_str())
        .collect();
    for class in used.union(&empty) {
        if !roster.classes.contains(*class) {
            problems.push(format!("class `{class}` is not in `classes`"));
        }
    }
    for class in &roster.classes {
        if used.contains(class.as_str()) == empty.contains(class.as_str()) {
            problems.push(format!(
                "class `{class}` must have either tests or one [[empty_class]] record"
            ));
        }
    }
    for c in &roster.empty_class {
        if c.reason.trim().is_empty() {
            problems.push(format!("empty class `{}` gives no reason", c.class));
        }
    }

    assert!(
        problems.is_empty(),
        "{ROSTER} is out of step with the tree. A renamed or moved test needs its entry \
         updated; a deleted one needs its entry removed:\n  {}",
        problems.join("\n  ")
    );
}

#[test]
fn an_entry_that_names_no_runnable_test_is_refused() {
    let source = "#[test]\nfn top() {}\n\
                  fn helper() {}\n\
                  mod tests {\n #[test]\n fn inner() {}\n #[test]\n #[ignore = \"slow\"]\n fn slow() {}\n}\n";
    let check = |target: &str, test: &str, file: &str| {
        check_entry(
            &Entry {
                target: target.into(),
                test: test.into(),
                class: "census".into(),
                source: file.into(),
            },
            source,
        )
    };
    let nested = "src-tauri/src/session/x.rs";
    assert_eq!(
        check("qontinui-runner", "session::x::tests::inner", nested),
        Ok(())
    );
    assert_eq!(check("qontinui-runner", "session::x::top", nested), Ok(()));
    assert_eq!(
        check("qontinui_runner_lib", "top", "src-tauri/src/lib.rs"),
        Ok(())
    );
    assert_eq!(
        check("x", "top", "crates/runner-repo-tests/tests/x.rs"),
        Ok(())
    );
    for (target, test, file) in [
        // Renamed, moved, a plain fn, ignored, and the wrong target.
        ("qontinui-runner", "session::x::tests::renamed", nested),
        ("qontinui-runner", "session::x::inner", nested),
        ("qontinui-runner", "session::x::helper", nested),
        ("qontinui-runner", "session::x::tests::slow", nested),
        ("y", "top", "crates/runner-repo-tests/tests/x.rs"),
        ("qontinui-runner", "top", "src-tauri/src/lib.rs"),
    ] {
        assert!(
            check(target, test, file).is_err(),
            "{target}::{test} in {file} must be refused"
        );
    }
}
