//! Configuration management commands
//!
//! This module handles all configuration-related operations including:
//! - Loading and validating YAML configuration files
//! - Managing the current configuration state
//! - Persisting configuration paths and workflow IDs
//! - Auto-load settings

use crate::commands::compartments::{BridgeCompartment, ExecutionCompartment};
use crate::config::{ConfigLoader, QontinuiConfig};
use crate::error::AppError;
use crate::executor::file_logger;
use crate::settings;
use crate::terminal::resume_facts::{effort_for_resume, sniff_resume_facts, ResumeFacts};
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::Runtime;
use tauri::State;
use tracing::{error, info, warn};

use super::CommandResponse;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Load a configuration file from the specified path.
///
/// This command:
/// 1. Loads and validates the YAML configuration
/// 2. Stores it in the app state
/// 3. Persists the path for auto-load functionality
/// 4. Sends the configuration to the Python executor if running
/// 5. Applies current debug settings to the executor
///
/// # Arguments
/// * `path` - Absolute path to the YAML configuration file
/// * `state` - Application state containing config and Python bridge
///
/// # Returns
/// * `Ok(CommandResponse)` - Success with configuration summary
/// * `Err(String)` - Error message if loading fails
#[tauri::command]
pub async fn load_configuration(
    path: String,
    execution: State<'_, ExecutionCompartment>,
    bridge: State<'_, BridgeCompartment>,
) -> Result<CommandResponse, String> {
    info!("Loading configuration from: {}", path);

    // Load the configuration file
    let config = ConfigLoader::load_from_file(&path).map_err(|e| {
        error!("Failed to load configuration from {}: {}", path, e);
        String::from(AppError::ConfigError(format!(
            "Failed to load configuration: {}",
            e
        )))
    })?;

    let summary = config.summary();

    // Create data object with configuration info (including metadata for projectId)
    let config_data = serde_json::json!({
        "metadata": config.metadata.clone(),
        "workflows": config.workflows.clone(),
        "states": config.states.clone(),
        "transitions": config.transitions.clone(),
        "images": config.images.clone(),
        "categories": config.categories.clone()
    });

    // Extract config_id and project_id for run recording
    // Use config name as config_id (or path as fallback)
    let config_id = if !config.metadata.name.is_empty() {
        config.metadata.name.clone()
    } else {
        path.clone()
    };
    let project_id = config.metadata.project_id.clone();

    // Set config context on run recording handler
    {
        let handler = execution.run_recording_handler().clone();
        let config_id_clone = config_id.clone();
        let project_id_clone = project_id.clone();
        tauri::async_runtime::spawn(async move {
            handler.set_config(config_id_clone, project_id_clone).await;
        });
    }

    // Store the configuration
    *crate::safe_lock::safe_lock_or_recover(execution.current_config(), "current_config") =
        Some(config);
    info!(
        "Configuration loaded successfully: {} (config_id: {}, project_id: {:?})",
        summary, config_id, project_id
    );

    // Save the path as the last loaded config
    if let Err(e) = settings::save_last_config_path(&path) {
        warn!("Failed to save last config path: {}", e);
    }

    // Copy config to .dev-logs for Claude Code access
    file_logger::copy_config_file(&path);

    // If Python bridge is running, send the configuration and debug settings
    // NOTE: We use spawn_blocking because PythonBridge methods use block_on internally
    let manager_guard = bridge.bridge_manager().lock().await;
    if let Some(ref manager) = *manager_guard {
        // Use async check to avoid nested runtime panic
        if manager.is_default_bridge_running_async().await {
            let manager_clone = manager.clone();
            let path_clone = path.clone();
            let debug_settings = settings::get_debug_settings();

            spawn_blocking_tracked(move || {
                // First send debug settings to ensure they're applied before config execution
                let _ = manager_clone.with_default_bridge(|bridge| {
                    if let Err(e) = bridge.set_debug_settings(
                        debug_settings.enable_image_debug,
                        debug_settings.top_matches_count,
                    ) {
                        warn!("Failed to send debug settings before config load: {}", e);
                    } else {
                        info!(
                            "Debug settings sent before config load: enable={}, top_matches={}",
                            debug_settings.enable_image_debug, debug_settings.top_matches_count
                        );
                    }
                }); // Ignore errors for debug settings

                manager_clone.with_default_bridge(|bridge| bridge.load_configuration(&path_clone))
            })
            .await
            .map_err(|e| format!("Task join error: {}", e))?
            .map_err(|e| format!("Failed to access bridge: {}", e))?
            .map_err(|e| {
                error!("Failed to send configuration to Python: {}", e);
                format!("Failed to send configuration to Python: {}", e)
            })?;
            info!("Configuration sent to Python executor");
        }
    }

    Ok(CommandResponse {
        success: true,
        message: Some(summary),
        data: Some(config_data),
    })
}

/// Get the currently loaded configuration.
///
/// # Arguments
/// * `state` - Application state containing the current configuration
///
/// # Returns
/// * `Ok(QontinuiConfig)` - The current configuration
/// * `Err(String)` - Error if no configuration is loaded
#[tauri::command]
pub fn get_current_configuration(
    execution: State<'_, ExecutionCompartment>,
) -> Result<QontinuiConfig, String> {
    execution
        .current_config()
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "No configuration loaded".to_string())
}

/// Get the path of the last loaded configuration file.
///
/// Returns the path if it exists and the file is still present on disk.
/// Also returns the last workflow_id and monitor_indices if saved.
///
/// # Returns
/// * `Ok(CommandResponse)` - Success with path, workflow_id, and monitor_indices, or message if not found
/// * `Err(String)` - Error message if settings cannot be read
#[tauri::command]
pub fn get_last_config_path() -> Result<CommandResponse, String> {
    info!("Getting last config path");

    if let Some(path) = settings::get_last_config_path() {
        // Check if the file still exists
        if std::path::Path::new(&path).exists() {
            let workflow_id = settings::get_last_workflow_id();
            let monitor_indices = settings::get_last_monitor_indices();
            // Also provide legacy single monitor_index for backward compatibility
            let monitor_index = monitor_indices.as_ref().and_then(|v| v.first().copied());
            Ok(CommandResponse {
                success: true,
                message: Some(format!("Last config found: {}", path)),
                data: Some(serde_json::json!({
                    "path": path,
                    "workflow_id": workflow_id,
                    "monitor_indices": monitor_indices,
                    "monitor_index": monitor_index
                })),
            })
        } else {
            info!(
                "Last config path exists in settings but file not found: {}",
                path
            );
            Ok(CommandResponse {
                success: false,
                message: Some("Last config file not found".to_string()),
                data: None,
            })
        }
    } else {
        Ok(CommandResponse {
            success: false,
            message: Some("No last config path saved".to_string()),
            data: None,
        })
    }
}

/// Save the last used workflow ID to persistent settings.
///
/// # Arguments
/// * `workflow_id` - The workflow ID to save
///
/// # Returns
/// * `Ok(CommandResponse)` - Success message
/// * `Err(String)` - Error if settings cannot be saved
#[tauri::command]
pub fn save_last_workflow_id(workflow_id: String) -> Result<CommandResponse, String> {
    info!("Saving last workflow ID: {}", workflow_id);

    settings::save_last_workflow_id(&workflow_id)
        .map_err(|e| format!("Failed to save last workflow ID: {}", e))?;

    Ok(CommandResponse {
        success: true,
        message: Some("Last workflow ID saved".to_string()),
        data: None,
    })
}

