//! Playwright script storage
//!
//! Contains PlaywrightScript, PlaywrightLibrary, file I/O, and CRUD operations.

use super::results::PlaywrightResult;
use super::types::{
    default_browser, default_timeout_seconds, default_version, DisplayMode, SyncStatus, TESTS_FILE,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tracing::{error, info, warn};
use uuid::Uuid;

// ============================================================================
// Data Types
// ============================================================================

/// A saved Playwright script
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaywrightScript {
    /// Local unique identifier (UUID v4)
    pub id: String,
    /// Cloud ID (set after first sync)
    #[serde(default)]
    pub cloud_id: Option<String>,
    /// Display name for the script
    pub name: String,
    /// Natural language description of what this test does
    #[serde(default)]
    pub description: String,
    /// Additional instructions for AI code generation/refinement (not part of the test description)
    #[serde(default)]
    pub ai_instructions: Option<String>,
    /// Target web application URL (base URL for tests)
    #[serde(default)]
    pub target_url: String,
    /// The complete .spec.ts file content
    pub script_content: String,
    /// Category for organization (e.g., "E2E", "Smoke", "Regression")
    #[serde(default)]
    pub category: String,
    /// Tags for filtering/searching
    #[serde(default)]
    pub tags: Vec<String>,
    /// Timeout for test execution in seconds
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u32,
    /// Display mode: headless, headed, or connect_existing
    #[serde(default)]
    pub display_mode: DisplayMode,
    /// Browser to use: chromium, firefox, webkit
    #[serde(default = "default_browser")]
    pub browser: String,
    /// Sync status for cloud backup
    #[serde(default)]
    pub sync_status: SyncStatus,
    /// Cloud version (for conflict detection)
    #[serde(default)]
    pub cloud_version: Option<u32>,
    /// Last sync timestamp (ISO 8601)
    #[serde(default)]
    pub last_synced_at: Option<String>,
    /// ISO 8601 timestamp of creation
    pub created_at: String,
    /// ISO 8601 timestamp of last modification
    pub modified_at: String,
    /// Last execution result (cached)
    #[serde(default)]
    pub last_result: Option<PlaywrightResult>,
    /// Workflow objective - what this script aims to accomplish
    /// Used for AI to verify success beyond just "test passed"
    #[serde(default)]
    pub workflow_objective: Option<String>,
    /// Success criteria - specific things to verify after script passes
    #[serde(default)]
    pub success_criteria: Vec<String>,
    /// Whether this script is used as workflow automation (not traditional testing)
    /// Automation scripts are expected to pass; verification is what matters
    #[serde(default)]
    pub is_workflow_automation: bool,
}

impl PlaywrightScript {
    /// Create a new script with all fields specified
    #[allow(clippy::too_many_arguments)]
    pub fn with_details(
        name: String,
        description: String,
        ai_instructions: Option<String>,
        target_url: String,
        script_content: String,
        category: String,
        tags: Vec<String>,
        timeout_seconds: u32,
        display_mode: DisplayMode,
        browser: String,
    ) -> Self {
        let now = chrono::Utc::now().to_rfc3339();
        Self {
            id: Uuid::new_v4().to_string(),
            cloud_id: None,
            name,
            description,
            ai_instructions,
            target_url,
            script_content,
            category,
            tags,
            timeout_seconds,
            display_mode,
            browser,
            sync_status: SyncStatus::default(),
            cloud_version: None,
            last_synced_at: None,
            created_at: now.clone(),
            modified_at: now,
            last_result: None,
            workflow_objective: None,
            success_criteria: Vec::new(),
            is_workflow_automation: false,
        }
    }

    /// Create a new script with minimal fields (for simple use cases and tests)
    #[cfg(test)]
    pub fn new(name: String, script_content: String) -> Self {
        Self::with_details(
            name,
            String::new(),
            None,
            String::new(),
            script_content,
            String::new(),
            Vec::new(),
            default_timeout_seconds(),
            DisplayMode::default(),
            default_browser(),
        )
    }
}

/// The script library containing all saved scripts
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaywrightLibrary {
    /// Version of the library format (for future migrations)
    #[serde(default = "default_version")]
    pub version: String,
    /// All saved scripts
    #[serde(default)]
    pub scripts: Vec<PlaywrightScript>,
}

impl Default for PlaywrightLibrary {
    fn default() -> Self {
        Self {
            version: default_version(),
            scripts: Vec::new(),
        }
    }
}

// ============================================================================
// File Operations
// ============================================================================

/// Get the playwright directory path in the app data directory.
///
/// For secondary runners, the per-runner instance subdirectory is inserted
/// between `com.qontinui.runner` and `playwright`, so concurrent runners
/// don't share playwright tests or results.
fn get_playwright_dir() -> Result<PathBuf, String> {
    let base = qontinui_runner_lib::instance_env::runner_config_base()
        .ok_or("Failed to get config directory")?;
    let app_data_dir = crate::instance::scope_path(&base).join("playwright");

    // Create directory if it doesn't exist
    if !app_data_dir.exists() {
        fs::create_dir_all(&app_data_dir)
            .map_err(|e| format!("Failed to create playwright directory: {}", e))?;
    }

    Ok(app_data_dir)
}

/// Get the tests file path.
/// Includes migration logic: if old "playwright-scripts.json" exists and new
/// "playwright-tests.json" doesn't, renames it automatically.
fn get_scripts_path() -> Result<PathBuf, String> {
    let dir = get_playwright_dir()?;
    let new_path = dir.join(TESTS_FILE);
    let old_path = dir.join("playwright-scripts.json");

    // Migration: rename old file to new if needed
    if old_path.exists() && !new_path.exists() {
        info!(
            "Migrating playwright tests file: {:?} -> {:?}",
            old_path, new_path
        );
        if let Err(e) = std::fs::rename(&old_path, &new_path) {
            tracing::warn!(
                "Failed to migrate playwright tests file (will try old path): {}",
                e
            );
            // If rename fails, fall back to old path
            return Ok(old_path);
        }
    }

    Ok(new_path)
}

/// Get the results directory for test reports
pub fn get_results_dir() -> Result<PathBuf, String> {
    let dir = get_playwright_dir()?.join("results");
    if !dir.exists() {
        fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create results directory: {}", e))?;
    }
    Ok(dir)
}

/// How long the results of a run are kept after they last changed. A run's
/// report names its videos and its trace by path, so they stay for as long as
/// someone may still look.
const RESULTS_KEPT_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The results folder for a new run, not created yet. Deletes those of old runs.
pub(super) fn new_run_results_dir() -> Result<PathBuf, String> {
    Ok(new_run_results_dir_in(
        &get_results_dir()?,
        &get_scripts_path()?,
    ))
}

fn new_run_results_dir_in(results: &Path, scripts_path: &Path) -> PathBuf {
    // Without the library nobody knows which folders its scripts still name.
    match read_script_library(scripts_path) {
        Ok(library) => delete_old_run_results(results, &library, SystemTime::now()),
        Err(e) => warn!("Old playwright results are kept: {e}"),
    }
    results.join(Uuid::new_v4().to_string())
}

/// Keeps the last results of every script in `library`, whatever their age. Only
/// folders with a run's name go: anything else in here is not a run's. A folder
/// that cannot be read or deleted stays, and does not stop the new run.
fn delete_old_run_results(results: &Path, library: &PlaywrightLibrary, now: SystemTime) {
    let last_results: HashSet<&OsStr> = library
        .scripts
        .iter()
        .filter_map(|script| script.last_result.as_ref()?.report_path.as_deref())
        .filter_map(|path| Path::new(path).file_name())
        .collect();
    let entries = match fs::read_dir(results) {
        Ok(entries) => entries,
        Err(e) => {
            warn!("Could not look for old playwright results in {results:?}: {e}");
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_run = name
            .to_str()
            .is_some_and(|name| Uuid::parse_str(name).is_ok());
        // Neither call follows a link.
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let is_old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| {
                now.duration_since(at)
                    .is_ok_and(|age| age > RESULTS_KEPT_FOR)
            });
        if is_run && is_dir && is_old && !last_results.contains(name.as_os_str()) {
            if let Err(e) = fs::remove_dir_all(entry.path()) {
                warn!(
                    "Could not delete old playwright results {:?}: {e}",
                    entry.path()
                );
            }
        }
    }
}

/// Load the script library from disk. An empty one if it cannot be read.
fn load_script_library() -> PlaywrightLibrary {
    get_scripts_path()
        .map_err(|e| format!("Failed to get playwright scripts path: {}", e))
        .and_then(|path| read_script_library(&path))
        .unwrap_or_else(|e| {
            error!("{e}");
            PlaywrightLibrary::default()
        })
}

/// Read the script library at `path`. An empty one if there is no file yet.
fn read_script_library(path: &Path) -> Result<PlaywrightLibrary, String> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            info!("No playwright scripts file found, using empty library");
            return Ok(PlaywrightLibrary::default());
        }
        Err(e) => return Err(format!("Failed to read playwright scripts file: {}", e)),
    };
    let library = serde_json::from_str(&contents)
        .map_err(|e| format!("Failed to parse playwright scripts file: {}", e))?;
    info!("Loaded playwright script library from {:?}", path);
    Ok(library)
}

