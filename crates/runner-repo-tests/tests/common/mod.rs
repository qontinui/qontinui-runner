//! The ONE path root for every test in this package and in
//! `crates/runner-repo-lints`, whose `repo_lints/main.rs` includes this file by path.
//!
//! These tests moved out of `src-tauri/tests/` (plan
//! 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests, Phase 4).
//! They are run from two different working directories: CI's run half
//! executes each recovered test binary after `cd src-tauri`, while a local
//! `cargo test -p runner-repo-tests` runs them from `crates/runner-repo-tests`.
//! So no test may read a path relative to the process's working directory —
//! every path is rooted here, at `CARGO_MANIFEST_DIR`, which is baked in at
//! compile time. `repo_tests_layout.rs` pins that no test file uses
//! `std::env::current_dir` or a bare relative path.
//!
//! Each separate test target that needs it includes this module with `mod common;`, and
//! `crates/runner-repo-lints/tests/repo_lints/main.rs` includes it once for all its guards. Each uses a subset
//! of it; `dead_code` is allowed workspace-wide, so the unused rest is silent.

use std::path::{Path, PathBuf};

/// The including package's own directory: `crates/runner-repo-tests`, or
/// `crates/runner-repo-lints` when that package's guards include this file.
pub fn package_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The repository root (the workspace root that holds `Cargo.lock`,
/// `package.json` and `.github/`).
///
/// Resolved LEXICALLY — two `parent()` steps up from `CARGO_MANIFEST_DIR` —
/// rather than with `canonicalize`: on Windows `canonicalize` returns a
/// `\\?\` verbatim path, under which the OS no longer translates `/`, so a
/// later `.join("src/main.rs")` would name a file that does not open. The
/// result is still absolute and free of `..`, which is what canonicalizing
/// was for.
pub fn repo_root() -> PathBuf {
    package_dir()
        .parent()
        .and_then(Path::parent)
        .expect("the including package always sits two levels below the repo root")
        .to_path_buf()
}

/// `src-tauri/`, the `qontinui-runner` package — what most of these guards
/// scan.
pub fn runner_src_tauri() -> PathBuf {
    let dir = repo_root().join("src-tauri");
    assert!(
        dir.join("Cargo.toml").is_file(),
        "runner package not found at {}",
        dir.display()
    );
    dir
}

/// The environment variable CI exports after building the runner bins the
/// tests execute (`mock_claude_cli`, `qontinui-pr`, `qontinui_specs`) in the same cargo
/// invocation that builds the test binaries. `CARGO_BIN_EXE_*` is set
/// only for a test's OWN package, so a test here cannot use it for a runner
/// bin.
pub const TEST_BIN_DIR_ENV: &str = "QONTINUI_TEST_BIN_DIR";

/// The directory runner bins are resolved from, and the reason it was picked:
/// `$QONTINUI_TEST_BIN_DIR`, else `$CARGO_TARGET_DIR/debug`, else
/// `<workspace>/target/debug`.
pub fn test_bin_dir() -> (PathBuf, &'static str) {
    if let Some(dir) = std::env::var_os(TEST_BIN_DIR_ENV).filter(|v| !v.is_empty()) {
        return (PathBuf::from(dir), "QONTINUI_TEST_BIN_DIR");
    }
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(dir);
        // cargo resolves a relative CARGO_TARGET_DIR against the cwd of the
        // cargo INVOCATION, which this test process cannot know (CI builds
        // from src-tauri, a local run may build from anywhere). Guessing a
        // base would look in the wrong place, so refuse rather than guess.
        assert!(
            dir.is_absolute(),
            "CARGO_TARGET_DIR={} is relative, so the runner bins' directory \
             depends on where cargo was invoked; set it to an absolute path, or \
             set {TEST_BIN_DIR_ENV} to the directory holding the built bins",
            dir.display()
        );
        return (dir.join("debug"), "CARGO_TARGET_DIR/debug");
    }
    (
        repo_root().join("target").join("debug"),
        "<workspace>/target/debug",
    )
}

/// The file name of bin `name` on this platform.
pub fn bin_file_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// The runner bins CI builds with the test binaries, because a test that runs
/// on every PR executes them. `qontinui_specs` is among them since its tests
/// stopped being `#[ignore]`d (each takes an embedded test database); a bin
/// outside this list gets its own command from [`build_command_for`].
pub const PREBUILT_BINS: [&str; 3] = ["mock_claude_cli", "qontinui-pr", "qontinui_specs"];

