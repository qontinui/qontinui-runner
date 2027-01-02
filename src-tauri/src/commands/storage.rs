//! Storage management commands
//!
//! This module handles local disk storage operations:
//! - Saving screenshots and videos to disk
//! - Querying storage usage statistics
//! - Managing storage cleanup (deleting old sessions)
//! - Getting storage configuration paths
//! - Reading image files as base64 data URLs

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json;
use std::fs;
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::Runtime;
use tauri::State;
use tracing::{error, info};

use super::compartments::StorageCompartment;
use super::CommandResponse;
use crate::error::AppError;

// Migrated to StorageCompartment (Workstream C).

/// Save a screenshot to local disk storage.
///
/// Stores the screenshot image data in the configured screenshots directory,
/// organized by session ID.
///
/// # Arguments
/// * `session_id` - Unique identifier for the automation session
/// * `screenshot_id` - Unique identifier for this specific screenshot
/// * `data` - Raw image data bytes
/// * `state` - Application state containing the local storage service
///
/// # Returns
/// * `Ok(CommandResponse)` - Success with saved file path
/// * `Err(String)` - Error if save operation fails
#[tauri::command]
pub fn save_screenshot_to_disk(
    session_id: String,
    screenshot_id: String,
    data: Vec<u8>,
    state: State<StorageCompartment>,
) -> Result<CommandResponse, String> {
    save_screenshot_to_disk_impl(session_id, screenshot_id, data, &state).map_err(String::from)
}

fn save_screenshot_to_disk_impl(
    session_id: String,
    screenshot_id: String,
    data: Vec<u8>,
    state: &StorageCompartment,
) -> Result<CommandResponse, AppError> {
    info!(
        "Saving screenshot to disk: session={}, id={}, size={} bytes",
        session_id,
        screenshot_id,
        data.len()
    );

    let storage =
        crate::safe_lock::safe_lock_or_recover(state.local_storage().as_ref(), "local_storage");
    // `?` lifts anyhow::Error via From impl into AppError::UnexpectedError.
    let path = storage.save_screenshot(&session_id, &screenshot_id, &data)?;

    info!("Screenshot saved successfully: {:?}", path);

    Ok(CommandResponse {
        success: true,
        message: Some("Screenshot saved successfully".to_string()),
        data: Some(serde_json::json!({
            "path": path.to_string_lossy().to_string(),
        })),
    })
}

/// Save a video to local disk storage.
///
/// Stores the video file data in the configured videos directory,
/// organized by session ID.
///
/// # Arguments
/// * `session_id` - Unique identifier for the automation session
/// * `data` - Raw video file data bytes
/// * `state` - Application state containing the local storage service
///
/// # Returns
/// * `Ok(CommandResponse)` - Success with saved file path
/// * `Err(String)` - Error if save operation fails
#[tauri::command]
pub fn save_video_to_disk(
    session_id: String,
    data: Vec<u8>,
    state: State<StorageCompartment>,
) -> Result<CommandResponse, String> {
    save_video_to_disk_impl(session_id, data, &state).map_err(String::from)
}

fn save_video_to_disk_impl(
    session_id: String,
    data: Vec<u8>,
    state: &StorageCompartment,
) -> Result<CommandResponse, AppError> {
    info!(
        "Saving video to disk: session={}, size={} bytes",
        session_id,
        data.len()
    );

    let storage =
        crate::safe_lock::safe_lock_or_recover(state.local_storage().as_ref(), "local_storage");
    // `?` lifts anyhow::Error via From impl into AppError::UnexpectedError.
    let path = storage.save_video(&session_id, &data)?;

    info!("Video saved successfully: {:?}", path);

    Ok(CommandResponse {
        success: true,
        message: Some("Video saved successfully".to_string()),
        data: Some(serde_json::json!({
            "path": path.to_string_lossy().to_string(),
        })),
    })
}

/// Get local storage usage statistics.
///
/// Returns information about disk space usage for screenshots and videos,
/// including file counts and total size in megabytes.
///
/// # Arguments
/// * `state` - Application state containing the local storage service
///
/// # Returns
/// * `Ok(CommandResponse)` - Success with usage statistics
/// * `Err(String)` - Error if usage query fails
#[tauri::command]
pub fn get_local_storage_usage(
    state: State<StorageCompartment>,
) -> Result<CommandResponse, String> {
    get_local_storage_usage_impl(&state).map_err(String::from)
}

