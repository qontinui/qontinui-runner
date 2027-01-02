//! State Explorer Tauri Commands
//!
//! This module provides Tauri commands for the state explorer that
//! enables AI-driven exploration of application states.

use serde::Serialize;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::Runtime;
use tauri::State;
use tracing::{error, info};

use super::CommandResponse;
use crate::commands::compartments::ExecutionCompartment;
use crate::state_explorer::{ExplorationConfig, ExplorationStrategy, ExplorationTask};

/// Start a state exploration task
///
/// Begins exploration of the application using the specified strategy.
/// The task will explore states, capture screenshots, and report discrepancies.
///
/// # Arguments
/// * `config` - Exploration task configuration
/// * `state` - Application state
///
/// # Returns
/// * `Ok(CommandResponse)` - Task started with run_id in data
/// * `Err(String)` - Error if task could not be started
#[tauri::command]
pub async fn start_exploration(
    config: ExplorationConfig,
    execution: State<'_, ExecutionCompartment>,
) -> Result<CommandResponse, String> {
    info!(
        "Starting exploration task for {} with strategy {}",
        config.config_path, config.strategy
    );

    // Validate config path
    if config.config_path.is_empty() {
        return Err("Config path is required".to_string());
    }

    // ExplorationTask is a pre-compartment legacy orchestrator that takes
    // Arc<AppState> directly. Use the explicit `app_state()` escape hatch on
    // the compartment so the dependency stays greppable for a future split.
    let task = ExplorationTask::new(config.clone(), execution.app_state().clone());

    // Run the task asynchronously
    let result = tokio::spawn(async move { task.execute().await }).await;

    match result {
        Ok(Ok(exploration_result)) => {
            info!(
                "Exploration task {} completed: {}",
                exploration_result.run_id, exploration_result.summary
            );

            Ok(CommandResponse {
                success: true,
                message: Some("Exploration task completed".to_string()),
                data: Some(serde_json::to_value(&exploration_result).unwrap_or_default()),
            })
        }
        Ok(Err(e)) => {
            error!("Exploration task failed: {}", e);
            Err(e)
        }
        Err(e) => {
            error!("Exploration task panicked: {}", e);
            Err(format!("Task execution error: {}", e))
        }
    }
}

/// Get available exploration strategies
///
/// Returns a list of available exploration strategies with descriptions.
///
/// # Returns
/// * `Ok(CommandResponse)` - List of strategies in data
#[tauri::command]
pub async fn get_exploration_strategies() -> Result<CommandResponse, String> {
    let strategies = vec![
        serde_json::json!({
            "id": "exhaustive",
            "name": "Exhaustive",
            "description": "Visit every state and transition - complete but slow",
            "recommended_for": "Full exploration runs, nightly builds"
        }),
        serde_json::json!({
            "id": "smoke_test",
            "name": "Smoke Test",
            "description": "Quick path through critical states with descriptions",
            "recommended_for": "Quick checks, CI/CD pipelines"
        }),
        serde_json::json!({
            "id": "regression",
            "name": "Regression",
            "description": "Focus on previously-failed areas",
            "recommended_for": "After fixes, before releases"
        }),
        serde_json::json!({
            "id": "random_walk",
            "name": "Random Walk",
            "description": "Random exploration to discover unexpected behaviors",
            "recommended_for": "Exploratory testing, chaos engineering"
        }),
        serde_json::json!({
            "id": "targeted",
            "name": "Targeted",
            "description": "Explore only specific states/transitions",
            "recommended_for": "Specific feature exploration"
        }),
    ];

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "strategies": strategies })),
    })
}

/// Generate an exploration plan without executing
///
/// Creates an exploration plan showing which states and transitions would be
/// explored with the given configuration. Useful for previewing before running.
///
/// # Arguments
/// * `config` - Exploration task configuration
/// * `state` - Application state
///
/// # Returns
/// * `Ok(CommandResponse)` - Exploration plan in data
/// * `Err(String)` - Error if plan could not be generated
#[tauri::command]
pub async fn preview_exploration_plan(
    config: ExplorationConfig,
    execution: State<'_, ExecutionCompartment>,
) -> Result<CommandResponse, String> {
    info!("Generating exploration plan for {}", config.config_path);

    // Load the current config
    let config_lock =
        crate::safe_lock::safe_lock_or_recover(execution.current_config(), "current_config");
    let qontinui_config = match config_lock.as_ref() {
        Some(c) => c,
        None => {
            return Err("No configuration loaded".to_string());
        }
    };

    // Convert to JSON value for graph building
    let config_value = serde_json::to_value(qontinui_config)
        .map_err(|e| format!("Failed to serialize config: {}", e))?;

    drop(config_lock);

    // Build graph and generate path
    let graph = crate::state_explorer::StateMachineGraph::from_config(&config_value);

    let strategy = ExplorationStrategy::from_str(&config.strategy);
    let mut explorer = crate::state_explorer::StateExplorer::new(graph.clone(), strategy);

    if config.max_states > 0 {
        explorer = explorer.with_max_states(config.max_states);
    }

    if !config.target_state_ids.is_empty() || !config.target_transition_ids.is_empty() {
        explorer = explorer.with_targets(
            config.target_state_ids.clone(),
            config.target_transition_ids.clone(),
        );
    }

    let path = explorer.generate_path();

    let plan = serde_json::json!({
        "strategy": format!("{:?}", strategy),
        "total_states_in_config": graph.states.len(),
        "total_transitions_in_config": graph.transitions.len(),
        "states_to_visit": path.states.len(),
        "transitions_to_explore": path.transitions.len(),
        "estimated_cost": path.estimated_cost,
        "states": path.states,
        "transitions": path.transitions,
    });

    Ok(CommandResponse {
        success: true,
        message: Some(format!(
            "Plan generated: {} states, {} transitions",
            path.states.len(),
            path.transitions.len()
        )),
        data: Some(plan),
    })
}