/// Save the last used monitor index to persistent settings.
///
/// # Arguments
/// * `monitor_index` - The monitor index to save
///
/// # Returns
/// * `Ok(CommandResponse)` - Success message
/// * `Err(String)` - Error if settings cannot be saved
#[tauri::command]
pub fn save_last_monitor_index(monitor_index: i32) -> Result<CommandResponse, String> {
    info!("Saving last monitor index: {}", monitor_index);

    settings::save_last_monitor_index(monitor_index)
        .map_err(|e| format!("Failed to save last monitor index: {}", e))?;

    Ok(CommandResponse {
        success: true,
        message: Some("Last monitor index saved".to_string()),
        data: None,
    })
}

/// Save the last used monitor indices to persistent settings (multi-monitor support).
///
/// # Arguments
/// * `monitor_indices` - Array of monitor indices to save
///
/// # Returns
/// * `Ok(CommandResponse)` - Success message
/// * `Err(String)` - Error if settings cannot be saved
#[tauri::command]
pub fn save_last_monitor_indices(monitor_indices: Vec<i32>) -> Result<CommandResponse, String> {
    info!("Saving last monitor indices: {:?}", monitor_indices);

    settings::save_last_monitor_indices(monitor_indices)
        .map_err(|e| format!("Failed to save last monitor indices: {}", e))?;

    Ok(CommandResponse {
        success: true,
        message: Some("Last monitor indices saved".to_string()),
        data: None,
    })
}

/// Get the auto-load last config setting.
///
/// # Returns
/// * `Ok(CommandResponse)` - Success with enabled status
/// * `Err(String)` - Error message if settings cannot be read
#[tauri::command]
pub fn get_auto_load_last_config() -> Result<CommandResponse, String> {
    let enabled = settings::get_auto_load_last_config();

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "enabled": enabled
        })),
    })
}

/// Save the auto-load last config setting.
///
/// # Arguments
/// * `enabled` - Whether to auto-load the last config on startup
///
/// # Returns
/// * `Ok(CommandResponse)` - Success message
/// * `Err(String)` - Error if settings cannot be saved
#[tauri::command]
pub fn save_auto_load_last_config(enabled: bool) -> Result<CommandResponse, String> {
    info!("Saving auto-load last config setting: {}", enabled);

    settings::save_auto_load_last_config(enabled)
        .map_err(|e| format!("Failed to save auto-load setting: {}", e))?;

    Ok(CommandResponse {
        success: true,
        message: Some(format!(
            "Auto-load last config {}",
            if enabled { "enabled" } else { "disabled" }
        )),
        data: None,
    })
}

/// Get the include summary step by default setting.
///
/// # Returns
/// * `Ok(CommandResponse)` - Success with enabled status
/// * `Err(String)` - Error message if settings cannot be read
#[tauri::command]
pub fn get_include_summary_step_by_default() -> Result<CommandResponse, String> {
    let enabled = settings::get_include_summary_step_by_default();

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "enabled": enabled
        })),
    })
}

/// Save the include summary step by default setting.
///
/// # Arguments
/// * `enabled` - Whether to include AI Summary step in new workflows by default
///
/// # Returns
/// * `Ok(CommandResponse)` - Success message
/// * `Err(String)` - Error if settings cannot be saved
#[tauri::command]
pub fn save_include_summary_step_by_default(enabled: bool) -> Result<CommandResponse, String> {
    info!(
        "Saving include summary step by default setting: {}",
        enabled
    );

    settings::save_include_summary_step_by_default(enabled)
        .map_err(|e| format!("Failed to save include summary step setting: {}", e))?;

    Ok(CommandResponse {
        success: true,
        message: Some(format!(
            "Include summary step by default {}",
            if enabled { "enabled" } else { "disabled" }
        )),
        data: None,
    })
}

/// Get workspace paths for portable operation.
///
/// Returns paths that are dynamically determined based on the runner's location,
/// allowing the app to work on any user's machine without hardcoded paths.
///
/// # Returns
/// * `Ok(CommandResponse)` - Success with paths:
///   - `workspace_root`: Parent directory of the runner (the main project folder)
///   - `dev_logs_path`: Path to .dev-logs directory
///   - `scripts_path`: Path to qontinui-claude-config/scripts
///   - `spawn_script`: Full path to spawn-independent-claude.py
#[tauri::command]
pub fn get_workspace_paths() -> Result<CommandResponse, String> {
    get_workspace_paths_impl().map_err(String::from)
}

fn get_workspace_paths_impl() -> Result<CommandResponse, AppError> {
    // Get the current executable's directory.
    // `?` lifts std::io::Error via the blanket From impl.
    let exe_path = std::env::current_exe()?;

    // The executable is in qontinui-runner/src-tauri/target/debug or release
    // We need to go up to find the qontinui-runner directory, then up again for workspace
    let mut current = exe_path.as_path();

    // Navigate up to find qontinui-runner directory (contains src-tauri)
    let runner_dir = loop {
        if let Some(parent) = current.parent() {
            if parent.join("src-tauri").exists()
                || parent.file_name().is_some_and(|n| n == "qontinui-runner")
            {
                break parent.to_path_buf();
            }
            current = parent;
        } else {
            // Fallback: try to find from current working directory
            let cwd = std::env::current_dir()?;
            break cwd;
        }
    };

    // Workspace root is parent of qontinui-runner
    let workspace_root = runner_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| runner_dir.clone());

    let dev_logs_path = workspace_root.join(".dev-logs");
    let scripts_path = workspace_root
        .join("qontinui-claude-config")
        .join("scripts");
    let spawn_script = scripts_path.join("spawn-independent-claude.py");

    // Convert paths to strings with forward slashes for cross-platform compatibility in prompts
    // But use double backslashes for PowerShell commands on Windows
    let workspace_str = workspace_root.to_string_lossy().to_string();
    let dev_logs_str = dev_logs_path.to_string_lossy().to_string();
    let scripts_str = scripts_path.to_string_lossy().to_string();
    let spawn_script_str = spawn_script.to_string_lossy().to_string();

    // Also provide escaped versions for embedding in PowerShell commands
    let workspace_escaped = workspace_str.replace('\\', "\\\\");
    let dev_logs_escaped = dev_logs_str.replace('\\', "\\\\");
    let spawn_script_escaped = spawn_script_str.replace('\\', "\\\\");

    info!("Workspace paths resolved: root={}", workspace_str);

    Ok(CommandResponse {
        success: true,
        message: Some("Workspace paths resolved".to_string()),
        data: Some(serde_json::json!({
            "workspace_root": workspace_str,
            "dev_logs_path": dev_logs_str,
            "scripts_path": scripts_str,
            "spawn_script": spawn_script_str,
            // Escaped versions for PowerShell
            "workspace_root_escaped": workspace_escaped,
            "dev_logs_path_escaped": dev_logs_escaped,
            "spawn_script_escaped": spawn_script_escaped
        })),
    })
}

/// Get the configured Claude Code config directories.
///
/// # Returns
/// * `Ok(CommandResponse)` - Success with dirs array
#[tauri::command]
pub fn get_claude_config_dirs() -> Result<CommandResponse, String> {
    let dirs = settings::get_claude_config_dirs();

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "dirs": dirs })),
    })
}

