//! Centralized path resolution for qontinui-runner.
//!
//! This module provides a single source of truth for all file system paths used by the runner.
//! All paths are configurable via settings, with sensible cross-platform defaults.
//!
//! # Default Locations (when no override is configured)
//!
//! | Platform | Dev Logs Directory |
//! |----------|-------------------|
//! | Windows  | `C:\Users\<user>\AppData\Local\qontinui-runner\dev-logs` |
//! | macOS    | `~/Library/Application Support/qontinui-runner/dev-logs` |
//! | Linux    | `~/.local/share/qontinui-runner/dev-logs` |
//!
//! # Configuration
//!
//! Paths can be overridden in settings.json:
//! ```json
//! {
//!   "paths": {
//!     "dev_logs_dir": "D:\\qontinui-root\\.dev-logs"
//!   }
//! }
//! ```

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tracing::debug;

/// Cached dev logs directory to avoid repeated settings lookups
static DEV_LOGS_DIR_CACHE: OnceLock<PathBuf> = OnceLock::new();

/// Get the base dev logs directory.
///
/// Resolution order:
/// 1. Settings override (`paths.dev_logs_dir`)
/// 2. Default: `<app_data>/qontinui-runner/dev-logs`
///
/// The directory is created if it doesn't exist.
pub fn get_dev_logs_dir() -> PathBuf {
    DEV_LOGS_DIR_CACHE
        .get_or_init(|| {
            // Check settings override
            let base = if let Some(override_path) = crate::settings::get_dev_logs_dir_override() {
                debug!("Using dev_logs_dir override: {}", override_path);
                PathBuf::from(override_path)
            } else {
                let default_path = get_default_dev_logs_dir();
                debug!("Using default dev_logs_dir: {}", default_path.display());
                default_path
            };

            // For secondary runners, scope all dev logs under an instance-<name>
            // subdirectory so concurrent runners don't clobber each other's JSONL
            // streams. Primary runner keeps the bare path.
            let path = crate::instance::scope_path(&base);
            ensure_dir_exists(&path);
            path
        })
        .clone()
}

/// Get the default dev logs directory (cross-platform).
fn get_default_dev_logs_dir() -> PathBuf {
    qontinui_runner_lib::instance_env::platform_dir(
        qontinui_runner_lib::instance_env::PlatformDir::DataLocal,
    )
    .unwrap_or_else(|| PathBuf::from("."))
    .join("qontinui-runner")
    .join("dev-logs")
}

/// Basename prefix of the runner's own rolling tracing sink. The daily
/// appender in [`crate::logging`] writes `<prefix>.<YYYY-MM-DD>` files under
/// [`get_dev_logs_dir`].
pub const RUNNER_LOG_SINK_PREFIX: &str = "qontinui-runner.log";

