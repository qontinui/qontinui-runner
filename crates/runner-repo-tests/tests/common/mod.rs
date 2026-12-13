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
/// tests execute (`mock_claude_cli`, `qontinui-pr`, `qontinui_specs`) in one
/// `cargo build -p qontinui-runner --bin … ` step. `CARGO_BIN_EXE_*` is set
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

/// The path of the runner bin `name`, resolved from [`test_bin_dir`].
///
/// PANICS when the bin is not there — a test that needs a bin and cannot find
/// it must fail, never skip, or a green run would prove nothing ran. Prints
/// which directory it used, so a wrong pick is visible in the test output.
pub fn runner_bin(name: &str) -> PathBuf {
    let (dir, source) = test_bin_dir();
    let path = dir.join(bin_file_name(name));
    eprintln!(
        "runner-repo-tests: resolving bin `{name}` from {} (via {source})",
        path.display()
    );
    assert!(
        path.is_file(),
        "runner bin `{name}` not found at {} (resolved via {source}). Build it first: \
         `cargo build -p qontinui-runner --bin mock_claude_cli --bin qontinui-pr --bin qontinui_specs`, \
         and point {TEST_BIN_DIR_ENV} at the directory holding it if it is not the default target dir.",
        path.display()
    );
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