/// Save the configured Claude Code config directories.
///
/// Validates that each path has a `projects/` subdirectory before saving.
///
/// # Arguments
/// * `dirs` - List of directory paths to save
///
/// # Returns
/// * `Ok(CommandResponse)` - Success message
/// * `Err(String)` - Error if settings cannot be saved
#[tauri::command]
pub fn save_claude_config_dirs(dirs: Vec<String>) -> Result<CommandResponse, String> {
    info!("Saving {} Claude config dirs", dirs.len());

    // Validate each path has a projects/ subdirectory
    let valid_dirs: Vec<String> = dirs
        .into_iter()
        .filter(|d| std::path::Path::new(d).join("projects").exists())
        .collect();

    settings::save_claude_config_dirs(valid_dirs.clone())
        .map_err(|e| format!("Failed to save Claude config dirs: {}", e))?;

    Ok(CommandResponse {
        success: true,
        message: Some(format!("Saved {} Claude config dirs", valid_dirs.len())),
        data: Some(serde_json::json!({ "dirs": valid_dirs })),
    })
}

/// Get custom launch commands per account config directory.
#[tauri::command]
pub fn get_claude_account_launch_commands() -> Result<CommandResponse, String> {
    let commands = settings::get_claude_account_launch_commands();

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "commands": commands })),
    })
}

/// Save custom launch commands per account config directory.
///
/// # Arguments
/// * `commands` - Map of config_dir path -> shell command
#[tauri::command]
pub fn save_claude_account_launch_commands(
    commands: std::collections::HashMap<String, String>,
) -> Result<CommandResponse, String> {
    info!("Saving {} account launch commands", commands.len());

    settings::save_claude_account_launch_commands(commands.clone())
        .map_err(|e| format!("Failed to save account launch commands: {}", e))?;

    Ok(CommandResponse {
        success: true,
        message: Some(format!("Saved {} account launch commands", commands.len())),
        data: Some(serde_json::json!({ "commands": commands })),
    })
}

/// Get the default AI launch command template (`None` = built-in default).
#[tauri::command]
pub fn get_claude_default_launch_command() -> Result<CommandResponse, String> {
    let command = settings::get_claude_default_launch_command();

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "command": command })),
    })
}

/// Save the default AI launch command template.
///
/// # Arguments
/// * `command` - Template typed into new AI terminals; empty/whitespace clears
///   the override back to the built-in default.
#[tauri::command]
pub fn save_claude_default_launch_command(
    command: Option<String>,
) -> Result<CommandResponse, String> {
    let normalized = command
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty());
    info!("Saving default AI launch command: {:?}", normalized);

    settings::save_claude_default_launch_command(normalized.clone())
        .map_err(|e| format!("Failed to save default AI launch command: {}", e))?;

    Ok(CommandResponse {
        success: true,
        message: Some("Saved default AI launch command".to_string()),
        data: Some(serde_json::json!({ "command": normalized })),
    })
}

/// Get the model gateway declaration (`settings.model_gateway`). See
/// [`crate::model_gateway`]. The api-key-helper is a command line, not a key:
/// no secret is returned.
#[tauri::command]
pub fn get_model_gateway() -> Result<CommandResponse, String> {
    let gateway = settings::get_model_gateway();
    // The tri-state answer (`model_gateway::GatewayState`): an unreadable file
    // or a reset with the sticky marker present reads "unknown", not "none".
    let (state, problem) = match crate::model_gateway::state() {
        crate::model_gateway::GatewayState::NotDeclared => ("not_declared", None),
        crate::model_gateway::GatewayState::Declared(s) => ("declared", s.validate().err()),
        crate::model_gateway::GatewayState::Unknown(reason) => ("unknown", Some(reason)),
    };
    Ok(CommandResponse {
        success: true,
        message: problem.clone(),
        data: Some(serde_json::json!({
            "gateway": gateway,
            "state": state,
            "marker": crate::model_gateway::marker_info(),
            "declared": state != "not_declared",
            "valid": problem.is_none(),
        })),
    })
}

/// Save the model gateway declaration. An empty `base_url` clears it. An
/// invalid declaration is refused with the reason and nothing is written.
#[tauri::command]
pub fn save_model_gateway(
    gateway: crate::model_gateway::ModelGatewaySettings,
) -> Result<CommandResponse, String> {
    let stored = settings::save_model_gateway(gateway)?;
    info!(
        "Saved model gateway: declared={} headers={} helper={}",
        stored.is_declared(),
        stored.headers.len(),
        stored.api_key_helper.is_some()
    );
    Ok(CommandResponse {
        success: true,
        message: Some("Saved model gateway".to_string()),
        data: Some(serde_json::json!({ "gateway": stored })),
    })
}

/// Get the session permission posture (`settings.claude_session_permission`).
#[tauri::command]
pub fn get_claude_session_permission() -> Result<CommandResponse, String> {
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "permission": settings::get_claude_session_permission(),
        })),
    })
}

/// Save the session permission posture: `{"mode":"site_default"}` or
/// `{"mode":"allow_list","tools":[…]}`.
#[tauri::command]
pub fn save_claude_session_permission(
    permission: crate::session::launch_spec::SessionPermissionSetting,
) -> Result<CommandResponse, String> {
    let stored = settings::save_claude_session_permission(permission)?;
    info!("Saved session permission posture: {:?}", stored);
    Ok(CommandResponse {
        success: true,
        message: Some("Saved session permission posture".to_string()),
        data: Some(serde_json::json!({ "permission": stored })),
    })
}

