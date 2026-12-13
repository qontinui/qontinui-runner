//! Pins the layout plan 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests
//! Phase 4 created: the runner's integration tests live HERE, not in
//! `src-tauri/tests/`, and every one of them roots its paths at the package's
//! one helper (`tests/common/mod.rs`).
//!
//! 1. `the_runner_package_has_no_integration_tests` — while the
//!    `qontinui-runner` package has ANY integration test target, cargo builds
//!    its non-test bins for `cargo test --no-run` — the compile the move
//!    removed. A `.rs` file put
//!    back under `src-tauri/tests/`, or a `[[test]]` table added to
//!    `src-tauri/Cargo.toml`, brings it back silently: the build still goes
//!    green, only slower. This test makes it red instead.
//! 2. `no_test_reads_a_path_relative_to_the_working_directory` — CI runs these
//!    test binaries after `cd src-tauri`, while a local
//!    `cargo test -p runner-repo-tests` runs them from `crates/runner-repo-tests`.
//!    A path that depends on the working directory therefore resolves to two
//!    different files on the two lanes. Every `.rs` file in this package's
//!    `tests/` (including `common/`) is scanned for `env::current_dir` and for
//!    a filesystem call handed a bare relative string literal.

mod common;

use std::path::{Path, PathBuf};

fn rs_files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rs_files_under(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn the_runner_package_has_no_integration_tests() {
    let runner = common::runner_src_tauri();

    let mut stray = Vec::new();
    rs_files_under(&runner.join("tests"), &mut stray);
    assert!(
        stray.is_empty(),
        "src-tauri/tests/ holds .rs files again: {:?}. While the qontinui-runner package has \
         any integration test, `cargo test --no-run` compiles and links its non-test bins too. \
         Put the test in crates/runner-repo-tests/tests/ \
         and root its paths with `mod common;` (plan \
         2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests, Phase 4).",
        stray
            .iter()
            .map(|p| common::repo_rel(p))
            .collect::<Vec<_>>()
    );

    let manifest_path = runner.join("Cargo.toml");
    let manifest = std::fs::read_to_string(&manifest_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", manifest_path.display()));
    let value: toml::Value = toml::from_str(&manifest)
        .unwrap_or_else(|e| panic!("parse {}: {e}", manifest_path.display()));
    assert!(
        value.get("test").is_none(),
        "src-tauri/Cargo.toml declares a [[test]] target; that brings the non-test bin compile \
         back into `cargo test --no-run -p qontinui-runner`. Put the test in \
         crates/runner-repo-tests/tests/ instead."
    );
}

/// Filesystem calls that, given a relative string literal, resolve it against
/// the process's working directory.
const FS_CALLS: [&str; 12] = [
    "read_to_string(",
    "read_dir(",
    "fs::read(",
    "fs::write(",
    "fs::metadata(",
    "File::open(",
    "File::create(",
    "create_dir_all(",
    "remove_file(",
    "remove_dir_all(",
    "canonicalize(",
    ".current_dir(",
];

/// `Path::new("rel")` / `PathBuf::from("rel")` immediately probed on disk.
const PROBES: [&str; 4] = [".exists()", ".is_file()", ".is_dir()", ".metadata()"];

/// The code part of a line: `//` comments removed (a `//` inside a string
/// literal is kept — good enough for this tree, whose literals with `//` are
/// URLs, which never follow one of the calls above).
fn code_of(line: &str) -> &str {
    let mut in_str = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_str => i += 1,
            b'"' => in_str = !in_str,
            b'/' if !in_str && bytes.get(i + 1) == Some(&b'/') => {
                return line.get(..i).unwrap_or(line);
            }
            _ => {}
        }
        i += 1;
    }
    line
}

/// If `rest` begins (after whitespace) with a string literal, that literal's
/// body and the text after its closing quote.
fn literal_after(rest: &str) -> Option<(&str, &str)> {
    let body = rest.trim_start().strip_prefix('"')?;
    let end = body.find('"')?;
    Some((body.get(..end)?, body.get(end + 1..).unwrap_or("")))
}

/// A literal that names a location independent of the working directory.
fn is_rooted(lit: &str) -> bool {
    lit.starts_with('/')
        || lit.starts_with('\\')
        || lit.get(1..3) == Some(":\\")
        || lit.get(1..3) == Some(":/")
}