fn write_script_library(path: &Path, library: &PlaywrightLibrary) -> Result<(), String> {
    let contents = serde_json::to_string_pretty(library)
        .map_err(|e| format!("Failed to serialize playwright scripts: {}", e))?;

    crate::fs_atomic::atomic_write(path, contents.as_bytes())
        .map_err(|e| format!("Failed to write playwright scripts file: {}", e))?;

    info!("Saved playwright script library to {:?}", path);
    Ok(())
}

/// Held while the library is changed, so that no change overwrites another.
static LIBRARY_CHANGE: Mutex<()> = Mutex::new(());

/// Read the script library at `path`, change it and save it. A library that
/// cannot be read is not changed: saving would replace all of its scripts.
fn change_script_library<T>(
    path: &Path,
    change: impl FnOnce(&mut PlaywrightLibrary) -> Result<T, String>,
) -> Result<T, String> {
    let _guard = LIBRARY_CHANGE.lock().unwrap_or_else(|e| e.into_inner());
    let mut library = read_script_library(path)?;
    let changed = change(&mut library)?;
    write_script_library(path, &library)?;
    Ok(changed)
}

// ============================================================================
// CRUD Operations
// ============================================================================

/// Get all scripts
pub fn get_all_scripts() -> Vec<PlaywrightScript> {
    load_script_library().scripts
}

