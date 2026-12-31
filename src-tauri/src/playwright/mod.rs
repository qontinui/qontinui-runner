//! Playwright Script Library
//!
//! This module provides persistent storage for Playwright test scripts that users can
//! save, organize, and run from the runner UI.
//!
//! Features:
//! - Store natural language descriptions alongside full .spec.ts code
//! - Execute tests via Node.js subprocess with JSON reporter
//! - Optional sync with qontinui-web
//!
//! # Module Structure
//!
//! - `types` - Enums (SyncStatus, DisplayMode) and constants
//! - `results` - Result types for test execution output
//! - `script_storage` - PlaywrightScript, PlaywrightLibrary, file I/O, CRUD operations
//! - `parser` - JSON parsing and file collection utilities (ANSI stripping
//!   delegates to the canonical `crate::terminal::strip_ansi`)
//! - `executor` - Script execution via Node.js subprocess

mod executor;
mod parser;
mod results;
mod script_storage;
mod types;

// Re-export public types from types module
// These are public API exports - may not be used within this crate
#[allow(unused_imports)]
pub use types::{DisplayMode, SyncStatus};

// Re-export public types from results module
// These are public API exports - may not be used within this crate
#[allow(unused_imports)]
pub use results::{
    CriteriaResult, NetworkRequest, PlaywrightResult, StructuredTestOutput, TestSpec,
    WorkflowStatus,
};

// Re-export public types and functions from script_storage module
// These are public API exports - may not be used within this crate
#[allow(unused_imports)]
pub use script_storage::{
    create_script, delete_script, duplicate_script, export_scripts, get_all_scripts, get_all_tags,
    get_categories, get_results_dir, get_script, import_scripts, search_scripts, update_script,
    PlaywrightLibrary, PlaywrightScript,
};

// Re-export execution functions from executor module
#[cfg(test)]
pub use executor::checkout_with_playwright;
pub use executor::{
    find_playwright_dir, run_flow_script, run_script, run_script_inline, FlowScriptRun,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_public_api_accessible() {
        // Verify all public types are accessible
        let _status = SyncStatus::default();
        let _mode = DisplayMode::default();

        // Verify script creation works
        let script = PlaywrightScript::with_details(
            "Test".to_string(),
            "Description".to_string(),
            None,
            "http://localhost".to_string(),
            "content".to_string(),
            "Category".to_string(),
            vec![],
            60,
            DisplayMode::Headless,
            "chromium".to_string(),
        );
        assert!(!script.id.is_empty());
    }

    /// A run waits for a browser for minutes and deletes old results before it.
    /// On an async worker, that would stall every other task there.
    #[test]
    fn every_script_run_is_off_the_async_workers() {
        use crate::spawn_off_worker::test_support::calls_inside_and_outside;

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = 0;
        let (mut inside, mut outside) = (0, Vec::new());
        for entry in walkdir::WalkDir::new(&root).into_iter().map(Result::unwrap) {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            files += 1;
            let src = std::fs::read_to_string(path).unwrap();
            let code: Vec<&str> = src
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect();
            for call in [
                "playwright::run_script",
                "playwright::run_flow_script",
                "playwright::run_script_inline",
            ] {
                let (off, on) =
                    calls_inside_and_outside(&code.join("\n"), "spawn_blocking_tracked", call);
                inside += off;
                if on > 0 {
                    outside.push(format!("{}: {call}", path.display()));
                }
            }
        }
        assert!(files > 100, "the walk found only {files} files");
        assert!(outside.is_empty(), "on an async worker: {outside:?}");
        assert_eq!(inside, 2);
    }
}
