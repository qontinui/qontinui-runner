//! Pins the layout plan 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests
//! Phase 4 created: the runner's integration tests live in
//! `crates/runner-repo-tests`, not in
//! `src-tauri/tests/`, and every one of them roots its paths at the one
//! shared helper (`crates/runner-repo-tests/tests/common/mod.rs`). Since plan
//! 2026-12-06-runner-candidate-ci-runs-its-long-suites-before-its-cheap-checks-so-a-red-candidate-holds-the-lane-longer
//! Phase 2 the source-scanning guards are a second package,
//! `crates/runner-repo-lints` (this one), which must never depend on the
//! runner; the checks below cover both.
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
//!    different files on the two lanes. Every `.rs` file in either package's
//!    `tests/` (including `common/`) is scanned for `env::current_dir` and for
//!    a filesystem call handed a bare relative string literal.
//! 3. `every_guard_is_compiled_and_every_other_target_is_listed` — Phase 5
//!    folded the source-scanning guards into the one `repo_lints` binary. A
//!    file there with no `mod` line in `main.rs` is never compiled, so its
//!    guard is silently gone; a new top-level file or `<dir>/main.rs` in `tests/`
//!    is one more binary to link on every platform. Both are red here instead.

use crate::common;

use std::path::{Path, PathBuf};

/// `crates/runner-repo-tests`, the package whose tests may use runner code.
fn repo_tests_dir() -> PathBuf {
    common::repo_root().join("crates/runner-repo-tests")
}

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
         Put a guard that only reads repository text in \
         crates/runner-repo-lints/tests/repo_lints/ (`use crate::common;` and a `mod` line in its \
         main.rs), and any other test in crates/runner-repo-tests/tests/ (`mod common;` and a \
         SEPARATE_TARGETS entry) (plan \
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
    let mut files = Vec::new();
    for tests_dir in [
        common::package_dir().join("tests"),
        repo_tests_dir().join("tests"),
    ] {
        let before = files.len();
        rs_files_under(&tests_dir, &mut files);
        assert!(
            files.len() > before,
            "found no .rs file under {}",
            tests_dir.display()
        );
    }
    files.sort();
    // Vacuity floor: the move brought 25 test files plus `common/mod.rs`.
    assert!(
        files.len() >= 20,
        "scanned only {} files — the walk lost the tree",
        files.len()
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
         src-tauri/ in CI and the package's own directory locally; root them with \
         `common::runner_src_tauri()` / `common::repo_root()` / `common::package_dir()` \
         instead:\n  {}",
        offenders.join("\n  ")
    );
}

/// The test targets of `crates/runner-repo-tests`, each with why it is NOT a
/// `repo_lints` guard.
const SEPARATE_TARGETS: [(&str, &str); 8] = [
    (
        "arena_cap_holds",
        "links the runner lib and re-executes itself",
    ),
    (
        "cli_probes",
        "executes a runner bin; its ignored tests drive a live CLI",
    ),
    (
        "coord_schema_authorship",
        "a policy-pinned invariant; its own binary keeps its result row unambiguous",
    ),
    ("interactive_session_test", "executes a runner bin"),
    (
        "knowledge_acquisition_integration",
        "its ignored tests call external services over HTTP",
    ),
    (
        "portable_pty_exec_failure_reports",
        "unix-only; forks through a PTY",
    ),
    (
        "qontinui_pr_plan_phase_declaration",
        "links the runner lib and executes a runner bin",
    ),
    (
        "qontinui_specs",
        "links the runner lib and executes a runner bin",
    ),
];

/// The modules a `main.rs` compiles unconditionally: its `mod <name>;` lines,
/// except one under an attribute (a `#[cfg(..)]` can remove it) and everything
/// after a block comment opens (it may be commented out).
pub(crate) fn declared_modules(main_rs: &str) -> Vec<&str> {
    let code = main_rs.split("/*").next().unwrap_or(main_rs);
    let mut under_attribute = false;
    let mut found = Vec::new();
    for line in code.lines().map(str::trim) {
        if line.starts_with("#[") {
            under_attribute = true;
        } else if !line.is_empty() && !line.starts_with("//") {
            if let Some(name) = line.strip_prefix("mod ").and_then(|l| l.strip_suffix(';')) {
                if !under_attribute {
                    found.push(name);
                }
            }
            // An attribute can span lines, so only the end of an item clears it.
            if line.ends_with([';', '}']) {
                under_attribute = false;
            }
        }
    }
    found
}