/// Get a script by ID
pub fn get_script(id: &str) -> Option<PlaywrightScript> {
    load_script_library()
        .scripts
        .into_iter()
        .find(|s| s.id == id)
}

/// Create a new script
#[allow(clippy::too_many_arguments)]
pub fn create_script(
    name: String,
    description: String,
    ai_instructions: Option<String>,
    target_url: String,
    script_content: String,
    category: String,
    tags: Vec<String>,
    timeout_seconds: u32,
    display_mode: DisplayMode,
    browser: String,
) -> Result<PlaywrightScript, String> {
    let created = PlaywrightScript::with_details(
        name,
        description,
        ai_instructions,
        target_url,
        script_content,
        category,
        tags,
        timeout_seconds,
        display_mode,
        browser,
    );
    change_script_library(&get_scripts_path()?, |library| {
        library.scripts.push(created.clone());
        Ok(())
    })?;

    info!(
        "Created playwright script: {} ({})",
        created.name, created.id
    );
    Ok(created)
}

/// Update an existing script
#[allow(clippy::too_many_arguments)]
pub fn update_script(
    id: &str,
    name: Option<String>,
    description: Option<String>,
    ai_instructions: Option<String>,
    target_url: Option<String>,
    script_content: Option<String>,
    category: Option<String>,
    tags: Option<Vec<String>>,
    timeout_seconds: Option<u32>,
    display_mode: Option<DisplayMode>,
    browser: Option<String>,
) -> Result<PlaywrightScript, String> {
    let updated = change_script_library(&get_scripts_path()?, |library| {
        let script = library
            .scripts
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| format!("Script not found: {}", id))?;

        if let Some(name) = name {
            script.name = name;
        }
        if let Some(description) = description {
            script.description = description;
        }
        if let Some(ai_instructions) = ai_instructions {
            script.ai_instructions = Some(ai_instructions);
        }
        if let Some(target_url) = target_url {
            script.target_url = target_url;
        }
        if let Some(script_content) = script_content {
            script.script_content = script_content;
        }
        if let Some(category) = category {
            script.category = category;
        }
        if let Some(tags) = tags {
            script.tags = tags;
        }
        if let Some(timeout_seconds) = timeout_seconds {
            script.timeout_seconds = timeout_seconds;
        }
        if let Some(display_mode) = display_mode {
            script.display_mode = display_mode;
        }
        if let Some(browser) = browser {
            script.browser = browser;
        }

        script.modified_at = chrono::Utc::now().to_rfc3339();

        // Mark as locally modified if previously synced
        if script.sync_status == SyncStatus::Synced {
            script.sync_status = SyncStatus::LocalModified;
        }

        Ok(script.clone())
    })?;

    info!(
        "Updated playwright script: {} ({})",
        updated.name, updated.id
    );
    Ok(updated)
}