/// Build the PTY launch command for a new AI session of `provider`, routed
/// through the shared launch-spec builder ([`crate::session::launch_spec`]).
///
/// This is the single source of truth for the #779 frontend `aiLaunchCommand.ts`
/// (now a thin wrapper): every CLI spelling comes from `provider`'s CLI profile,
/// and for a Claude launch the operator's per-account override and
/// machine-global `claude_default_launch_command` flags layer in here, so the
/// PTY-typed spawn and the argv spawn sites can never drift.
///
/// # Arguments
/// * `provider` - The CLI profile id to launch (`"claude"`, `"codex"`). An
///   unknown id is refused rather than launched as another CLI.
/// * `config_dir` - The account dir, env-prefixed through the profile's account
///   variable (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`); for Claude it also selects
///   the per-account override template. `None` launches under the CLI's own
///   default account.
/// * `session_id` - Fresh UUIDv4 minted by the frontend (it needs the id
///   synchronously to record the tab), pinned as `--session-id`/`{sessionId}`
///   when the profile pins.
/// * `is_windows` - PowerShell (`$env:…`) vs POSIX (`VAR=…`) env-prefix + quoting.
///
/// Returns `{ command, pinnedSessionId }` matching the `AiLaunchCommand` TS
/// contract. `pinnedSessionId` is the passed `session_id` only when the command
/// actually pins it. It is `null` for a profile that reads its id back (Codex
/// mints its own; the runner records it once its identity shim signals the
/// start) and when a Claude per-account override was an opaque alias returned
/// verbatim (no pin). The alias case is detected the way the frontend did: a
/// pinned command contains the id; a verbatim alias does not.
#[tauri::command]
pub fn build_ai_launch_command(
    provider: String,
    config_dir: Option<String>,
    session_id: Option<String>,
    is_windows: bool,
) -> Result<CommandResponse, String> {
    use crate::session::launch_spec::{render_pty_command, LaunchConfig, LaunchSpec};

    let profile = qontinui_runner_lib::cli_profile::profile_for(&provider)
        .ok_or_else(|| format!("no CLI profile for provider {provider:?}; nothing launched"))?;
    let config_dir = config_dir.filter(|d| !d.trim().is_empty());
    // A declared model gateway owns the session's account: the typed
    // `CLAUDE_CONFIG_DIR` prefix names the gateway config dir, never the
    // subscription account the UI picked (`crate::model_gateway`). A gateway
    // whose dir could not be prepared, or is unresolved, refuses (review N1).
    // Only Claude speaks the gateway's protocol, so while one is declared (or
    // its state is unresolved) another CLI is refused rather than launched
    // straight at its vendor — the same rule the resume renderer applies.
    let gateway_declared = crate::model_gateway::gateway_declared();
    if gateway_declared && profile.id != qontinui_runner_lib::cli_profile::claude::ID {
        return Err(format!(
            "refusing to launch a {} session: a model gateway is configured and only Claude \
             sessions can route through it",
            profile.id
        ));
    }
    let config_dir = if gateway_declared {
        if let Some(refusal) = crate::model_gateway::spawn_refusal() {
            return Err(refusal);
        }
        Some(gateway_launch_dir(
            gateway_declared,
            crate::model_gateway::session_config_dir_override(),
            config_dir.unwrap_or_default(),
        )?)
    } else {
        config_dir
    };
    if let Some(dir) = &config_dir {
        crate::session::launch_spec::check_shell_safe_path(dir)?;
    }
    let cfg = LaunchConfig::from_settings(config_dir.as_deref());
    let spec = LaunchSpec {
        provider: profile,
        config_dir,
        session_id: session_id.clone(),
        ..Default::default()
    };
    let mut command = render_pty_command(&spec, &cfg, is_windows);
    if gateway_declared {
        // Clear vendor env the pane's shell may hold (review N2).
        command = format!(
            "{}{command}",
            crate::model_gateway::env_scrub_prefix(is_windows)
        );
    }

    let pinned_session_id = match &session_id {
        Some(id) if spec.pins_session_id() && command.contains(id.as_str()) => Some(id.clone()),
        _ => None,
    };

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "command": command,
            "pinnedSessionId": pinned_session_id,
        })),
    })
}

/// The config dir a typed launch/resume uses: the gateway dir when a gateway is
/// declared (refusing when it could not be prepared — never the account dir),
/// else the caller's.
fn gateway_launch_dir(
    gateway_declared: bool,
    gateway_dir: Option<String>,
    account_dir: String,
) -> Result<String, String> {
    if !gateway_declared {
        return Ok(account_dir);
    }
    gateway_dir.ok_or_else(|| {
        "refusing to type a claude command: a model gateway is declared but its session \
         config dir could not be prepared"
            .to_string()
    })
}

/// Render the shell command a restored or operator-resumed Claude tab types:
/// `[env…] claude <permission> --resume <id>` (review H1).
///
/// Every typed resume goes through here, so the frontend never decides the two
/// things it must not get wrong:
///
/// - **The config dir.** A declared model gateway replaces the recorded
///   subscription dir with the gateway config dir, so a subscription token can
///   never ride a gateway-routed session. An unresolved gateway refuses.
/// - **The permission posture.** Bypass by default; `dontAsk` plus the
///   operator's allow-list when selected.
///
/// `full_resume` adds the resume-size thresholds that suppress the CLI's
/// "Resume from summary?" picker for an unattended restore (#548 item 3).
/// Templates are deliberately not applied: a resume never layered the
/// operator's launch template, and an opaque alias cannot carry `--resume`.
///
/// `gate_id` + `gate_device_id` re-inject a resumed gate continuation's
/// `QONTINUI_GATE_ID` / `QONTINUI_GATE_DEVICE_ID`, so the session can still
/// report its own work outcome (plan 2026-10-03 D3). Both or neither — coord
/// accepts neither half alone — and only as well-formed UUIDs.
///
/// `resume_args` are the persisted launch's replayable flags (see
/// [`replayable_resume_args`]); absent or empty types the default resume.
///
/// `working_dir` is where the session ran, which names its transcript; without
/// it the transcript is found by id. The resume carries the model and effort
/// that transcript last recorded ([`render_ai_resume_command`]). Async, because
/// a synchronous command runs on the main thread and that read can be tens of
/// megabytes.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn build_ai_resume_command(
    session_id: String,
    provider: Option<String>,
    config_dir: Option<String>,
    is_windows: bool,
    full_resume: bool,
    gate_id: Option<String>,
    gate_device_id: Option<String>,
    resume_args: Option<Vec<String>>,
    working_dir: Option<String>,
) -> Result<CommandResponse, String> {
    if let Some(refusal) = crate::model_gateway::spawn_refusal() {
        return Err(refusal);
    }
    let provider = provider.as_deref().unwrap_or("claude");
    let gateway_declared = crate::model_gateway::gateway_declared();
    let gateway_dir = crate::model_gateway::session_config_dir_override();
    let facts = resume_command_facts(
        &session_id,
        provider,
        resume_config_dir(
            config_dir.as_deref(),
            gateway_declared,
            gateway_dir.as_deref(),
        )?,
        working_dir.as_deref(),
    )
    .await;
    let command = render_ai_resume_command(
        &session_id,
        provider,
        config_dir.as_deref(),
        gateway_declared,
        gateway_dir.as_deref(),
        is_windows,
        full_resume,
        &settings::get_claude_session_permission(),
        resume_args.as_deref().unwrap_or_default(),
        &facts,
    )?;
    let (gate_prefix, gate_suffix) =
        resume_gate_env(gate_id.as_deref(), gate_device_id.as_deref(), is_windows);
    let command = format!("{gate_prefix}{command}{gate_suffix}");
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "command": command })),
    })
}

/// What the session's transcript says its resume must re-apply. The id and the
/// provider arrive over IPC, so a file is looked for only for an id that is
/// safe to put in a path and a provider whose transcripts have the layout the
/// reader knows (a row recorded before providers existed is Claude's); anything
/// else knows nothing, and the renderer decides whether to refuse it.
async fn resume_command_facts(
    session_id: &str,
    provider: &str,
    config_dir: Option<&str>,
    working_dir: Option<&str>,
) -> ResumeFacts {
    use qontinui_runner_lib::cli_profile;
    let profile_id = match provider.trim() {
        "" => cli_profile::claude::ID,
        named => named,
    };
    let readable = cli_profile::profile_for(profile_id)
        .is_some_and(qontinui_runner_lib::session_archive::discovery::sweeps_profile);
    if !readable || !cli_profile::is_valid_session_id(session_id) {
        return ResumeFacts::default();
    }
    sniff_resume_facts(config_dir, working_dir, session_id).await
}

/// The config dir a typed resume runs under: a declared gateway's own dir wins
/// over whatever account the tab recorded, and a declared gateway without a
/// prepared dir refuses (review N1). `None` = the shell's ambient account.
fn resume_config_dir<'a>(
    recorded: Option<&'a str>,
    gateway_declared: bool,
    gateway_config_dir: Option<&'a str>,
) -> Result<Option<&'a str>, String> {
    let dir = if gateway_declared {
        Some(gateway_config_dir.ok_or_else(|| {
            "refusing to resume: a model gateway is declared but its session config dir could \
             not be prepared"
                .to_string()
        })?)
    } else {
        recorded
    };
    Ok(dir.map(str::trim).filter(|d| !d.is_empty()))
}