fn get_local_storage_usage_impl(state: &StorageCompartment) -> Result<CommandResponse, AppError> {
    info!("Getting local storage usage");

    let storage =
        crate::safe_lock::safe_lock_or_recover(state.local_storage().as_ref(), "local_storage");
    let usage = storage.get_storage_usage()?;

    info!(
        "Storage usage: screenshots={:.2} MB ({} files), videos={:.2} MB ({} files)",
        usage.screenshots_mb, usage.screenshot_count, usage.videos_mb, usage.video_count
    );

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::to_value(&usage)?),
    })
}

/// Count the screenshots or videos that [`delete_old_sessions`] would delete.
///
/// Read-only. The page names this number in its question before it deletes.
#[tauri::command]
pub fn count_old_sessions(
    storage_type: String,
    older_than_days: u32,
    state: State<StorageCompartment>,
) -> Result<CommandResponse, String> {
    count_old_sessions_impl(&storage_type, older_than_days, &state).map_err(String::from)
}

fn count_old_sessions_impl(
    storage_type: &str,
    older_than_days: u32,
    state: &StorageCompartment,
) -> Result<CommandResponse, AppError> {
    let storage =
        crate::safe_lock::safe_lock_or_recover(state.local_storage().as_ref(), "local_storage");
    let count = storage.count_old_sessions(storage_type, older_than_days)?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "count": count })),
    })
}

/// Delete old sessions from local storage.
///
/// Removes session directories older than the specified number of days.
///
/// # Arguments
/// * `storage_type` - Type of storage to clean ("screenshots" or "videos")
/// * `older_than_days` - Delete sessions older than this many days
/// * `state` - Application state containing the local storage service
///
/// # Returns
/// * `Ok(CommandResponse)` - What was deleted and what is left; `success` is
///   false when something is left
/// * `Err(String)` - Error if the storage cannot be read
#[tauri::command]
pub fn delete_old_sessions(
    storage_type: String,
    older_than_days: u32,
    state: State<StorageCompartment>,
) -> Result<CommandResponse, String> {
    delete_old_sessions_impl(storage_type, older_than_days, &state).map_err(String::from)
}

fn delete_old_sessions_impl(
    storage_type: String,
    older_than_days: u32,
    state: &StorageCompartment,
) -> Result<CommandResponse, AppError> {
    info!(
        "Deleting old sessions: type={}, older_than_days={}",
        storage_type, older_than_days
    );

    let storage =
        crate::safe_lock::safe_lock_or_recover(state.local_storage().as_ref(), "local_storage");
    let deletion = storage.delete_old_sessions(&storage_type, older_than_days)?;

    Ok(CommandResponse {
        success: deletion.problem.is_none(),
        message: deletion.problem.clone(),
        data: Some(serde_json::to_value(&deletion)?),
    })
}

/// Clear all local storage (screenshots and videos).
///
/// Removes all stored screenshots and videos from disk.
///
/// # Arguments
/// * `state` - Application state containing the local storage service
///
/// # Returns
/// * `Ok(CommandResponse)` - What was deleted and what is left; `success` is
///   false when something is left
/// * `Err(String)` - Error if the answer cannot be built
#[tauri::command]
pub fn clear_all_storage(state: State<StorageCompartment>) -> Result<CommandResponse, String> {
    clear_all_storage_impl(&state).map_err(String::from)
}

fn clear_all_storage_impl(state: &StorageCompartment) -> Result<CommandResponse, AppError> {
    info!("Clearing all local storage");

    let storage =
        crate::safe_lock::safe_lock_or_recover(state.local_storage().as_ref(), "local_storage");
    let cleared = storage.clear_all_storage();

    Ok(CommandResponse {
        success: cleared.problem().is_none(),
        message: cleared.problem().map(str::to_string),
        data: Some(serde_json::to_value(&cleared)?),
    })
}

/// Get the storage paths configuration.
///
/// Returns the configured paths for screenshots and videos, along with
/// storage limits and auto-cleanup settings.
///
/// # Arguments
/// * `state` - Application state containing the local storage service
///
/// # Returns
/// * `Ok(CommandResponse)` - Success with storage configuration
/// * `Err(String)` - Error message if configuration cannot be retrieved
#[tauri::command]
pub fn get_storage_paths(state: State<StorageCompartment>) -> Result<CommandResponse, String> {
    info!("Getting storage paths");

    let storage =
        crate::safe_lock::safe_lock_or_recover(state.local_storage().as_ref(), "local_storage");
    let config = &storage.config;

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "screenshot_path": config.screenshot_path.to_string_lossy().to_string(),
            "video_path": config.video_path.to_string_lossy().to_string(),
            "max_screenshot_mb": config.max_screenshot_mb,
            "max_video_mb": config.max_video_mb,
            "auto_cleanup": config.auto_cleanup,
        })),
    })
}