/// The command that builds every bin in [`PREBUILT_BINS`]. Named in every
/// failure [`runner_bin`] raises for one of them, so the remedy is one
/// copy-paste. A plain build: run on its own, `--tests` would add a full test
/// build, while CI's build half already builds these bins in its one
/// `cargo build --tests` invocation.
pub const BUILD_BINS_COMMAND: &str =
    "cargo build -p qontinui-runner --bin mock_claude_cli --bin qontinui-pr --bin qontinui_specs";

/// The build command to name when runner bin `name` is missing or stale:
/// [`BUILD_BINS_COMMAND`] for a pre-built bin, else the same shape for `name`
/// alone.
pub fn build_command_for(name: &str) -> String {
    if PREBUILT_BINS.contains(&name) {
        BUILD_BINS_COMMAND.to_string()
    } else {
        format!("cargo build -p qontinui-runner --bin {name}")
    }
}

/// The dep-info file cargo writes beside an uplifted bin:
/// `<bin dir>/<name>.d`, with no `.exe` even on Windows. It lists exactly the
/// files that bin was built from — its own source, the runner lib's, every
/// local path dependency's, and the build-script inputs — which is the set
/// cargo itself rebuilds the bin on. A wider set (say every `*.rs` under
/// `src-tauri/src`) would call a bin stale after an edit to a `#[cfg(test)]`
/// module, `main.rs` or another `src/bin`, which cargo does not rebuild it
/// for, so the named rebuild could never clear the failure.
pub fn dep_info_path(bin: &Path, name: &str) -> PathBuf {
    bin.with_file_name(format!("{name}.d"))
}

/// The dependency paths of a Makefile-style dep-info file, as cargo and rustc
/// write it: `TARGET: DEP DEP …` as the first rule, with a space inside a path
/// escaped as `\ ` (a lone `\` is a Windows path separator, kept as is). A
/// rule continued onto the next line with a trailing `\` is joined first; a
/// file that ends mid-continuation is an error, never a shorter list. The
/// separator after TARGET is the first `: ` — a drive letter's colon is
/// followed by a slash, never a space. A relative dep is relative to `base`.
pub fn parse_dep_info(text: &str, base: &Path) -> Result<Vec<PathBuf>, String> {
    let mut rule = String::new();
    let mut lines = text.lines();
    loop {
        let line = lines
            .next()
            .ok_or_else(|| format!("the first rule never ends: {rule:?}"))?;
        // A trailing `\` continues the rule — unless it is the `\` of an
        // escaped space, which `lines()` cannot end on.
        match line.strip_suffix('\\') {
            Some(head) => {
                rule.push_str(head);
                rule.push(' ');
            }
            None => {
                rule.push_str(line);
                break;
            }
        }
    }
    let (_, deps) = rule
        .split_once(": ")
        .ok_or_else(|| format!("no `TARGET: DEPS` rule on the first line: {rule:?}"))?;
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = deps.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => {
                current.push(' ');
                chars.next();
            }
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    Ok(out
        .into_iter()
        .map(PathBuf::from)
        .map(|p| if p.is_absolute() { p } else { base.join(p) })
        .collect())
}

/// `path` with `/` separators, lowercased on Windows, for prefix comparison.
fn comparable(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

/// `path` canonicalized (links resolved), with Windows' `\\?\` verbatim
/// prefix stripped so it compares with a plain spelling; `None` when it cannot
/// be resolved.
fn canonical(path: &Path) -> Option<String> {
    let resolved = std::fs::canonicalize(path).ok()?;
    let s = resolved.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    Some(comparable(Path::new(s)))
}

/// Whether `dep` lies under directory `tree`: lexically, or — so a symlinked
/// and a real spelling of the same checkout are not read as two checkouts —
/// after canonicalizing both.
pub fn path_is_under(dep: &Path, tree: &Path) -> bool {
    let with_slash = |s: String| s.trim_end_matches('/').to_string() + "/";
    if comparable(dep).starts_with(&with_slash(comparable(tree))) {
        return true;
    }
    match (canonical(dep), canonical(tree)) {
        (Some(d), Some(t)) => d.starts_with(&with_slash(t)),
        _ => false,
    }
}

/// The newest modification time of `path`: its own for a file; for a
/// directory, the newest of every FILE beneath it, recursively — cargo scans
/// a directory dep that way, so the directory's own mtime (which moves when
/// an entry is added or removed) is not what it rebuilds on. `Ok(None)` when
/// `path` does not exist or a directory holds no file; any other error is
/// returned, never skipped.
pub fn newest_mtime(path: &Path) -> std::io::Result<Option<std::time::SystemTime>> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        return meta.modified().map(Some);
    }
    let mut newest = None;
    for entry in std::fs::read_dir(path)? {
        let child = newest_mtime(&entry?.path())?;
        newest = newest.max(child);
    }
    Ok(newest)
}