/// Save the result of a script's last run
pub(super) fn save_last_result(id: &str, result: &PlaywrightResult) -> Result<(), String> {
    change_script_library(&get_scripts_path()?, |library| {
        let script = library
            .scripts
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| format!("Script not found: {}", id))?;
        script.last_result = Some(result.clone());
        Ok(())
    })
}

/// Delete a script by ID
pub fn delete_script(id: &str) -> Result<(), String> {
    change_script_library(&get_scripts_path()?, |library| {
        let initial_len = library.scripts.len();
        library.scripts.retain(|s| s.id != id);

        if library.scripts.len() == initial_len {
            return Err(format!("Script not found: {}", id));
        }
        Ok(())
    })?;

    info!("Deleted playwright script: {}", id);
    Ok(())
}

/// Import scripts from a JSON array
pub fn import_scripts(scripts_json: &str) -> Result<Vec<PlaywrightScript>, String> {
    let imported: Vec<PlaywrightScript> = serde_json::from_str(scripts_json)
        .map_err(|e| format!("Failed to parse import JSON: {}", e))?;

    let mut created = Vec::new();

    for mut script in imported {
        // Generate new ID to avoid conflicts
        script.id = Uuid::new_v4().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        script.created_at = now.clone();
        script.modified_at = now;
        script.sync_status = SyncStatus::LocalOnly;
        script.cloud_id = None;
        script.cloud_version = None;
        script.last_synced_at = None;

        created.push(script);
    }

    change_script_library(&get_scripts_path()?, |library| {
        library.scripts.extend(created.iter().cloned());
        Ok(())
    })?;

    info!("Imported {} playwright scripts", created.len());
    Ok(created)
}

/// Export all scripts as JSON
pub fn export_scripts() -> Result<String, String> {
    let library = read_script_library(&get_scripts_path()?)?;
    serde_json::to_string_pretty(&library.scripts)
        .map_err(|e| format!("Failed to serialize scripts for export: {}", e))
}