/// The `.rs` file stems directly in `dir`, sorted.
fn rs_stems_in(dir: &Path) -> Vec<String> {
    let mut stems: Vec<String> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("rs"))
        .map(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .expect("test file names are UTF-8")
                .to_owned()
        })
        .collect();
    stems.sort();
    stems
}

/// The directories directly in `dir`.
fn subdirs_of(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .filter(|p| p.is_dir())
        .collect()
}

#[test]
fn every_guard_is_compiled_and_every_other_target_is_listed() {
    let lints_dir = common::package_dir().join("tests");
    let tests_dir = repo_tests_dir().join("tests");

    let lints = lints_dir.join("repo_lints");
    let main_path = lints.join("main.rs");
    let main_rs = std::fs::read_to_string(&main_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", main_path.display()));
    let mut declared = declared_modules(&main_rs);
    declared.sort_unstable();
    let mut files = rs_stems_in(&lints);
    files.retain(|f| f != "main");
    assert_eq!(
        files,
        declared,
        "the files in {} (left) and the `mod` lines in its main.rs (right) differ; a file with \
         no `mod` line is never compiled, so its guard does not run",
        lints.display()
    );
    // `rs_stems_in` lists direct files only, so a guard one level down would be
    // neither compiled nor reported.
    assert_eq!(
        subdirs_of(&lints),
        Vec::<PathBuf>::new(),
        "{} holds a subdirectory; a guard in it can go uncompiled unnoticed",
        lints.display()
    );
    let mut uncompiled: Vec<String> = subdirs_of(&tests_dir)
        .iter()
        .chain(&subdirs_of(&lints_dir))
        .filter(|p| !p.join("main.rs").is_file())
        .map(|p| common::repo_rel(p))
        .collect();
    uncompiled.sort();
    assert_eq!(
        uncompiled,
        [
            "crates/runner-repo-lints/tests/fixtures",
            "crates/runner-repo-tests/tests/common",
        ],
        "cargo builds no test target from a tests/<dir>/ without a main.rs, so a test in one \
         does not run"
    );
    // A file-level cfg compiles the file out while its `mod` line still counts.
    let mut lint_files = Vec::new();
    rs_files_under(&lints, &mut lint_files);
    for path in &lint_files {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        assert!(
            !text.lines().any(|l| l.trim_start().starts_with("#![cfg")),
            "{} has a file-level cfg, which removes its guards on some platforms",
            common::repo_rel(path)
        );
    }

    for package in [common::package_dir(), repo_tests_dir()] {
        let manifest_path = package.join("Cargo.toml");
        assert!(
            read_manifest(&manifest_path).get("test").is_none(),
            "{} declares a [[test]] target, which this check cannot see in tests/",
            manifest_path.display()
        );
    }

    // Cargo builds one binary per top-level file and per `<dir>/main.rs`.
    let mut targets = rs_stems_in(&tests_dir);
    targets.extend(
        subdirs_of(&tests_dir)
            .into_iter()
            .filter(|p| p.join("main.rs").is_file())
            .map(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .expect("test directory names are UTF-8")
                    .to_owned()
            }),
    );
    targets.sort();
    let listed: Vec<&str> = SEPARATE_TARGETS.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        targets,
        listed,
        "the test targets in {} (left) and SEPARATE_TARGETS (right) differ. \
         Each such file or `<dir>/main.rs` is one more binary to link on every platform. A guard \
         that only reads repository text goes in crates/runner-repo-lints/tests/repo_lints/ with a `mod` line in its \
         main.rs; a test that needs its own binary is added to SEPARATE_TARGETS, sorted, with \
         the reason",
        tests_dir.display()
    );
}