/// Get exploration history
///
/// Returns a list of past exploration runs.
///
/// # Arguments
/// * `limit` - Maximum number of runs to return (default: 20)
///
/// # Returns
/// * `Ok(CommandResponse)` - List of exploration runs in data
#[tauri::command]
pub async fn get_exploration_history(limit: Option<u32>) -> Result<CommandResponse, String> {
    let limit = limit.unwrap_or(20);

    // Read from exploration reports directory
    let reports_dir = crate::paths::get_state_explorer_dir();

    if !reports_dir.exists() {
        return Ok(CommandResponse {
            success: true,
            message: Some("No exploration history found".to_string()),
            data: Some(serde_json::json!({ "runs": [] })),
        });
    }

    let mut runs = Vec::new();

    if let Ok(entries) = std::fs::read_dir(&reports_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map(|e| e == "json").unwrap_or(false)
                && path
                    .file_name()
                    .map(|n| n.to_string_lossy().starts_with("exploration-report-"))
                    .unwrap_or(false)
            {
                if let Ok(content) = std::fs::read_to_string(&path) {
                    if let Ok(report) = serde_json::from_str::<serde_json::Value>(&content) {
                        runs.push(serde_json::json!({
                            "run_id": report.get("run_id"),
                            "config_name": report.get("config_name"),
                            "strategy": report.get("strategy"),
                            "started_at": report.get("started_at"),
                            "completed_at": report.get("completed_at"),
                            "summary": report.get("summary"),
                            "report_path": path.to_string_lossy(),
                        }));
                    }
                }
            }
        }
    }

    // Sort by started_at descending and limit
    runs.sort_by(|a, b| {
        let a_time = a.get("started_at").and_then(|t| t.as_str()).unwrap_or("");
        let b_time = b.get("started_at").and_then(|t| t.as_str()).unwrap_or("");
        b_time.cmp(a_time)
    });

    runs.truncate(limit as usize);

    Ok(CommandResponse {
        success: true,
        message: Some(format!("Found {} exploration runs", runs.len())),
        data: Some(serde_json::json!({ "runs": runs })),
    })
}

/// Get a specific exploration report
///
/// Returns the full exploration report for a given run ID.
///
/// # Arguments
/// * `run_id` - The exploration run ID
///
/// # Returns
/// * `Ok(CommandResponse)` - Full report in data
/// * `Err(String)` - Error if report not found
#[tauri::command]
pub async fn get_exploration_report(run_id: String) -> Result<CommandResponse, String> {
    let reports_dir = crate::paths::get_state_explorer_dir();
    let report_path = reports_dir.join(format!("exploration-report-{}.json", run_id));

    if !report_path.exists() {
        return Err(format!("Report not found for run ID: {}", run_id));
    }

    let content = std::fs::read_to_string(&report_path)
        .map_err(|e| format!("Failed to read report: {}", e))?;

    let report: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| format!("Failed to parse report: {}", e))?;

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(report),
    })
}

/// Get AI analysis prompt for an exploration report
///
/// Takes an exploration report and returns an AI-ready prompt for analysis.
/// The prompt includes all discrepancies and asks specific analysis questions.
///
/// # Arguments
/// * `run_id` - The exploration run ID
///
/// # Returns
/// * `Ok(CommandResponse)` - AI analysis prompt in data
/// * `Err(String)` - Error if report not found
#[tauri::command]
pub async fn get_exploration_analysis_prompt(run_id: String) -> Result<CommandResponse, String> {
    let reports_dir = crate::paths::get_state_explorer_dir();
    let report_path = reports_dir.join(format!("exploration-report-{}.json", run_id));

    if !report_path.exists() {
        return Err(format!("Report not found for run ID: {}", run_id));
    }

    let content = std::fs::read_to_string(&report_path)
        .map_err(|e| format!("Failed to read report: {}", e))?;

    let report: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| format!("Failed to parse report: {}", e))?;

    // Extract the AI analysis prompt from the report
    let ai_prompt = report
        .get("ai_analysis_prompt")
        .and_then(|p| p.as_str())
        .unwrap_or("No analysis prompt available")
        .to_string();

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "run_id": run_id,
            "prompt": ai_prompt,
        })),
    })
}