/// The gate-identity env a resumed continuation is typed with, as a
/// `(prefix, suffix)` pair: both `QONTINUI_GATE_ID` and
/// `QONTINUI_GATE_DEVICE_ID`, or nothing. Each value is interpolated into a
/// shell command, so only a well-formed UUID is accepted, and it is re-printed
/// in canonical form.
///
/// The prefix goes ahead of the renderer's own prefix: a posix assignment
/// before `env` is inherited by it, and a PowerShell `$env:` statement is a
/// statement. A PowerShell `$env:` assignment outlives the command, so on
/// Windows the suffix clears both once `claude` returns — otherwise a later,
/// unrelated `claude` typed into the same pane would report to this gate.
pub(crate) fn resume_gate_env(
    gate_id: Option<&str>,
    gate_device_id: Option<&str>,
    is_windows: bool,
) -> (String, String) {
    let parse = |v: Option<&str>| v.map(str::trim).and_then(|v| uuid::Uuid::parse_str(v).ok());
    let (Some(gate), Some(device)) = (parse(gate_id), parse(gate_device_id)) else {
        return (String::new(), String::new());
    };
    let vars = [
        ("QONTINUI_GATE_ID", gate),
        ("QONTINUI_GATE_DEVICE_ID", device),
    ];
    if is_windows {
        let prefix = vars
            .iter()
            .map(|(var, id)| format!("$env:{var}=\"{id}\"; "))
            .collect();
        let suffix = format!(
            "; Remove-Item Env:{}, Env:{} -ErrorAction SilentlyContinue",
            vars[0].0, vars[1].0
        );
        (prefix, suffix)
    } else {
        let prefix = vars
            .iter()
            .map(|(var, id)| format!("{var}=\"{id}\" "))
            .collect();
        (prefix, String::new())
    }
}

/// The persisted launch's flags a resume replays (plan
/// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`, Phase 6
/// / D11), split into the `extra_required` tail and the two flags the renderer
/// decides itself.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReplayedResume {
    /// Every replayed flag except `--permission-mode` and `--model`.
    pub(crate) flags: Vec<String>,
    /// The replayed `--model` value, when the launch named one.
    pub(crate) model: Option<String>,
    /// The replayed `--permission-mode` value, when the launch named one.
    pub(crate) permission_mode: Option<String>,
}

/// Re-derive [`ReplayedResume`] from the flags a caller offers.
///
/// The args come over IPC, so they are put through the SAME replay rules the
/// runner derived them with ([`crate::session::resume_argv::replay_args`]):
/// only allowlisted flags survive (a `--settings`, `--mcp-config` or
/// `--plugin-dir` is dropped with its value), every token must be shell-inert,
/// and any refusal refuses the WHOLE replay — never escaped.
pub(crate) fn replayable_resume_args(
    resume_args: &[String],
    session_id: &str,
) -> Result<ReplayedResume, String> {
    if resume_args.is_empty() {
        return Ok(ReplayedResume::default());
    }
    let replay =
        crate::session::resume_argv::replay_args(resume_args, session_id, None).map_err(|why| {
            format!("refusing to resume: the replayed launch flags are refused ({why})")
        })?;
    let mut out = ReplayedResume::default();
    let mut args = replay.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--permission-mode" {
            out.permission_mode = args.next();
        } else if let Some(mode) = arg.strip_prefix("--permission-mode=") {
            out.permission_mode = Some(mode.to_string());
        } else if arg == "--model" {
            out.model = args.next();
        } else if let Some(model) = arg.strip_prefix("--model=") {
            out.model = Some(model.to_string());
        } else {
            out.flags.push(arg);
        }
    }
    Ok(out)
}

/// The rendered resume with the launch's own permission mode in place of the
/// site default — only under the site-default posture, where the default is
/// `bypassPermissions` and every replayable mode
/// ([`crate::session::resume_argv::PERMISSION_MODES`]) is at most as
/// permissive. Under the operator's allow-list posture the allow-list wins and
/// the replayed mode is dropped.
fn apply_replayed_permission_mode(
    body: String,
    mode: Option<&str>,
    posture: &crate::session::launch_spec::SessionPermissionSetting,
) -> Result<String, String> {
    use crate::session::launch_spec::SessionPermissionSetting;
    let Some(mode) = mode.filter(|m| *m != "bypassPermissions") else {
        return Ok(body);
    };
    if !matches!(posture, SessionPermissionSetting::SiteDefault) {
        return Ok(body);
    }
    const SITE_DEFAULT: &str = "--permission-mode bypassPermissions";
    if body.matches(SITE_DEFAULT).count() != 1 {
        return Err(
            "refusing to resume: the replayed permission mode could not be applied".to_string(),
        );
    }
    Ok(body.replacen(SITE_DEFAULT, &format!("--permission-mode {mode}"), 1))
}

/// The `--model` a typed resume renders.
///
/// - After a `/model` switch no turn has followed, the account's default is the
///   switched model and every id at hand is older, so no flag is rendered.
/// - `opusplan` names a policy (one model to plan, another to execute), and the
///   transcript records only whichever model answered last. A launch that chose
///   it keeps it, even when turns followed a later `/model` switch: the read
///   stops at the last turn and does not see that switch.
/// - Otherwise the transcript's model, else the launch's.
fn resume_model(launched: Option<String>, facts: &ResumeFacts) -> Option<String> {
    match launched {
        _ if facts.model_since_saved_as_default => None,
        Some(policy) if policy.starts_with("opusplan") => Some(policy),
        launched => facts.model.clone().or(launched),
    }
}