fn read_manifest(path: &Path) -> toml::Value {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    toml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// Every dependency table of a manifest: the three kinds, and the same three
/// under each `[target.<cfg>]`.
fn dependency_tables(manifest: &toml::Value) -> Vec<&toml::Table> {
    const KINDS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    let targets = manifest
        .get("target")
        .and_then(|t| t.as_table())
        .into_iter()
        .flat_map(|t| t.values());
    std::iter::once(manifest)
        .chain(targets)
        .flat_map(|scope| KINDS.iter().filter_map(|k| scope.get(k)?.as_table()))
        .collect()
}

/// Why `manifest` may not be the lint package's, one line per offender. Cargo
/// builds every dev-dependency of a package for any of its test targets, so ONE
/// path into this repo can bring the runner's whole graph into the
/// `repo-invariants` job. An in-repo path is refused outright rather than
/// followed: no guard needs one, and the check then holds however deep the
/// dependency reaches.
fn runner_reaching_dependencies(manifest: &toml::Value) -> Vec<String> {
    let mut found = Vec::new();
    for table in dependency_tables(manifest) {
        for (name, spec) in table {
            let package = spec.get("package").and_then(|p| p.as_str()).unwrap_or(name);
            let path = spec.get("path").and_then(|p| p.as_str()).unwrap_or("");
            if package == "qontinui-runner" {
                found.push(format!("{name}: is the runner package"));
            } else if spec.get("workspace").is_some() {
                found.push(format!(
                    "{name}: is inherited, so its path is not visible here"
                ));
            } else if !path.is_empty() && !path.starts_with("../../../qontinui-schemas/") {
                found.push(format!("{name}: path {path} is inside this repo"));
            }
        }
    }
    found
}

/// Plan `2026-12-06-runner-candidate-ci-runs-its-long-suites-before-its-cheap-checks-so-a-red-candidate-holds-the-lane-longer`
/// D2(b): the guards stay cheap only while their package builds no runner code.
#[test]
fn the_lint_package_never_depends_on_the_runner() {
    let path = common::package_dir().join("Cargo.toml");
    let manifest = read_manifest(&path);
    assert!(
        !dependency_tables(&manifest).is_empty(),
        "read no dependency table from {}",
        path.display()
    );
    assert_eq!(
        runner_reaching_dependencies(&manifest),
        Vec::<String>::new(),
        "crates/runner-repo-lints must not reach the runner: ci.yml's `repo-invariants` job \
         would compile it, and a broken invariant would report as late as before. A test that \
         needs runner code belongs in crates/runner-repo-tests"
    );

    for bad in [
        "[dev-dependencies]\nqontinui-runner = { path = \"../../src-tauri\" }",
        "[dependencies]\nr = { package = \"qontinui-runner\", version = \"1\" }",
        "[dev-dependencies]\nlib = { path = \"../../src-tauri/clorinde\" }",
        "[dev-dependencies]\nrunner-repo-tests = { path = \"../runner-repo-tests\" }",
        "[target.'cfg(unix)'.dev-dependencies]\nx = { path = \"../runner-stats\" }",
        "[build-dependencies]\ny = { workspace = true }",
    ] {
        let manifest: toml::Value = toml::from_str(bad).expect("fixture parses");
        assert_eq!(
            runner_reaching_dependencies(&manifest).len(),
            1,
            "missed: {bad}"
        );
    }
}

#[test]
fn only_an_unconditional_mod_line_counts_as_declared() {
    assert_eq!(
        declared_modules(
            "#[path = \"../common/mod.rs\"]\nmod common;\n// mod gone;\nmod kept;\n\
             #[cfg(windows)]\n// why\nmod one_platform;\n\
             #[cfg(any(\nwindows,\ntarget_os = \"macos\"\n))]\nmod two_platforms;\nmod also_kept;\n/*\nmod hidden;\n*/\n"
        ),
        ["kept", "also_kept"]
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
    assert!(!common::PREBUILT_BINS.contains(&"not_prebuilt"));
    let other_bin = bin_dir.join("not_prebuilt");
    std::fs::write(&other_bin, b"x").unwrap();
    let err = common::check_bin_fresh("not_prebuilt", &other_bin, &tree).unwrap_err();
    assert!(
        err.contains("cargo build -p qontinui-runner --bin not_prebuilt"),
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
    // Per platform, so each dep is an absolute path THERE, plus one relative.
    let (base, abs, rel, spaced, spaced_want) = if cfg!(windows) {
        (
            r"D:\ws",
            r"D:\a\src\lib.rs",
            r"src-tauri\src\x.rs",
            r"D:\p\a\ b.rs",
            r"D:\p\a b.rs",
        )
    } else {
        (
            "/ws",
            "/a/src/lib.rs",
            "src-tauri/src/x.rs",
            r"/p/a\ b.rs",
            "/p/a b.rs",
        )
    };
    let base = Path::new(base);
    let want = vec![
        PathBuf::from(abs),
        base.join(rel),
        PathBuf::from(spaced_want),
    ];
    assert!(
        want[1].starts_with(base),
        "a relative dep resolves under the base"
    );

    // One line, with the trailing per-dep rules cargo appends.
    let one_line = format!("D:/t/debug/mock_claude_cli.exe: {abs} {rel} {spaced}\n\n{abs}:\n");
    assert_eq!(common::parse_dep_info(&one_line, base).unwrap(), want);

    // The same rule continued over lines with a trailing `\`: joined, not cut.
    let continued =
        format!("D:/t/debug/mock_claude_cli.exe: {abs} \\\n {rel} \\\n {spaced}\n\n{abs}:\n");
    assert_eq!(common::parse_dep_info(&continued, base).unwrap(), want);

    // A file ending mid-continuation is an error, never a shorter list.
    let cut = format!("D:/t/debug/mock_claude_cli.exe: {abs} \\");
    assert!(common::parse_dep_info(&cut, base).is_err());
    assert!(common::parse_dep_info("no rule here", base).is_err());
}

/// A directory listed in the dep-info (`src-tauri/capabilities`, `../dist`)
/// counts as its newest FILE, recursively, as cargo scans it — not as the
/// directory's own mtime.
#[test]
fn a_directory_dep_counts_as_its_newest_file() {
    use std::time::{Duration, SystemTime};
    let dir = tempfile::tempdir().expect("tempdir");
    let nested = dir.path().join("a").join("b");
    std::fs::create_dir_all(&nested).unwrap();
    let deep = nested.join("deep.json");
    std::fs::write(&deep, b"{}").unwrap();
    let t = SystemTime::now() + Duration::from_secs(7200);
    std::fs::File::options()
        .write(true)
        .open(&deep)
        .and_then(|f| f.set_modified(t))
        .unwrap();
    assert_eq!(common::newest_mtime(dir.path()).unwrap(), Some(t));
    assert_eq!(
        common::newest_mtime(&dir.path().join("absent")).unwrap(),
        None,
        "a missing path is None (skipped), not an error"
    );
}

/// The same checkout spelled through a link is not "another checkout".
#[test]
fn a_linked_spelling_of_this_tree_is_still_this_tree() {
    let dir = tempfile::tempdir().expect("tempdir");
    let real = dir.path().join("real");
    std::fs::create_dir_all(real.join("src")).unwrap();
    std::fs::write(real.join("src").join("lib.rs"), b"x").unwrap();
    let link = dir.path().join("link");
    #[cfg(windows)]
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&real)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(&real, &link).is_ok();
    assert!(
        made,
        "could not create a link to exercise the canonical arm"
    );
    let dep = link.join("src").join("lib.rs");
    assert!(
        common::path_is_under(&dep, &real),
        "a dep spelled through a link to this tree must count as this tree"
    );
    assert!(common::path_is_under(
        &real.join("src").join("lib.rs"),
        &real
    ));
    assert!(!common::path_is_under(&dep, &dir.path().join("elsewhere")));
    // Remove the link by itself before the tempdir's recursive delete.
    #[cfg(windows)]
    std::fs::remove_dir(&link).unwrap();
    #[cfg(unix)]
    std::fs::remove_file(&link).unwrap();
}