/// The offending spans in one file's text, as `line: code` strings.
fn cwd_relative_reads(text: &str) -> Vec<String> {
    let mut hits = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let code = code_of(raw);
        if code.trim_start().starts_with("//") {
            continue;
        }
        if code.contains("env::current_dir") {
            hits.push(format!("{}: {}", n + 1, raw.trim()));
            continue;
        }
        let mut flagged = false;
        for call in FS_CALLS {
            let mut from = 0;
            while let Some(pos) = code.get(from..).and_then(|s| s.find(call)) {
                let after = from + pos + call.len();
                if let Some((lit, _)) = code.get(after..).and_then(literal_after) {
                    if !is_rooted(lit) {
                        flagged = true;
                    }
                }
                from = after;
            }
        }
        for ctor in ["Path::new(", "PathBuf::from("] {
            let mut from = 0;
            while let Some(pos) = code.get(from..).and_then(|s| s.find(ctor)) {
                let after = from + pos + ctor.len();
                if let Some((lit, tail)) = code.get(after..).and_then(literal_after) {
                    // `ctor("lit")` probed on disk by the very same expression.
                    let tail = tail.trim_start();
                    let tail = tail.strip_prefix(')').unwrap_or(tail);
                    if !is_rooted(lit) && PROBES.iter().any(|p| tail.starts_with(p)) {
                        flagged = true;
                    }
                }
                from = after;
            }
        }
        if flagged {
            hits.push(format!("{}: {}", n + 1, raw.trim()));
        }
    }
    hits
}

#[test]
fn no_test_reads_a_path_relative_to_the_working_directory() {
    let tests_dir = common::package_dir().join("tests");
    let mut files = Vec::new();
    rs_files_under(&tests_dir, &mut files);
    files.sort();
    // Vacuity floor: the move brought 25 test files plus `common/mod.rs`.
    assert!(
        files.len() >= 20,
        "scanned only {} files under {} — the walk lost the tree",
        files.len(),
        tests_dir.display()
    );

    let this_file = Path::new(file!())
        .file_name()
        .expect("file!() names a file")
        .to_owned();
    let mut offenders = Vec::new();
    for path in &files {
        // This file spells every needle in its own tables and fixtures.
        if path.file_name() == Some(this_file.as_os_str()) {
            continue;
        }
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        for hit in cwd_relative_reads(&text) {
            offenders.push(format!("{}:{hit}", common::repo_rel(path)));
        }
    }
    assert!(
        offenders.is_empty(),
        "these lines resolve a path against the process's working directory, which is \
         src-tauri/ in CI and crates/runner-repo-tests/ locally; root them with \
         `common::runner_src_tauri()` / `common::repo_root()` / `common::package_dir()` \
         instead:\n  {}",
        offenders.join("\n  ")
    );
}

/// The detector itself: each shape it exists for is caught, and the rooted /
/// non-filesystem shapes in this tree are not.
#[test]
fn the_cwd_detector_catches_what_it_names() {
    for bad in [
        "let d = std::env::current_dir().unwrap();",
        "let s = std::fs::read_to_string(\"src/main.rs\").unwrap();",
        "let s = fs::read_to_string(\"../docs/x.md\");",
        "for e in std::fs::read_dir(\"src\") {}",
        "let f = File::open(\"Cargo.toml\");",
        "if Path::new(\"src/lib.rs\").exists() {}",
        "if PathBuf::from(\"target/debug\").is_dir() {}",
        "Command::new(\"git\").current_dir(\"src-tauri\");",
    ] {
        assert_eq!(cwd_relative_reads(bad).len(), 1, "missed: {bad}");
    }
    for ok in [
        "let s = std::fs::read_to_string(&path).unwrap();",
        "let f = std::fs::File::open(\"/dev/null\").unwrap();",
        "let p = common::runner_src_tauri().join(\"src/main.rs\");",
        "f.ends_with(Path::new(\"accessibility\").join(\"query\"))",
        "set.contains(&PathBuf::from(\"src/peer/one_line_tests.rs\"))",
        "Command::new(\"git\").current_dir(repo);",
        "// std::fs::read_to_string(\"src/main.rs\") in a comment",
    ] {
        assert!(cwd_relative_reads(ok).is_empty(), "false positive: {ok}");
    }
}