/// Read an image file and return it as a base64 data URL.
///
/// This is used by the frontend to display local image files (like Playwright screenshots)
/// that can't be accessed directly due to security restrictions.
///
/// # Arguments
/// * `path` - Absolute path to the image file
///
/// # Returns
/// * `Ok(String)` - Base64 data URL (e.g., "data:image/png;base64,...")
/// * `Err(String)` - Error if file cannot be read
#[tauri::command]
pub fn read_image_as_base64(path: String) -> Result<String, String> {
    read_image_as_base64_impl(path).map_err(String::from)
}

fn read_image_as_base64_impl(path: String) -> Result<String, AppError> {
    info!("Reading image as base64: {}", path);

    // Read the file. `?` lifts std::io::Error via the blanket From impl.
    let data = fs::read(&path)?;

    // Determine MIME type from extension
    let mime_type = if path.to_lowercase().ends_with(".png") {
        "image/png"
    } else if path.to_lowercase().ends_with(".jpg") || path.to_lowercase().ends_with(".jpeg") {
        "image/jpeg"
    } else if path.to_lowercase().ends_with(".gif") {
        "image/gif"
    } else if path.to_lowercase().ends_with(".webp") {
        "image/webp"
    } else {
        "application/octet-stream"
    };

    // Encode to base64 and return as data URL
    let base64_data = STANDARD.encode(&data);
    info!(
        "Successfully encoded image: {} bytes -> {} base64 chars",
        data.len(),
        base64_data.len()
    );

    Ok(format!("data:{};base64,{}", mime_type, base64_data))
}

/// Get the findings data file path.
pub fn get_findings_data_path() -> std::path::PathBuf {
    // Store in .dev-logs directory (parent of runner)
    let dev_logs_dir = std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .parent()
        .map(|p| p.join(".dev-logs"))
        .unwrap_or_else(|| std::path::PathBuf::from(".dev-logs"));

    // Create directory if it doesn't exist
    if !dev_logs_dir.exists() {
        let _ = fs::create_dir_all(&dev_logs_dir);
    }

    dev_logs_dir.join("findings-history.json")
}

/// Save findings data to disk.
///
/// Persists the findings tracker data (findings, reports, session history) to a JSON file.
/// This allows session history to survive runner restarts and context resets.
///
/// # Arguments
/// * `data` - JSON string containing the findings data
///
/// # Returns
/// * `Ok(())` - Success
/// * `Err(String)` - Error if save fails
#[tauri::command]
pub fn save_findings_data(data: String) -> Result<(), String> {
    save_findings_data_impl(data).map_err(String::from)
}

fn save_findings_data_impl(data: String) -> Result<(), AppError> {
    let path = get_findings_data_path();
    info!("Saving findings data to: {:?}", path);

    // `?` lifts std::io::Error via the blanket From impl.
    fs::write(&path, &data)?;

    info!("Findings data saved successfully ({} bytes)", data.len());
    Ok(())
}

/// Load findings data from disk.
///
/// Loads previously persisted findings tracker data from the JSON file.
///
/// # Returns
/// * `Ok(String)` - JSON string containing the findings data
/// * `Ok("")` - Empty string if file doesn't exist (not an error)
/// * `Err(String)` - Error if read fails
#[tauri::command]
pub fn load_findings_data() -> Result<String, String> {
    load_findings_data_impl().map_err(String::from)
}

fn load_findings_data_impl() -> Result<String, AppError> {
    let path = get_findings_data_path();
    info!("Loading findings data from: {:?}", path);

    if !path.exists() {
        info!("Findings data file does not exist");
        return Ok(String::new());
    }

    // `?` lifts std::io::Error via the blanket From impl.
    let data = fs::read_to_string(&path)?;

    info!("Findings data loaded successfully ({} bytes)", data.len());
    Ok(data)
}

/// Build the Tauri plugin that registers this module's command handlers.
pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    PluginBuilder::new("qontinui_storage")
        .invoke_handler(tauri::generate_handler![
            save_screenshot_to_disk,
            save_video_to_disk,
            get_local_storage_usage,
            count_old_sessions,
            delete_old_sessions,
            clear_all_storage,
            get_storage_paths,
            read_image_as_base64,
            save_findings_data,
            load_findings_data,
        ])
        .build()
}