/// Get all unique categories from existing scripts
pub fn get_categories() -> Vec<String> {
    let library = load_script_library();
    let mut categories: Vec<String> = library
        .scripts
        .iter()
        .map(|s| s.category.clone())
        .filter(|c| !c.is_empty())
        .collect();
    categories.sort();
    categories.dedup();
    categories
}

/// Get all unique tags from existing scripts
pub fn get_all_tags() -> Vec<String> {
    let library = load_script_library();
    let mut tags: Vec<String> = library
        .scripts
        .iter()
        .flat_map(|s| s.tags.clone())
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

/// Search scripts by name, description, category, or tags
pub fn search_scripts(query: &str) -> Vec<PlaywrightScript> {
    let query_lower = query.to_lowercase();
    let library = load_script_library();

    library
        .scripts
        .into_iter()
        .filter(|s| {
            s.name.to_lowercase().contains(&query_lower)
                || s.description.to_lowercase().contains(&query_lower)
                || s.category.to_lowercase().contains(&query_lower)
                || s.target_url.to_lowercase().contains(&query_lower)
                || s.tags
                    .iter()
                    .any(|t| t.to_lowercase().contains(&query_lower))
        })
        .collect()
}

/// Duplicate a script with a new name
pub fn duplicate_script(id: &str, new_name: Option<String>) -> Result<PlaywrightScript, String> {
    let original = get_script(id).ok_or_else(|| format!("Script not found: {}", id))?;

    let name = new_name.unwrap_or_else(|| format!("{} (Copy)", original.name));

    create_script(
        name,
        original.description,
        original.ai_instructions,
        original.target_url,
        original.script_content,
        original.category,
        original.tags,
        original.timeout_seconds,
        original.display_mode,
        original.browser,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_script_creation() {
        let script = PlaywrightScript::new(
            "Test Script".to_string(),
            "test('example', async () => {});".to_string(),
        );
        assert!(!script.id.is_empty());
        assert_eq!(script.name, "Test Script");
        assert_eq!(script.timeout_seconds, 120);
        assert_eq!(script.display_mode, DisplayMode::Headless);
        assert_eq!(script.browser, "chromium");
        assert_eq!(script.sync_status, SyncStatus::LocalOnly);
    }

    #[test]
    fn test_script_with_details() {
        let script = PlaywrightScript::with_details(
            "E2E Test".to_string(),
            "Tests the login flow".to_string(),
            Some("Test the login flow end-to-end".to_string()),
            "http://localhost:3000".to_string(),
            "test content".to_string(),
            "E2E".to_string(),
            vec!["login".to_string(), "auth".to_string()],
            120,
            DisplayMode::Headed,
            "firefox".to_string(),
        );
        assert_eq!(script.category, "E2E");
        assert_eq!(script.timeout_seconds, 120);
        assert_eq!(script.display_mode, DisplayMode::Headed);
        assert_eq!(script.browser, "firefox");
    }

    #[test]
    fn test_library_default() {
        let library = PlaywrightLibrary::default();
        assert!(library.scripts.is_empty());
        assert_eq!(library.version, "1.0.0");
    }

    /// A folder as a run leaves it, last changed `age` ago.
    fn run_results(results: &Path, age: Duration) -> PathBuf {
        let dir = results.join(Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("report.json"), "{}").unwrap();
        // Set last, because writing the file changes it.
        let at = SystemTime::now() - age;
        filetime::set_file_mtime(&dir, filetime::FileTime::from_system_time(at)).unwrap();
        dir
    }

    /// A script whose last run left its results in `dir`.
    fn script_with_results(dir: &Path) -> PlaywrightScript {
        let mut script = PlaywrightScript::new("Saved".to_string(), String::new());
        let result = serde_json::json!({
            "passed": true, "tests_passed": 1, "tests_failed": 0, "duration_ms": 1,
            "report_path": dir, "executed_at": "2026-01-01T00:00:00Z",
        });
        script.last_result = Some(serde_json::from_value(result).unwrap());
        script
    }

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    #[test]
    fn only_the_results_of_old_runs_are_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let results = temp.path();
        let old = run_results(results, RESULTS_KEPT_FOR + DAY);
        let recent = run_results(results, RESULTS_KEPT_FOR - DAY);
        let last_of_a_script = run_results(results, RESULTS_KEPT_FOR + DAY);
        // Old as well, but not the results of a run.
        let other = results.join("kept-by-hand");
        fs::rename(run_results(results, RESULTS_KEPT_FOR + DAY), &other).unwrap();
        let mut library = PlaywrightLibrary::default();
        library.scripts.push(script_with_results(&last_of_a_script));

        delete_old_run_results(results, &library, SystemTime::now());

        assert!(!old.exists());
        assert!(recent.join("report.json").is_file());
        assert!(last_of_a_script.join("report.json").is_file());
        assert!(other.join("report.json").is_file());
    }

    #[test]
    fn old_results_are_kept_while_the_library_cannot_be_read() {
        let temp = tempfile::tempdir().unwrap();
        let library = temp.path().join(TESTS_FILE);
        let results = temp.path().join("results");
        let old = run_results(&results, RESULTS_KEPT_FOR + DAY);

        fs::write(&library, "{ damaged").unwrap();
        let new = new_run_results_dir_in(&results, &library);
        assert_eq!(new.parent(), Some(results.as_path()));
        assert!(!new.exists());
        assert!(old.is_dir());

        fs::remove_file(&library).unwrap();
        new_run_results_dir_in(&results, &library);
        assert!(!old.exists());
    }

    #[test]
    fn a_library_that_cannot_be_read_is_not_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(TESTS_FILE);
        let add = |name: &str| {
            change_script_library(&path, |library| {
                let script = PlaywrightScript::new(name.to_string(), String::new());
                library.scripts.push(script);
                Ok(())
            })
        };

        // No file yet is not a damaged one.
        add("first").unwrap();
        add("second").unwrap();
        assert_eq!(read_script_library(&path).unwrap().scripts.len(), 2);

        let whole = fs::read(&path).unwrap();
        let damaged = &whole[..whole.len() / 2];
        fs::write(&path, damaged).unwrap();
        assert!(add("third").unwrap_err().contains("Failed to parse"));
        assert_eq!(fs::read(&path).unwrap(), damaged);

        // A link to itself is there, but cannot be opened.
        #[cfg(unix)]
        {
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&path, &path).unwrap();
            assert!(add("fourth").unwrap_err().contains("Failed to read"));
            assert!(path.is_symlink());
        }
    }

    #[test]
    fn changes_made_at_the_same_time_are_all_saved() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(TESTS_FILE);

        std::thread::scope(|scope| {
            for thread in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    for n in 0..5 {
                        change_script_library(path, |library| {
                            let name = format!("{thread}-{n}");
                            let script = PlaywrightScript::new(name, String::new());
                            library.scripts.push(script);
                            Ok(())
                        })
                        .unwrap();
                    }
                });
            }
        });

        assert_eq!(read_script_library(&path).unwrap().scripts.len(), 40);
    }

    #[test]
    fn a_change_that_fails_is_not_saved() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(TESTS_FILE);

        let failed: Result<(), String> =
            change_script_library(&path, |_| Err("no such script".to_string()));

        assert_eq!(failed.unwrap_err(), "no such script");
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_results_folder_is_not_deleted() {
        let results = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("mine"), "").unwrap();
        let link = results.path().join(Uuid::new_v4().to_string());
        std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
        let later = SystemTime::now() + RESULTS_KEPT_FOR * 2;

        delete_old_run_results(results.path(), &PlaywrightLibrary::default(), later);

        assert!(link.is_symlink());
        assert!(elsewhere.path().join("mine").is_file());
    }
}
