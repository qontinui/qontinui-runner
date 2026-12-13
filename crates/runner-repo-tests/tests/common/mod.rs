//! The ONE path root for every test in this package.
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
//! Each test binary includes this module with `mod common;` and uses a subset
//! of it; `dead_code` is allowed workspace-wide, so the unused rest is silent.

use std::path::{Path, PathBuf};

/// This package's own directory, `crates/runner-repo-tests`.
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
        .expect("crates/runner-repo-tests always sits two levels below the repo root")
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
/// tests execute (`mock_claude_cli`, `qontinui-pr`) in the same cargo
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
        // A relative CARGO_TARGET_DIR is relative to the workspace root, the
        // directory cargo resolved it against — never this process's cwd.
        let dir = if dir.is_absolute() {
            dir
        } else {
            repo_root().join(dir)
        };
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
/// on every PR executes them. `qontinui_specs` is NOT among them: both its
/// tests are `#[ignore]`d (they need a live Postgres), so pre-building it would
/// be compile time nothing uses; [`build_command_for`] names its own command.
pub const PREBUILT_BINS: [&str; 2] = ["mock_claude_cli", "qontinui-pr"];

/// The command that builds every bin in [`PREBUILT_BINS`]. Named in every
/// failure [`runner_bin`] raises for one of them, so the remedy is one
/// copy-paste.
/// `--tests` keeps the bins in the test build's feature resolution, so the
/// runner lib is compiled once, not twice under two hashes.
pub const BUILD_BINS_COMMAND: &str = "cargo build --tests -p qontinui-runner -p runner-repo-tests \
     --bin mock_claude_cli --bin qontinui-pr";

/// The build command to name when runner bin `name` is missing or stale:
/// [`BUILD_BINS_COMMAND`] for a pre-built bin, else the same shape for `name`
/// alone.
pub fn build_command_for(name: &str) -> String {
    if PREBUILT_BINS.contains(&name) {
        BUILD_BINS_COMMAND.to_string()
    } else {
        format!("cargo build --tests -p qontinui-runner -p runner-repo-tests --bin {name}")
    }
}

/// The runner sources a runner bin is compiled from, as far as a test can see
/// them: every `*.rs` under `src-tauri/src`, plus `src-tauri/Cargo.toml` and
/// `src-tauri/build.rs`. `*.rs` only, so a lib test that writes generated
/// `.ts` or a fixture during the run cannot make a fresh bin look stale. Not
/// covered, deliberately: `Cargo.lock` (the pre-push hook restores it, which
/// moves its mtime without changing a build) and the sibling
/// `qontinui-schemas` checkout.
pub fn runner_bin_sources() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let entries =
            std::fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
        for entry in entries {
            let path = entry
                .unwrap_or_else(|e| panic!("cannot read an entry of {}: {e}", dir.display()))
                .path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let src_tauri = runner_src_tauri();
    let mut out = Vec::new();
    walk(&src_tauri.join("src"), &mut out);
    for extra in ["Cargo.toml", "build.rs"] {
        let path = src_tauri.join(extra);
        if path.is_file() {
            out.push(path);
        }
    }
    out
}

/// The source in `sources` with the newest modification time, and that time.
/// PANICS on an empty list or an unreadable mtime: "no sources" must never
/// read as "nothing is newer than the bin".
pub fn newest_mtime(sources: &[PathBuf]) -> (PathBuf, std::time::SystemTime) {
    assert!(
        !sources.is_empty(),
        "no runner sources found under {} — the freshness check would be vacuous",
        runner_src_tauri().display()
    );
    sources
        .iter()
        .map(|path| {
            let mtime = std::fs::metadata(path)
                .and_then(|m| m.modified())
                .unwrap_or_else(|e| panic!("cannot read the mtime of {}: {e}", path.display()));
            (path.clone(), mtime)
        })
        .max_by_key(|(_, mtime)| *mtime)
        .expect("non-empty, asserted above")
}

/// `Err(message)` when the bin at `bin` is older than the newest of
/// `sources`, naming both files and [`build_command_for`] `name`. Split out of
/// [`runner_bin`] so `repo_tests_layout.rs` can exercise it on files it
/// controls.
pub fn check_bin_fresh(name: &str, bin: &Path, sources: &[PathBuf]) -> Result<(), String> {
    let bin_mtime = std::fs::metadata(bin)
        .and_then(|m| m.modified())
        .map_err(|e| {
            format!(
                "cannot read the mtime of runner bin `{name}` at {}: {e}",
                bin.display()
            )
        })?;
    let (newest, newest_mtime) = newest_mtime(sources);
    let build = build_command_for(name);
    if newest_mtime > bin_mtime {
        let behind = newest_mtime
            .duration_since(bin_mtime)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        return Err(format!(
            "runner bin `{name}` at {} is STALE: it is {behind}s older than {} — a test \
             would run a build of different source (an earlier build, or a peer \
             worktree's in a shared target dir). Rebuild it: `{build}`.",
            bin.display(),
            repo_rel(&newest),
        ));
    }
    Ok(())
}

/// The path of the runner bin `name`, resolved from [`test_bin_dir`].
///
/// PANICS when the bin is not there, or when it is older than the newest
/// runner source ([`runner_bin_sources`]) — a test that needs a bin and cannot
/// find a current one must FAIL, never skip, or a green run would prove
/// nothing about this tree. Prints which directory it used, so a wrong pick is
/// visible in the test output.
///
/// The freshness check catches a bin built BEFORE the newest source edit. A
/// peer worktree's bin built AFTER this tree's last edit passes it; in a
/// shared target dir `cargo-guard.sh` closes that case by touching the
/// caller's files when the target was last built from another tree, which
/// makes this check fire.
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
    if let Err(message) = check_bin_fresh(name, &path, &runner_bin_sources()) {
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