/// `common::runner_bin` must FAIL on a bin that is not a build of this tree's
/// current source — a stale bin left in a shared target dir by an earlier
/// build, or a peer worktree's — and must NOT fail on an edit cargo does not
/// rebuild that bin for. Exercised on files this test owns, with mtimes it
/// sets, so it holds whatever state the real target dir is in.
#[test]
fn runner_bin_freshness_follows_the_bins_own_dep_info() {
    use std::time::{Duration, SystemTime};
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(tree.join("src")).unwrap();
    let bin_dir = dir.path().join("debug");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("mock_claude_cli");
    let listed = tree.join("src").join("lib with space.rs");
    let unlisted = tree.join("src").join("only_under_cfg_test.rs");
    for path in [&bin, &listed, &unlisted] {
        std::fs::write(path, b"x").unwrap();
    }
    let escape = |p: &Path| p.display().to_string().replace(' ', "\\ ");
    let dep_info = common::dep_info_path(&bin, "mock_claude_cli");
    assert_eq!(dep_info, bin_dir.join("mock_claude_cli.d"));
    std::fs::write(
        &dep_info,
        format!(
            // `absent.rs` stands for an optional build-script input
            // (`rerun-if-changed` on a file that may not exist): skipped.
            "{}: {} {}\n\n{}:\n",
            bin.display(),
            escape(&listed),
            escape(&tree.join("src").join("absent.rs")),
            escape(&listed)
        ),
    )
    .unwrap();
    let set = |path: &Path, at: SystemTime| {
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|f| f.set_modified(at))
            .unwrap_or_else(|e| panic!("set mtime of {}: {e}", path.display()));
    };
    let now = SystemTime::now();
    let hour = Duration::from_secs(3600);
    let check = |name: &str| common::check_bin_fresh(name, &bin, &tree);

    // Built after every file it lists: fresh.
    set(&listed, now - hour);
    set(&unlisted, now - hour);
    set(&bin, now);
    check("mock_claude_cli").expect("a bin newer than its dep-info files is fresh");

    // A file the bin was NOT built from (a #[cfg(test)] module, main.rs,
    // another src/bin) is edited: cargo does not rebuild this bin for it, so
    // it must stay fresh.
    set(&unlisted, now + hour);
    check("mock_claude_cli").expect("an edit outside the bin's dep-info is not staleness");

    // A file it WAS built from is edited: stale, and the rebuild is named.
    set(&listed, now + hour);
    let err = check("mock_claude_cli").expect_err("an edited dep-info file is staleness");
    assert!(err.contains("STALE"), "{err}");
    assert!(err.contains("lib with space.rs"), "names the file: {err}");
    assert!(
        err.contains(common::BUILD_BINS_COMMAND),
        "names the rebuild: {err}"
    );
    set(&listed, now - hour);

    // A bin built from another checkout (nothing it lists is under this tree).
    let other = dir.path().join("other-tree");
    std::fs::create_dir_all(&other).unwrap();
    let err = common::check_bin_fresh("mock_claude_cli", &bin, &other).unwrap_err();
    assert!(err.contains("another"), "{err}");

    // A bin CI does not pre-build names its own command.
    let specs = bin_dir.join("qontinui_specs");
    std::fs::write(&specs, b"x").unwrap();
    let err = common::check_bin_fresh("qontinui_specs", &specs, &tree).unwrap_err();
    assert!(
        err.contains("cargo build -p qontinui-runner --bin qontinui_specs"),
        "{err}"
    );

    // No dep-info at all: what the bin was built from is unknown — fail.
    std::fs::remove_file(&dep_info).unwrap();
    let err = check("mock_claude_cli").expect_err("a missing dep-info is not freshness");
    assert!(err.contains("dep-info"), "{err}");
    assert!(err.contains(common::BUILD_BINS_COMMAND), "{err}");
}

/// The dep-info parser reads cargo's real shape: a drive-letter target, `\ `
/// escapes, Windows separators, relative deps, and the trailing `dep:` rules.
#[test]
fn the_dep_info_parser_reads_cargos_shape() {
    let base = Path::new("/ws");
    let deps = common::parse_dep_info(
        "D:/t/debug\\mock_claude_cli.exe: D:\\a\\src\\lib.rs src-tauri\\src\\x.rs /p/a\\ b.rs\n\nD:\\a\\src\\lib.rs:\n",
        base,
    )
    .unwrap();
    let shown: Vec<String> = deps.iter().map(|p| p.display().to_string()).collect();
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert!(
        shown[0].ends_with("lib.rs") && shown[0].contains("a"),
        "{shown:?}"
    );
    assert!(shown[2].ends_with("a b.rs"), "{shown:?}");
    assert!(common::parse_dep_info("no rule here", base).is_err());
}