/// `Err(message)` when runner bin `name` at `bin` cannot be shown to be a
/// build of THIS tree's current source, naming [`build_command_for`] `name`:
/// - its dep-info ([`dep_info_path`]) is missing, unreadable or unparseable;
/// - no file it was built from is under `tree_src` ([`path_is_under`]): the
///   bin is a build of a different checkout — a peer worktree's, in a shared
///   target dir;
/// - a file it was built from (for a directory, any file beneath it) is newer
///   than the bin, or its mtime cannot be read.
///
/// A listed path that does NOT EXIST is skipped: build.rs names optional
/// inputs with `rerun-if-changed` (`dist/build-id.txt` before a frontend
/// build), and no rebuild makes those appear, so failing on one would be a
/// failure the named rebuild could not clear. Only `NotFound` is skipped.
///
/// Split out of [`runner_bin`] so `repo_tests_layout.rs` can exercise it on
/// files it controls.
pub fn check_bin_fresh(name: &str, bin: &Path, tree_src: &Path) -> Result<(), String> {
    let build = build_command_for(name);
    let stale = |why: String| -> String {
        format!(
            "runner bin `{name}` at {} is STALE: {why}. A test would run a build of \
             different source. Rebuild it: `{build}`.",
            bin.display()
        )
    };
    let bin_mtime = std::fs::metadata(bin)
        .and_then(|m| m.modified())
        .map_err(|e| stale(format!("its mtime cannot be read ({e})")))?;
    let dep_info = dep_info_path(bin, name);
    let text = std::fs::read_to_string(&dep_info).map_err(|e| {
        stale(format!(
            "its dep-info {} cannot be read ({e}), so what it was built from is unknown",
            dep_info.display()
        ))
    })?;
    let deps = parse_dep_info(&text, &repo_root()).map_err(|e| {
        stale(format!(
            "its dep-info {} is unparseable: {e}",
            dep_info.display()
        ))
    })?;
    if !deps.iter().any(|d| path_is_under(d, tree_src)) {
        return Err(stale(format!(
            "none of the {} files it was built from is under {} — it is a build of another \
             checkout",
            deps.len(),
            tree_src.display()
        )));
    }
    for dep in &deps {
        let mtime = newest_mtime(dep).map_err(|e| {
            stale(format!(
                "the mtime of {} cannot be read ({e})",
                dep.display()
            ))
        })?;
        let Some(mtime) = mtime else { continue };
        if mtime > bin_mtime {
            let behind = mtime
                .duration_since(bin_mtime)
                .map(|d| d.as_secs())
                .unwrap_or_default();
            return Err(stale(format!(
                "it is {behind}s older than {}, which it was built from",
                repo_rel(dep)
            )));
        }
    }
    Ok(())
}

/// The path of the runner bin `name`, resolved from [`test_bin_dir`].
///
/// PANICS when the bin is not there, or [`check_bin_fresh`] cannot show it is
/// a build of this tree's current source — a test that needs a bin and cannot
/// find a current one must FAIL, never skip, or a green run would prove
/// nothing about this tree. Prints which directory it used, so a wrong pick is
/// visible in the test output.
pub fn runner_bin(name: &str) -> PathBuf {
    let (dir, source) = test_bin_dir();
    let path = dir.join(bin_file_name(name));
    let build = build_command_for(name);
    eprintln!(
        "runner-repo-tests: resolving bin `{name}` from {} (via {source})",
        path.display()
    );
    assert!(
        path.is_file(),
        "runner bin `{name}` not found at {} (resolved via {source}). Build it first: \
         `{build}`, and point {TEST_BIN_DIR_ENV} at the directory holding \
         it if it is not the default target dir.",
        path.display()
    );
    if let Err(message) = check_bin_fresh(name, &path, &runner_src_tauri()) {
        panic!("{message} (resolved via {source})");
    }
    path
}

/// `path` relative to [`repo_root`], with `/` separators, for messages.
pub fn repo_rel(path: &Path) -> String {
    let root = repo_root();
    path.strip_prefix(&root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}