/// The old reports in `reports_dir`, by run: each is saved twice, as
/// `exploration-report-<run>.json` and `.md`. Nothing else in the folder is a
/// report, and nothing else may be deleted with them.
fn old_reports(
    reports_dir: &Path,
    older_than_days: u32,
) -> std::io::Result<BTreeMap<OsString, Vec<PathBuf>>> {
    let cutoff = SystemTime::now() - Duration::from_secs(u64::from(older_than_days) * 24 * 60 * 60);
    let mut reports: BTreeMap<OsString, Vec<PathBuf>> = BTreeMap::new();
    for entry in std::fs::read_dir(reports_dir)? {
        let path = entry?.path();
        let is_report = path
            .extension()
            .is_some_and(|ext| ext == "json" || ext == "md")
            && path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("exploration-report-"));
        let is_old = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified < cutoff);
        if let (true, true, Some(run)) = (is_report, is_old, path.file_stem()) {
            reports.entry(run.to_os_string()).or_default().push(path);
        }
    }
    Ok(reports)
}

/// What [`clear_exploration_history`] did, counted in reports.
#[derive(Debug, Default, PartialEq, Serialize)]
struct ClearedReports {
    removed: usize,
    left: usize,
    /// The first reason why a report is left.
    problem: Option<String>,
}

fn clear_old_reports(reports_dir: &Path, older_than_days: u32) -> std::io::Result<ClearedReports> {
    let mut cleared = ClearedReports::default();
    for files in old_reports(reports_dir, older_than_days)?.into_values() {
        let mut gone = true;
        for path in files {
            if let Err(e) = std::fs::remove_file(&path) {
                error!("Failed to delete {}: {}", path.display(), e);
                gone = false;
                cleared
                    .problem
                    .get_or_insert_with(|| format!("{}: {}", path.display(), e));
            }
        }
        if gone {
            cleared.removed += 1;
        } else {
            cleared.left += 1;
        }
    }
    Ok(cleared)
}

/// Count the reports that [`clear_exploration_history`] would delete.
///
/// Read-only. The page names this number in its question before it deletes.
#[tauri::command]
pub async fn count_old_exploration_reports(
    older_than_days: u32,
) -> Result<CommandResponse, String> {
    let count = old_reports(&crate::paths::get_state_explorer_dir(), older_than_days)
        .map_err(|e| format!("The exploration reports could not be read: {}", e))?
        .len();
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "count": count })),
    })
}

/// Clear exploration history
///
/// Removes the exploration reports older than the specified number of days.
/// The screenshots they point to stay.
///
/// # Arguments
/// * `older_than_days` - Remove reports older than this many days (default: 30)
///
/// # Returns
/// * `Ok(CommandResponse)` - Number of reports removed and left; `success` is
///   false when one is left
#[tauri::command]
pub async fn clear_exploration_history(
    older_than_days: Option<u32>,
) -> Result<CommandResponse, String> {
    let cleared = clear_old_reports(
        &crate::paths::get_state_explorer_dir(),
        older_than_days.unwrap_or(30),
    )
    .map_err(|e| format!("The exploration reports could not be read: {}", e))?;

    info!("Cleared old exploration reports: {:?}", cleared);

    Ok(CommandResponse {
        success: cleared.problem.is_none(),
        message: cleared.problem.clone(),
        data: Some(serde_json::to_value(&cleared).map_err(|e| e.to_string())?),
    })
}

/// Build the Tauri plugin that registers this module's command handlers.
pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    PluginBuilder::new("qontinui_state_explorer")
        .invoke_handler(tauri::generate_handler![
            start_exploration,
            get_exploration_strategies,
            preview_exploration_plan,
            get_exploration_history,
            get_exploration_report,
            get_exploration_analysis_prompt,
            count_old_exploration_reports,
            clear_exploration_history,
        ])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_reports_are_counted_once_and_nothing_else_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - Duration::from_secs(40 * 24 * 60 * 60);
        for (name, is_old) in [
            ("exploration-report-a.json", true),
            ("exploration-report-a.md", true),
            ("exploration-report-b.json", true),
            ("exploration-report-new.json", false),
            ("notes.json", true),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, "{}").unwrap();
            if is_old {
                filetime::set_file_mtime(&path, filetime::FileTime::from_system_time(old)).unwrap();
            }
        }

        assert_eq!(old_reports(dir.path(), 30).unwrap().len(), 2);
        let cleared = clear_old_reports(dir.path(), 30).unwrap();
        assert_eq!((cleared.removed, cleared.left), (2, 0));
        assert_eq!(old_reports(dir.path(), 30).unwrap().len(), 0);

        let mut kept: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        kept.sort();
        assert_eq!(kept, ["exploration-report-new.json", "notes.json"]);
    }

    /// A folder that cannot be read is not a folder without old reports.
    #[test]
    fn an_unreadable_folder_is_an_error_and_not_a_zero() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone");
        assert!(old_reports(&missing, 30).is_err());
        assert!(clear_old_reports(&missing, 30).is_err());
    }
}