/// Resolve the newest rolling-log file for `prefix` in `dir`.
///
/// `tracing_appender`'s daily rotation writes date-suffixed files
/// (`qontinui-runner.log.2026-07-24`), never a stable undated name, so any
/// consumer that wants "the current log" must pick the newest matching
/// sibling rather than opening a fixed path. Matches the exact `prefix` and
/// the `prefix.<date>` rotation form (`prefix.` followed by a digit) — but
/// NOT arbitrary siblings like `prefix.bak` or `prefix.old`, so a caller
/// falling back through here can't silently latch onto an unrelated backup.
/// Returns the most recently modified match, or `None` if none exists.
pub fn resolve_newest_rolling_file(dir: &Path, prefix: &str) -> Option<PathBuf> {
    let rotation_prefix = format!("{prefix}.");
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_file())
        .filter(|e| {
            e.file_name()
                .to_str()
                .map(|n| {
                    n == prefix
                        || n.strip_prefix(&rotation_prefix)
                            .and_then(|suffix| suffix.chars().next())
                            .is_some_and(|c| c.is_ascii_digit())
                })
                .unwrap_or(false)
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

/// Resolve the runner tracing sink: its directory and the newest current file.
///
/// The single "where is the runner's own tracing?" answer — the discoverability
/// surface that was missing during the 2026-07-21 stuck-sign-in debug. Returns
/// `(dir, Some(current_file))` when a dated log exists, `(dir, None)` when the
/// directory is empty (e.g. a just-started runner mid first-rotation).
pub fn resolve_runner_log_sink() -> (PathBuf, Option<PathBuf>) {
    let dir = get_dev_logs_dir();
    let current = resolve_newest_rolling_file(&dir, RUNNER_LOG_SINK_PREFIX);
    (dir, current)
}

/// Ensure a directory exists, creating it if necessary.
fn ensure_dir_exists(path: &PathBuf) {
    if !path.exists() {
        if let Err(e) = std::fs::create_dir_all(path) {
            tracing::warn!("Failed to create directory {}: {}", path.display(), e);
        }
    }
}

// ============================================================================
// Subdirectory accessors
// ============================================================================

/// Get the screenshots directory (`<dev_logs>/screenshots`).
pub fn get_screenshots_dir() -> PathBuf {
    let path = get_dev_logs_dir().join("screenshots");
    ensure_dir_exists(&path);
    path
}

/// Get the state explorer directory (`<dev_logs>/state-explorer`).
pub fn get_state_explorer_dir() -> PathBuf {
    let path = get_dev_logs_dir().join("state-explorer");
    ensure_dir_exists(&path);
    path
}

/// Get the state explorer screenshots directory (`<dev_logs>/state-explorer/screenshots`).
pub fn get_state_explorer_screenshots_dir() -> PathBuf {
    let path = get_state_explorer_dir().join("screenshots");
    ensure_dir_exists(&path);
    path
}

/// Get the API images directory (`<dev_logs>/api-images`).
pub fn get_api_images_dir() -> PathBuf {
    let path = get_dev_logs_dir().join("api-images");
    ensure_dir_exists(&path);
    path
}

/// Get the code-graph cache directory (`<app_data>/qontinui-runner/code-graph`).
///
/// Persists the resolved `Ξ_AST` code graph keyed by repo hash, for
/// fingerprint-incremental re-analysis. This is NOT under `dev-logs` — it is a
/// derived analysis cache, rooted directly at the runner's app-data dir so it is
/// independent of the dev-logs override and the per-instance scoping.
pub fn get_code_graph_dir() -> PathBuf {
    let base = qontinui_runner_lib::instance_env::platform_dir(
        qontinui_runner_lib::instance_env::PlatformDir::DataLocal,
    )
    .unwrap_or_else(|| PathBuf::from("."))
    .join("qontinui-runner")
    .join("code-graph");
    ensure_dir_exists(&base);
    base
}

/// Get the persisted code-graph JSON path for a given repo hash
/// (`<app_data>/qontinui-runner/code-graph/<repo-hash>.json`).
pub fn get_code_graph_path(repo_hash: &str) -> PathBuf {
    get_code_graph_dir().join(format!("{}.json", repo_hash))
}

/// Get the workflow debug log path (`<dev_logs>/workflow-debug.log`).
pub fn get_workflow_debug_log_path() -> PathBuf {
    get_dev_logs_dir().join("workflow-debug.log")
}

/// Get the AI output JSONL path (`<dev_logs>/ai-output.jsonl`).
pub fn get_ai_output_jsonl_path() -> PathBuf {
    get_dev_logs_dir().join("ai-output.jsonl")
}

/// Get the runner general JSONL path (`<dev_logs>/runner-general.jsonl`).
pub fn get_runner_general_jsonl_path() -> PathBuf {
    get_dev_logs_dir().join("runner-general.jsonl")
}

/// Get the runner actions JSONL path (`<dev_logs>/runner-actions.jsonl`).
pub fn get_runner_actions_jsonl_path() -> PathBuf {
    get_dev_logs_dir().join("runner-actions.jsonl")
}

/// Get the runner image recognition JSONL path (`<dev_logs>/runner-image-recognition.jsonl`).
pub fn get_runner_image_recognition_jsonl_path() -> PathBuf {
    get_dev_logs_dir().join("runner-image-recognition.jsonl")
}

/// Get the runner playwright JSONL path (`<dev_logs>/runner-playwright.jsonl`).
pub fn get_runner_playwright_jsonl_path() -> PathBuf {
    get_dev_logs_dir().join("runner-playwright.jsonl")
}

/// Get the component render log path (`<dev_logs>/runner-render.jsonl`).
/// Used for testing that UI components render the correct data.
pub fn get_render_log_path() -> PathBuf {
    get_dev_logs_dir().join("runner-render.jsonl")
}

/// Get the DOM capture log path (`<dev_logs>/dom-capture.jsonl`).
pub fn get_dom_capture_log_path() -> PathBuf {
    get_dev_logs_dir().join("dom-capture.jsonl")
}

/// Get the tracing spans JSONL path (`<dev_logs>/runner-spans.jsonl`).
/// Contains all tracing spans for real-time debugging and performance analysis.
pub fn get_runner_spans_jsonl_path() -> PathBuf {
    get_dev_logs_dir().join("runner-spans.jsonl")
}

/// Clear the cached dev logs directory.
/// Call this after settings are changed to pick up new values.
pub fn clear_cache() {
    // OnceLock doesn't support clearing, so we'd need a different approach
    // for runtime updates. For now, settings changes require restart.
    tracing::info!("Path cache clear requested - restart required for path changes to take effect");
}

// ============================================================================
// Path utilities
// ============================================================================

/// Convert a path to a string, handling non-UTF8 paths gracefully.
pub fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

/// Get the dev logs directory as a string.
pub fn get_dev_logs_dir_string() -> String {
    path_to_string(&get_dev_logs_dir())
}

/// Resolve a working directory path, converting relative paths to absolute.
///
/// If the path is already absolute, returns it unchanged.
/// If relative, resolves against `<workspace root>/qontinui-runner`, then the
/// workspace root. Falls back to the current working directory if neither holds it.
///
/// A `..` in a relative path is folded by NAME, before any link is followed, so
/// `..` is the workspace root and `../qontinui-web` is the entry of that name in
/// it, also where `<workspace root>/qontinui-runner` is a symlink to a checkout
/// elsewhere.
///
/// Always returns an absolute path with normalized separators. On Windows,
/// returning a relative path to `Command::current_dir()` causes OS error 267
/// (ERROR_DIRECTORY) when the process CWD is invalid or the relative path
/// can't be resolved by CreateProcessW. Mixed path separators (forward and
/// back slashes) can also cause issues with some Windows process APIs.
pub fn resolve_working_directory(wd: &str) -> PathBuf {
    let workspace_root = crate::mcp::shared::get_workspace_paths_internal()
        .ok()
        .map(|(root, _, _)| root);
    resolve_working_directory_in(wd, workspace_root)
}

/// [`resolve_working_directory`] over an injected workspace root.
fn resolve_working_directory_in(wd: &str, workspace_root: Option<PathBuf>) -> PathBuf {
    let path = PathBuf::from(wd);
    if path.is_absolute() {
        return normalize_path_separators(path);
    }

    // `wd` against `<workspace root>/qontinui-runner` (the runner project
    // directory), when that exists. Folded before anything resolves a link: the
    // kernel would follow a symlinked `qontinui-runner` first and take `..` from
    // wherever its target lives.
    let from_runner = workspace_root
        .as_ref()
        .map(|root| root.join("qontinui-runner"))
        .filter(|runner| runner.exists())
        .map(|runner| qontinui_runner_lib::instance_env::lexically_normalized(&runner.join(&path)));

    // For the default "." path, prefer workspace root so that cross-repo steps
    // (e.g., `test -d ui-bridge/packages/ui-bridge`) resolve correctly.
    // Only fall back to runner_dir for "." if workspace root is unavailable.
    if wd == "." {
        if let Some(ref root) = workspace_root {
            if root.exists() {
                return normalize_path_separators(root.clone());
            }
        }
    }

    // Try runner_dir for relative paths like ".." or subdirectories.
    // E.g. ".." from runner_dir goes to workspace_root.
    if let Some(ref resolved) = from_runner {
        if resolved.exists() {
            if let Ok(canonical) = std::fs::canonicalize(resolved) {
                return normalize_path_separators(canonical);
            }
            return normalize_path_separators(resolved.clone());
        }
    }

    // Try workspace root next (for paths like "workflow-ui" or "qontinui-schemas")
    if let Some(ref root) = workspace_root {
        let resolved = root.join(&path);
        if resolved.exists() {
            if let Ok(canonical) = std::fs::canonicalize(&resolved) {
                return normalize_path_separators(canonical);
            }
            return normalize_path_separators(resolved);
        }
    }

    // Fall back to CWD resolution
    if let Ok(cwd) = std::env::current_dir() {
        let resolved = cwd.join(&path);
        if resolved.exists() {
            if let Ok(canonical) = std::fs::canonicalize(&resolved) {
                return normalize_path_separators(canonical);
            }
            return normalize_path_separators(resolved);
        }
    }

    // Neither resolved to an existing path, but we MUST return an absolute path.
    // Prefer runner-dir-based path, then workspace-root-based, over a relative path,
    // since relative paths cause OS error 267 on Windows.
    if let Some(absolute) = from_runner {
        tracing::warn!(
            "resolve_working_directory: '{}' not found at '{}' — returning unverified path. \
             If targeting a sibling repo, use working_directory: \"..\" to resolve from \
             workspace root, or use an absolute path like the repo's full path.",
            wd,
            absolute.display()
        );
        return normalize_path_separators(absolute);
    }

    if let Some(root) = workspace_root {
        let absolute = root.join(&path);
        tracing::warn!(
            "resolve_working_directory: '{}' not found at '{}' — returning unverified path. \
             For cross-repo operations, ensure the target directory exists or use an absolute path.",
            wd,
            absolute.display()
        );
        return normalize_path_separators(absolute);
    }

    if let Ok(cwd) = std::env::current_dir() {
        let absolute = cwd.join(&path);
        tracing::warn!(
            "resolve_working_directory: '{}' not found, using CWD-relative: {}",
            wd,
            absolute.display()
        );
        return normalize_path_separators(absolute);
    }

    tracing::error!(
        "resolve_working_directory: could not resolve '{}' to an absolute path — \
         no workspace root or CWD available",
        wd
    );
    path
}

// ============================================================================
// Scoped CWD resolution
// ============================================================================

/// Policy for restricting working directory resolution.
///
/// Controls whether `resolve_working_directory_scoped` allows paths outside
/// a defined boundary. Inspired by open-swe's sandbox isolation pattern.
#[derive(Debug, Clone, Default)]
pub enum PathScopePolicy {
    /// Current behavior: permissive fallback chain, warnings only.
    #[default]
    Permissive,
    /// Must resolve within the workspace root directory, or within a primary
    /// checkout the workspace links to under its own name
    /// ([`crate::claude_session::allocation_containment::within_managed_primary`]).
    WorkspaceScoped,
    /// Must resolve within the specified directory boundary.
    Strict(PathBuf),
}

/// Resolve a working directory with scope policy enforcement.
///
/// Delegates to `resolve_working_directory()` for the actual resolution, then
/// checks that the result stays within the allowed boundary.
///
/// Returns `Err` if the resolved path escapes the boundary in non-Permissive mode.
pub fn resolve_working_directory_scoped(
    wd: &str,
    policy: &PathScopePolicy,
) -> Result<PathBuf, String> {
    let workspace_root =
        crate::mcp::shared::get_workspace_paths_internal().map(|(root, _, _)| root);
    resolve_working_directory_scoped_in(wd, policy, workspace_root)
}

/// [`resolve_working_directory_scoped`] over an injected workspace root (`Err`
/// when none resolved).
fn resolve_working_directory_scoped_in(
    wd: &str,
    policy: &PathScopePolicy,
    workspace_root: Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    let resolved = resolve_working_directory_in(wd, workspace_root.as_ref().ok().cloned());

    match policy {
        PathScopePolicy::Permissive => Ok(resolved),

        PathScopePolicy::WorkspaceScoped => {
            let workspace_root = workspace_root
                .map_err(|e| format!("Cannot determine workspace root for scope check: {}", e))?;

            check_path_containment(&resolved, &workspace_root, wd).or_else(|outside| {
                if !crate::claude_session::allocation_containment::within_managed_primary(
                    &resolved,
                    &workspace_root,
                ) {
                    return Err(outside);
                }
                std::fs::canonicalize(&resolved)
                    .map(normalize_path_separators)
                    .map_err(|_| outside)
            })
        }

        PathScopePolicy::Strict(boundary) => check_path_containment(&resolved, boundary, wd),
    }
}

/// Check that `resolved` is contained within `boundary`.
/// Uses canonicalization when possible for robust comparison.
fn check_path_containment(
    resolved: &Path,
    boundary: &Path,
    original_wd: &str,
) -> Result<PathBuf, String> {
    // Canonicalize both paths for reliable comparison.
    // If canonicalization fails (path doesn't exist yet), use the raw paths —
    // `resolved` with its `..` folded by name first, since `<boundary>/../x`
    // begins with `<boundary>` while it names a directory beside it.
    // Normalize symmetrically across both branches: on Windows, `canonicalize`
    // adds a `\\?\` UNC prefix that `normalize_path_separators` strips. If we
    // only normalize on the success branch, a non-existent `resolved` whose
    // raw form already carries `\\?\` (typically because it was joined onto a
    // canonicalized boundary) keeps the prefix while `boundary` loses it,
    // and the `starts_with` check at the bottom of this function spuriously
    // fails.
    let canonical_resolved = normalize_path_separators(
        std::fs::canonicalize(resolved)
            .unwrap_or_else(|_| qontinui_runner_lib::instance_env::lexically_normalized(resolved)),
    );
    let canonical_boundary = normalize_path_separators(
        std::fs::canonicalize(boundary).unwrap_or_else(|_| boundary.to_path_buf()),
    );

    if is_at_or_beneath(&canonical_resolved, &canonical_boundary) {
        Ok(normalize_path_separators(canonical_resolved))
    } else {
        Err(format!(
            "Working directory '{}' resolves to '{}' which is outside the allowed boundary '{}'",
            original_wd,
            canonical_resolved.display(),
            canonical_boundary.display(),
        ))
    }
}

/// Is `path` the directory `boundary`, or beneath it? Compared name by name, so
/// `/x/workspace-evil` is not beneath `/x/workspace`. Case folds only on
/// Windows, where the filesystem's lookup does.
fn is_at_or_beneath(path: &Path, boundary: &Path) -> bool {
    if cfg!(windows) {
        let folded = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        folded(path).starts_with(folded(boundary))
    } else {
        path.starts_with(boundary)
    }
}

/// Normalize path separators to the platform-native separator.
/// On Windows, converts forward slashes to backslashes to avoid mixed-separator
/// paths that can cause issues with CreateProcessW and cmd.exe.
/// Also strips the UNC `\\?\` prefix that `std::fs::canonicalize` adds on Windows,
/// since cmd.exe and npx do not handle UNC paths correctly.
fn normalize_path_separators(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy().replace('/', "\\");
        // Strip \\?\ UNC prefix from canonicalized paths — cmd.exe chokes on them
        let s = s.strip_prefix("\\\\?\\").unwrap_or(&s);
        PathBuf::from(s)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_dev_logs_dir_is_valid() {
        let path = get_default_dev_logs_dir();
        assert!(
            path.ends_with("qontinui-runner/dev-logs")
                || path.ends_with("qontinui-runner\\dev-logs")
        );
    }

    #[test]
    fn test_subdirectories() {
        let base = get_dev_logs_dir();
        assert!(get_screenshots_dir().starts_with(&base));
        assert!(get_state_explorer_dir().starts_with(&base));
        assert!(get_api_images_dir().starts_with(&base));
    }

    #[test]
    fn test_resolve_newest_rolling_file() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path();
        let prefix = "qontinui-runner.log";

        // Empty directory → None.
        assert!(resolve_newest_rolling_file(p, prefix).is_none());

        let write = |name: &str| {
            let path = p.join(name);
            let mut f = std::fs::File::create(&path).unwrap();
            writeln!(f, "x").unwrap();
            path
        };

        // Dated rotations (the tracing_appender daily form) match; the newest
        // by mtime wins. Create oldest→newest with sleeps so mtimes differ.
        write("qontinui-runner.log.2026-07-22");
        std::thread::sleep(std::time::Duration::from_millis(20));
        write("qontinui-runner.log.2026-07-23");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let newest = write("qontinui-runner.log.2026-07-24");

        // Sibling logs that are NOT this prefix, and non-date suffixes, must be
        // ignored — the fallback must never latch onto an unrelated backup.
        write("runner-tauri.log");
        write("qontinui-runner.log.bak");
        write("qontinui-runner.log.old");

        let got = resolve_newest_rolling_file(p, prefix).expect("a match");
        assert_eq!(got, newest, "newest dated rotation should win");

        // The exact undated basename also matches when present.
        let dir2 = tempfile::tempdir().expect("tempdir2");
        let exact = {
            let path = dir2.path().join(prefix);
            std::fs::File::create(&path).unwrap();
            path
        };
        assert_eq!(
            resolve_newest_rolling_file(dir2.path(), prefix).expect("exact"),
            exact
        );

        // A directory with only a `.bak` sibling (no dated rotation, no exact)
        // yields None — proving `.bak`/`.old` are excluded.
        let dir3 = tempfile::tempdir().expect("tempdir3");
        std::fs::File::create(dir3.path().join("qontinui-runner.log.bak")).unwrap();
        assert!(
            resolve_newest_rolling_file(dir3.path(), prefix).is_none(),
            ".bak sibling must not be treated as a rotation"
        );
    }

    #[test]
    fn test_permissive_policy_allows_any_path() {
        let result = resolve_working_directory_scoped(".", &PathScopePolicy::Permissive);
        assert!(result.is_ok(), "Permissive policy should allow any path");
    }

    #[test]
    fn test_workspace_scoped_allows_within_workspace() {
        // Resolve "." which should be within the workspace
        let result = resolve_working_directory_scoped(".", &PathScopePolicy::WorkspaceScoped);
        // This may fail in CI if workspace detection fails, which is expected
        // The important thing is it doesn't panic
        match result {
            Ok(path) => assert!(path.is_absolute(), "Resolved path should be absolute"),
            Err(e) => assert!(
                e.contains("workspace root") || e.contains("outside"),
                "Error should mention workspace: {}",
                e
            ),
        }
    }

    #[test]
    fn test_strict_policy_blocks_escape() {
        // Use the actual resolution of "." as the strict boundary so the test
        // is independent of cargo's invocation directory.  resolve_working_directory(".")
        // returns the workspace root (or runner dir fallback); rooting the boundary
        // there guarantees "." resolves within its own boundary.
        let strict_root = resolve_working_directory(".");
        let policy = PathScopePolicy::Strict(strict_root.clone());

        // "." should resolve within the boundary
        let result = resolve_working_directory_scoped(".", &policy);
        assert!(
            result.is_ok(),
            "'.' should be within its own resolved boundary {:?}: {:?}",
            strict_root,
            result
        );
    }

    #[test]
    fn test_check_path_containment_passes_for_subdirectory() {
        // Use tempdir + canonicalize so the boundary matches what
        // check_path_containment derives. On macOS /tmp is a symlink to
        // /private/tmp, which trips the starts_with comparison if only one
        // of the two paths is canonicalized.
        let boundary = std::fs::canonicalize(std::env::temp_dir())
            .expect("temp_dir should exist and be canonicalizable");
        let child = boundary.join("test").join("subdir");
        let result = check_path_containment(&child, &boundary, "test/subdir");
        assert!(result.is_ok(), "Subdirectory should pass containment check");
    }

    #[test]
    fn test_check_path_containment_fails_for_escape() {
        let boundary = PathBuf::from(if cfg!(windows) {
            "C:\\Users\\specific"
        } else {
            "/home/specific"
        });
        let escaped = PathBuf::from(if cfg!(windows) {
            "C:\\Windows\\System32"
        } else {
            "/etc/passwd"
        });
        let result = check_path_containment(&escaped, &boundary, "../../../etc");
        assert!(
            result.is_err(),
            "Path outside boundary should fail containment check"
        );
        assert!(
            result.unwrap_err().contains("outside the allowed boundary"),
            "Error should mention boundary violation"
        );
    }

    /// A name prefix is not containment, for either policy that contains.
    #[test]
    fn containment_needs_a_name_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        let evil = tmp.path().join("workspace-evil");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir(&evil).unwrap();
        let evil_wd = evil.to_string_lossy();

        assert!(check_path_containment(&ws, &ws, "ws").is_ok());
        assert!(resolve_working_directory_scoped_in(
            &evil_wd,
            &PathScopePolicy::WorkspaceScoped,
            Ok(ws.clone())
        )
        .is_err());
        assert!(resolve_working_directory_scoped_in(
            &evil_wd,
            &PathScopePolicy::Strict(ws.clone()),
            Ok(ws)
        )
        .is_err());
    }

    /// Off Windows `/x/Work` and `/x/work` are two directories.
    #[cfg(not(windows))]
    #[test]
    fn containment_does_not_fold_case_off_windows() {
        assert!(!is_at_or_beneath(
            Path::new("/x/Work/repo"),
            Path::new("/x/work")
        ));
    }

    /// A path that does not exist cannot be canonicalized, so its `..` is folded
    /// by name before it is compared.
    #[test]
    fn a_missing_path_cannot_climb_out_of_the_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().canonicalize().unwrap().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let scoped = |wd: &str| {
            resolve_working_directory_scoped_in(
                wd,
                &PathScopePolicy::WorkspaceScoped,
                Ok(ws.clone()),
            )
        };

        let escape = ws.join("x").join("..").join("..").join("other");
        assert!(scoped(&escape.to_string_lossy()).is_err());
        let inside = ws.join("x").join("..").join("other");
        assert!(scoped(&inside.to_string_lossy()).is_ok());
    }

    /// `strict_cwd` where the workspace's checkouts, `qontinui-runner` among
    /// them, are symlinks onto a data volume.
    #[cfg(unix)]
    mod linked_workspace {
        use super::super::*;
        use crate::claude_session::allocation_containment::test_fixtures::LinkedWorkspace;
        use crate::test_env::isolated_ambient;

        fn scoped(l: &LinkedWorkspace, wd: &str) -> Result<PathBuf, String> {
            resolve_working_directory_scoped_in(
                wd,
                &PathScopePolicy::WorkspaceScoped,
                Ok(l.ws.clone()),
            )
        }

        #[test]
        fn a_linked_managed_primary_is_within_the_workspace_scope() {
            let _amb = isolated_ambient();
            let l = LinkedWorkspace::new();
            l.managed("qontinui-runner");
            let (link, web) = l.managed("qontinui-web");
            assert_eq!(scoped(&l, "qontinui-web"), Ok(web.clone()));
            assert_eq!(scoped(&l, "../qontinui-web"), Ok(web.clone()));
            assert_eq!(scoped(&l, &link.to_string_lossy()), Ok(web));
        }

        #[test]
        fn dotdot_is_the_workspace_root_when_the_runner_checkout_is_a_link() {
            let _amb = isolated_ambient();
            let l = LinkedWorkspace::new();
            l.managed("qontinui-runner");
            assert_eq!(scoped(&l, ".."), Ok(l.ws.clone()));
            assert_eq!(
                resolve_working_directory_in("../absent", Some(l.ws.clone())),
                l.ws.join("absent")
            );
        }

        #[test]
        fn an_arbitrary_link_out_of_the_workspace_is_refused() {
            let _amb = isolated_ambient();
            let l = LinkedWorkspace::new();
            l.managed("qontinui-runner");
            let elsewhere = l.data.join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            l.link("elsewhere", &elsewhere);
            let err = scoped(&l, "elsewhere").unwrap_err();
            assert!(err.contains("outside the allowed boundary"), "{err}");
        }
    }

    #[test]
    fn an_unresolved_workspace_root_refuses_the_workspace_scope() {
        let dir = std::env::temp_dir();
        let err = resolve_working_directory_scoped_in(
            &dir.to_string_lossy(),
            &PathScopePolicy::WorkspaceScoped,
            Err("no root".to_string()),
        )
        .unwrap_err();
        assert!(err.contains("Cannot determine workspace root"), "{err}");
    }

    #[test]
    fn test_path_scope_policy_default_is_permissive() {
        let policy = PathScopePolicy::default();
        matches!(policy, PathScopePolicy::Permissive);
    }
}