/// Pure core of [`build_ai_resume_command`].
///
/// `facts` are what the session's transcript last recorded. Its model beats a
/// replayed launch `--model`, which is older ([`resume_model`]). Its effort renders through the one rule every resume shares
/// ([`effort_for_resume`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_ai_resume_command(
    session_id: &str,
    provider: &str,
    recorded_config_dir: Option<&str>,
    gateway_declared: bool,
    gateway_config_dir: Option<&str>,
    is_windows: bool,
    full_resume: bool,
    posture: &crate::session::launch_spec::SessionPermissionSetting,
    resume_args: &[String],
    facts: &ResumeFacts,
) -> Result<String, String> {
    use crate::session::launch_spec::{
        render_pty_command, LaunchConfig, LaunchSpec, PermissionMode,
    };
    if session_id.is_empty()
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "refusing to resume: invalid session id '{session_id}'"
        ));
    }
    // Only Claude speaks the gateway's protocol (review N7): another
    // provider's resume is refused while a gateway is declared.
    let provider = provider.trim();
    if gateway_declared && !provider.is_empty() && provider != "claude" {
        return Err(format!(
            "refusing to resume a {provider} session: a model gateway is configured and only \
             Claude sessions can route through it"
        ));
    }
    // The resume line is the provider's own: a row recorded before providers
    // existed is a Claude row; a provider with no profile, or whose profile
    // does not promise the conversation back by id (`restore_tier`), is
    // refused rather than typed as another CLI's resume.
    let profile_id = if provider.is_empty() {
        qontinui_runner_lib::cli_profile::claude::ID
    } else {
        provider
    };
    let profile = qontinui_runner_lib::cli_profile::profile_for(profile_id)
        .ok_or_else(|| format!("refusing to resume: no CLI profile for provider {profile_id:?}"))?;
    if qontinui_runner_lib::cli_profile::restore_tier(profile)
        != qontinui_types::cli_session::RestoreTier::Full
    {
        return Err(format!(
            "refusing to resume a {profile_id} session: its CLI profile does not promise the \
             conversation back by id"
        ));
    }
    let config_dir = resume_config_dir(recorded_config_dir, gateway_declared, gateway_config_dir)?;
    if let Some(dir) = config_dir {
        crate::session::launch_spec::check_shell_safe_path(dir)?;
    }
    let replayed = replayable_resume_args(resume_args, session_id)?;
    let spec = LaunchSpec {
        provider: profile,
        config_dir: config_dir.map(str::to_string),
        permission: PermissionMode::BypassPermissions,
        resume_id: Some(session_id.to_string()),
        model: resume_model(replayed.model, facts),
        effort: effort_for_resume(None, &facts.effort),
        extra_required: replayed.flags,
        ..Default::default()
    };
    let cfg = LaunchConfig {
        default_template: None,
        account_command: None,
        session_permission: posture.clone(),
    };
    let body = apply_replayed_permission_mode(
        render_pty_command(&spec, &cfg, is_windows),
        replayed.permission_mode.as_deref(),
        posture,
    )?;
    let mut prefix = if gateway_declared {
        // Clear vendor env the pane's shell may hold (review N2).
        crate::model_gateway::env_scrub_prefix(is_windows)
    } else {
        String::new()
    };
    if full_resume {
        for var in [
            "CLAUDE_CODE_RESUME_TOKEN_THRESHOLD",
            "CLAUDE_CODE_RESUME_THRESHOLD_MINUTES",
        ] {
            if is_windows {
                prefix.push_str(&format!("$env:{var}=\"999999999\"; "));
            } else {
                prefix.push_str(&format!("{var}=\"999999999\" "));
            }
        }
    }
    Ok(format!("{prefix}{body}"))
}

pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    PluginBuilder::new("qontinui_config")
        .invoke_handler(tauri::generate_handler![
            load_configuration,
            get_current_configuration,
            get_last_config_path,
            save_last_workflow_id,
            save_last_monitor_index,
            save_last_monitor_indices,
            get_auto_load_last_config,
            save_auto_load_last_config,
            get_include_summary_step_by_default,
            save_include_summary_step_by_default,
            get_workspace_paths,
            get_claude_config_dirs,
            save_claude_config_dirs,
            get_claude_account_launch_commands,
            save_claude_account_launch_commands,
            get_claude_default_launch_command,
            save_claude_default_launch_command,
            get_model_gateway,
            save_model_gateway,
            get_claude_session_permission,
            save_claude_session_permission,
            build_ai_resume_command,
            build_ai_launch_command,
        ])
        .build()
}

#[cfg(test)]
mod resume_render_tests {
    use super::{
        build_ai_resume_command, render_ai_resume_command, resume_command_facts, resume_config_dir,
        resume_gate_env,
    };
    use crate::session::launch_spec::SessionPermissionSetting;
    use crate::terminal::resume_facts::{ResumeFacts, TranscriptEffort};

    const NOTHING_KNOWN: ResumeFacts = ResumeFacts {
        model: None,
        model_since_saved_as_default: false,
        effort: TranscriptEffort::NoRecord,
    };

    const SID: &str = "230feb99-2dd7-42d7-92bc-6d36c1883089";

    /// Phase 6: a persisted launch's allowlisted flags ride the resume; its
    /// restrictive permission mode replaces the site default (never under the
    /// operator's allow-list); a non-allowlisted flag is dropped; a non-inert
    /// token refuses the whole replay.
    #[test]
    fn replayed_launch_args_ride_the_resume_under_the_rendered_posture() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let render = |a: &[String], posture: &SessionPermissionSetting| {
            render_ai_resume_command(
                SID,
                "claude",
                None,
                false,
                None,
                false,
                false,
                posture,
                a,
                &NOTHING_KNOWN,
            )
        };
        let site = SessionPermissionSetting::default();

        let cmd = render(
            &args(&[
                "--model",
                "opus",
                "--permission-mode",
                "plan",
                "--add-dir",
                "/srv/x",
            ]),
            &site,
        )
        .expect("renders");
        assert!(cmd.contains(&format!("--resume {SID}")), "{cmd}");
        assert!(cmd.contains("--model opus"), "{cmd}");
        assert!(cmd.contains("--add-dir /srv/x"), "{cmd}");
        assert!(
            cmd.contains("--permission-mode plan"),
            "the launch's stricter mode wins: {cmd}"
        );
        assert!(!cmd.contains("bypassPermissions"), "{cmd}");
        assert_eq!(cmd.matches("--permission-mode").count(), 1, "{cmd}");

        // Under the operator's allow-list the allow-list wins.
        let allow = SessionPermissionSetting::AllowList {
            tools: vec!["Read".to_string()],
        };
        let cmd = render(&args(&["--permission-mode", "plan"]), &allow).expect("renders");
        assert!(cmd.contains("--permission-mode dontAsk"), "{cmd}");
        assert!(!cmd.contains("plan"), "{cmd}");

        // A flag outside the replay allowlist never reaches the command.
        let cmd = render(
            &args(&["--settings", "/tmp/x.json", "--model", "opus"]),
            &site,
        )
        .expect("renders");
        assert!(
            !cmd.contains("--settings") && !cmd.contains("/tmp/x.json"),
            "{cmd}"
        );
        assert!(cmd.contains("--model opus"), "{cmd}");

        // A non-inert token refuses the whole replay.
        assert!(render(&args(&["--add-dir", "/srv/my project"]), &site).is_err());
    }

    fn facts(model: Option<&str>, effort: TranscriptEffort) -> ResumeFacts {
        ResumeFacts {
            model: model.map(str::to_string),
            effort,
            ..NOTHING_KNOWN
        }
    }

    fn render_with(resume_args: &[&str], facts: &ResumeFacts) -> String {
        let args: Vec<String> = resume_args.iter().map(|s| s.to_string()).collect();
        let site = SessionPermissionSetting::SiteDefault;
        render_ai_resume_command(
            SID, "claude", None, false, None, false, false, &site, &args, facts,
        )
        .expect("renders")
    }

    /// The resume carries the model and effort the transcript recorded, each
    /// once and ahead of `--resume`; what it does not know renders no flag.
    #[test]
    fn the_transcripts_model_and_effort_ride_the_resume() {
        let cmd = render_with(
            &[],
            &facts(Some("claude-opus-5-5"), TranscriptEffort::Level("max")),
        );
        assert!(
            cmd.ends_with(&format!(
                "--model claude-opus-5-5 --effort max --resume {SID}"
            )),
            "{cmd}"
        );
        for unknown in [
            TranscriptEffort::NoRecord,
            TranscriptEffort::Unrecognised("--dangerously-skip-permissions".to_string()),
        ] {
            let cmd = render_with(&[], &facts(None, unknown));
            assert!(
                !cmd.contains("--effort") && !cmd.contains("--model") && !cmd.contains("dangerous"),
                "{cmd}"
            );
        }
    }

    /// The CLI takes the last `--model`, so two would resume a session that
    /// switched models on the one it was launched with.
    #[test]
    fn the_transcripts_model_replaces_the_launch_one() {
        let known = facts(Some("claude-opus-5-5"), TranscriptEffort::NoRecord);
        for launch in [&["--model", "sonnet"][..], &["--model=sonnet"][..]] {
            let mut args = launch.to_vec();
            args.extend(["--fallback-model", "haiku"]);

            let cmd = render_with(&args, &known);
            assert_eq!(cmd.matches("--model").count(), 1, "{cmd}");
            assert!(cmd.contains("--model claude-opus-5-5"), "{cmd}");
            assert!(cmd.contains("--fallback-model haiku"), "{cmd}");

            let cmd = render_with(&args, &NOTHING_KNOWN);
            assert_eq!(cmd.matches("--model").count(), 1, "{cmd}");
            assert!(cmd.contains("--model sonnet"), "{cmd}");
            assert!(cmd.contains("--fallback-model haiku"), "{cmd}");
        }
    }

    #[test]
    fn a_launch_policy_and_a_later_switch_beat_the_transcripts_model() {
        let known = facts(Some("claude-opus-5-5"), TranscriptEffort::Level("high"));
        let cmd = render_with(&["--model", "opusplan"], &known);
        assert_eq!(cmd.matches("--model").count(), 1, "{cmd}");
        assert!(cmd.contains("--model opusplan"), "{cmd}");

        let switched = ResumeFacts {
            model_since_saved_as_default: true,
            ..known
        };
        for launch in [
            &[][..],
            &["--model", "sonnet"][..],
            &["--model", "opusplan"][..],
        ] {
            let cmd = render_with(launch, &switched);
            assert!(!cmd.contains("--model"), "{cmd}");
            assert!(cmd.contains("--effort high"), "{cmd}");
        }
    }

    #[test]
    fn a_declared_gateways_dir_is_where_the_transcript_is_read() {
        assert_eq!(
            resume_config_dir(Some("/account"), true, Some("/gateway")),
            Ok(Some("/gateway"))
        );
        assert_eq!(
            resume_config_dir(Some("/account"), false, Some("/gateway")),
            Ok(Some("/account"))
        );
        assert_eq!(resume_config_dir(Some("  "), false, None), Ok(None));
        assert!(resume_config_dir(Some("/account"), true, None).is_err());
    }

    fn write_transcript(config_dir: &std::path::Path, cwd: &str, id: &str) {
        let path = crate::terminal::transcript::session_transcript_path(config_dir, cwd, id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let entry = serde_json::json!({"type": "assistant", "effort": "max",
            "message": {"model": "claude-opus-5-5", "content": []}});
        std::fs::write(path, format!("{entry}\n")).unwrap();
    }

    /// The whole command, off a transcript on disk: found by the working dir,
    /// or by id without one, with the gate identity still around it.
    #[test]
    fn build_ai_resume_command_reads_the_sessions_transcript() {
        let _amb = crate::test_env::isolated_ambient();
        let account = tempfile::tempdir().unwrap();
        let build = |working_dir: Option<&str>| {
            let response = tauri::async_runtime::block_on(build_ai_resume_command(
                SID.to_string(),
                None,
                account.path().to_str().map(str::to_string),
                false,
                false,
                Some(GATE.to_string()),
                Some(DEVICE.to_string()),
                None,
                working_dir.map(str::to_string),
            ))
            .expect("renders");
            response.data.unwrap()["command"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let cmd = build(Some("/work/a"));
        assert!(
            !cmd.contains("--effort") && !cmd.contains("--model"),
            "no transcript: {cmd}"
        );
        write_transcript(account.path(), "/work/a", SID);
        for working_dir in [Some("/work/a"), Some("/moved"), None] {
            let cmd = build(working_dir);
            assert!(
                cmd.starts_with(&format!("QONTINUI_GATE_ID=\"{GATE}\" ")),
                "{cmd}"
            );
            assert!(
                cmd.ends_with(&format!(
                    "--model claude-opus-5-5 --effort max --resume {SID}"
                )),
                "{working_dir:?}: {cmd}"
            );
        }
    }

    /// The id and provider come over IPC: neither a path in the id nor another
    /// provider's session makes the runner read a file.
    #[test]
    fn resume_facts_are_read_only_for_a_safe_id_and_a_known_layout() {
        let _amb = crate::test_env::isolated_ambient();
        let account = tempfile::tempdir().unwrap();
        let dir = account.path().to_str();
        let read = |id: &str, provider: &str| {
            tauri::async_runtime::block_on(resume_command_facts(id, provider, dir, Some("/work/a")))
        };
        write_transcript(account.path(), "/work/a", SID);
        write_transcript(account.path(), "/work/a", "../outside");
        assert_eq!(read(SID, "claude").effort, TranscriptEffort::Level("max"));
        assert_eq!(read(SID, "").effort, TranscriptEffort::Level("max"));
        assert_eq!(read("../outside", "claude"), NOTHING_KNOWN);
        assert_eq!(
            read(SID, qontinui_runner_lib::cli_profile::codex::ID),
            NOTHING_KNOWN
        );
    }

    /// The non-gateway, bypass case types exactly what the frontend used to.
    #[test]
    fn default_resume_matches_the_historical_typed_command() {
        let cmd = render_ai_resume_command(
            SID,
            "claude",
            Some("/home/user/.claude"),
            false,
            None,
            false,
            true,
            &SessionPermissionSetting::SiteDefault,
            &[],
            &NOTHING_KNOWN,
        )
        .unwrap();
        assert_eq!(
            cmd,
            format!(
                "CLAUDE_CODE_RESUME_TOKEN_THRESHOLD=\"999999999\" \
                 CLAUDE_CODE_RESUME_THRESHOLD_MINUTES=\"999999999\" \
                 CLAUDE_CONFIG_DIR=\"/home/user/.claude\" claude --teammate-mode in-process \
                 --permission-mode bypassPermissions --resume {SID}"
            )
        );
        let summary = render_ai_resume_command(
            SID,
            "claude",
            None,
            false,
            None,
            false,
            false,
            &Default::default(),
            &[],
            &NOTHING_KNOWN,
        )
        .unwrap();
        assert_eq!(
            summary,
            format!("claude --teammate-mode in-process --permission-mode bypassPermissions --resume {SID}")
        );
    }

    /// Review H1: under a gateway the recorded subscription dir is replaced by
    /// the gateway config dir — a subscription token never rides the session.
    #[test]
    fn gateway_dir_replaces_the_recorded_subscription_dir() {
        let cmd = render_ai_resume_command(
            SID,
            "claude",
            Some("/home/user/.claude-subscription"),
            true,
            Some("/cfg/model-gateway/claude-config"),
            false,
            false,
            &Default::default(),
            &[],
            &NOTHING_KNOWN,
        )
        .unwrap();
        // After the vendor-env scrub prefix (review N2), the gateway dir.
        assert!(
            cmd.contains(" CLAUDE_CONFIG_DIR=\"/cfg/model-gateway/claude-config\" claude "),
            "{cmd}"
        );
        assert!(!cmd.contains("claude-subscription"), "{cmd}");
    }

    /// Review H1/M2: the resume honours the allow-list posture.
    #[test]
    fn resume_honours_the_allow_list_posture() {
        let posture = SessionPermissionSetting::AllowList {
            tools: vec!["Read".to_string()],
        };
        let cmd = render_ai_resume_command(
            SID,
            "claude",
            None,
            false,
            None,
            true,
            true,
            &posture,
            &[],
            &NOTHING_KNOWN,
        )
        .unwrap();
        assert!(
            cmd.starts_with("$env:CLAUDE_CODE_RESUME_TOKEN_THRESHOLD=\"999999999\"; "),
            "{cmd}"
        );
        assert!(
            cmd.ends_with(&format!(
                "claude --teammate-mode in-process --permission-mode dontAsk --allowedTools Read \
                 --resume {SID}"
            )),
            "{cmd}"
        );
        assert!(!cmd.contains("bypassPermissions"));
    }

    /// Review N1: a declared gateway whose session dir could not be prepared
    /// refuses — it never falls back to the recorded subscription dir.
    #[test]
    fn declared_gateway_without_a_dir_refuses() {
        let err = render_ai_resume_command(
            SID,
            "claude",
            Some("/home/user/.claude-subscription"),
            true,
            None,
            false,
            true,
            &Default::default(),
            &[],
            &NOTHING_KNOWN,
        )
        .unwrap_err();
        assert!(err.contains("gateway"), "{err}");
    }

    /// Review N2: under a gateway the typed command clears inherited vendor
    /// env in the shell first, on both shells.
    #[test]
    fn gateway_resume_clears_inherited_vendor_env() {
        let posix = render_ai_resume_command(
            SID,
            "claude",
            None,
            true,
            Some("/cfg/gw"),
            false,
            false,
            &Default::default(),
            &[],
            &NOTHING_KNOWN,
        )
        .unwrap();
        assert!(posix.starts_with("env -u ANTHROPIC_API_KEY "), "{posix}");
        assert!(posix.contains("-u CLAUDE_CODE_OAUTH_TOKEN "), "{posix}");
        let ps = render_ai_resume_command(
            SID,
            "claude",
            None,
            true,
            Some("C:/cfg/gw"),
            true,
            false,
            &Default::default(),
            &[],
            &NOTHING_KNOWN,
        )
        .unwrap();
        assert!(
            ps.starts_with("Remove-Item Env:ANTHROPIC_API_KEY -ErrorAction SilentlyContinue; "),
            "{ps}"
        );
        // No gateway: no scrub prefix (the historical command).
        let plain = render_ai_resume_command(
            SID,
            "claude",
            None,
            false,
            None,
            false,
            false,
            &Default::default(),
            &[],
            &NOTHING_KNOWN,
        )
        .unwrap();
        assert!(!plain.contains("env -u"));
    }

    /// Review N7: a non-Claude provider's resume is rendered here too, and is
    /// refused while a gateway is declared.
    #[test]
    fn non_claude_resume_is_refused_under_a_gateway() {
        let err = render_ai_resume_command(
            SID,
            "gemini",
            None,
            true,
            Some("/cfg/gw"),
            false,
            false,
            &Default::default(),
            &[],
            &NOTHING_KNOWN,
        )
        .unwrap_err();
        assert!(err.contains("gemini"), "{err}");
    }

    /// A resume is the provider's own line: a provider with no profile, or one
    /// whose profile restores terminal-only (Codex), is refused rather than
    /// typed as `claude --resume <its id>`.
    #[test]
    fn a_resume_without_a_full_tier_profile_is_refused() {
        let render = |provider: &str| {
            render_ai_resume_command(
                SID,
                provider,
                None,
                false,
                None,
                false,
                false,
                &Default::default(),
                &[],
                &NOTHING_KNOWN,
            )
        };
        let codex = render(qontinui_runner_lib::cli_profile::codex::ID).unwrap_err();
        assert!(codex.contains("codex"), "{codex}");
        let unknown = render("gemini").unwrap_err();
        assert!(unknown.contains("no CLI profile"), "{unknown}");
        // A pre-provider row is a Claude row.
        assert!(render("").unwrap().contains(&format!("--resume {SID}")));
    }

    #[test]
    fn unsafe_ids_and_dirs_are_refused() {
        let p = SessionPermissionSetting::SiteDefault;
        assert!(render_ai_resume_command(
            "a; rm -rf /",
            "claude",
            None,
            false,
            None,
            false,
            true,
            &p,
            &[],
            &NOTHING_KNOWN,
        )
        .is_err());
        assert!(render_ai_resume_command(
            "",
            "claude",
            None,
            false,
            None,
            false,
            true,
            &p,
            &[],
            &NOTHING_KNOWN
        )
        .is_err());
        for dir in [
            "/x\"; evil",
            "/x$(evil)",
            "/x`evil`",
            "C:/$env:Y",
            "/x\u{2019}y",
            "/x!y",
            "C:\\claude\\",
        ] {
            assert!(
                render_ai_resume_command(
                    SID,
                    "claude",
                    Some(dir),
                    false,
                    None,
                    false,
                    true,
                    &p,
                    &[],
                    &NOTHING_KNOWN,
                )
                .is_err(),
                "{dir}"
            );
        }
    }

    const GATE: &str = "7252781b-c49c-4a83-bdc2-4fec9c3dcd91";
    const DEVICE: &str = "eb2155ed-0000-4000-8000-000000000001";

    // Plan 2026-10-03 D3: a resumed gate continuation keeps its gate identity.
    #[test]
    fn gate_identity_rides_the_resume_on_both_shells() {
        assert_eq!(
            resume_gate_env(Some(GATE), Some(DEVICE), false),
            (
                format!("QONTINUI_GATE_ID=\"{GATE}\" QONTINUI_GATE_DEVICE_ID=\"{DEVICE}\" "),
                String::new()
            )
        );
        let (prefix, suffix) = resume_gate_env(Some(GATE), Some(DEVICE), true);
        assert_eq!(
            prefix,
            format!(
                "$env:QONTINUI_GATE_ID=\"{GATE}\"; $env:QONTINUI_GATE_DEVICE_ID=\"{DEVICE}\"; "
            )
        );
        // PowerShell `$env:` outlives the command: cleared once claude returns.
        assert_eq!(
            suffix,
            "; Remove-Item Env:QONTINUI_GATE_ID, Env:QONTINUI_GATE_DEVICE_ID \
             -ErrorAction SilentlyContinue"
        );
    }

    #[test]
    fn gate_identity_is_canonicalised_before_it_is_interpolated() {
        let braced = format!("  {{{}}} ", GATE.to_uppercase());
        let (prefix, _) = resume_gate_env(Some(&braced), Some(DEVICE), false);
        assert!(
            prefix.starts_with(&format!("QONTINUI_GATE_ID=\"{GATE}\" ")),
            "{prefix}"
        );
    }

    #[test]
    fn gate_identity_is_both_or_neither_and_never_interpolates_junk() {
        let none = (String::new(), String::new());
        assert_eq!(resume_gate_env(Some(GATE), None, false), none);
        assert_eq!(resume_gate_env(None, Some(DEVICE), true), none);
        assert_eq!(
            resume_gate_env(Some(GATE), Some("x; rm -rf /"), false),
            none
        );
        assert_eq!(resume_gate_env(Some("\"$(id)\""), Some(DEVICE), true), none);
        assert_eq!(resume_gate_env(None, None, false), none);
    }
}
