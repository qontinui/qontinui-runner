//! Clipboard sync and file sharing command handlers for Tauri.
//!
//! Provides commands to push clipboard content and files to the qontinui-web
//! backend so they can be relayed to mobile devices.

use crate::auth::AuthManager;
use crate::error::AppError;
use reqwest::multipart;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::Runtime;
use tracing::{error, info};

/// Response from POST /api/v1/clipboard
#[derive(Debug, Serialize, Deserialize)]
pub struct ClipboardEntryResponse {
    pub id: String,
    pub user_id: String,
    pub source_device_id: String,
    pub source_device_name: String,
    pub content_type: String,
    pub text_content: Option<String>,
    pub image_url: Option<String>,
    pub created_at: String,
    pub expires_at: String,
}

/// Request body for POST /api/v1/clipboard
#[derive(Debug, Serialize)]
struct ClipboardPushRequest {
    source_device_id: String,
    source_device_name: String,
    content_type: String,
    text_content: Option<String>,
}

use crate::api_config::get_api_base_url;

/// Get device name (hostname + platform)
fn get_device_name() -> String {
    let hostname = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "Unknown".to_string());

    let platform = match std::env::consts::OS {
        "macos" => "Mac",
        "windows" => "Windows PC",
        "linux" => "Linux PC",
        other => other,
    };

    format!("{} ({})", hostname, platform)
}

/// Push text content to the clipboard relay backend for mobile access.
///
/// # Arguments
/// * `text` - The text content to share
///
/// # Returns
/// The created clipboard entry from the backend
#[tauri::command]
pub async fn share_to_mobile(text: String) -> Result<ClipboardEntryResponse, String> {
    share_to_mobile_impl(text).await.map_err(String::from)
}

async fn share_to_mobile_impl(text: String) -> Result<ClipboardEntryResponse, AppError> {
    info!("Sharing text to mobile ({} chars)", text.len());

    let auth_manager = AuthManager::new();

    if !auth_manager.has_tokens() {
        return Err(AppError::AuthError(
            "Not authenticated. Please log in first.".to_string(),
        ));
    }

    // `?` lifts anyhow::Error from auth_manager via From<anyhow::Error>.
    let access_token = auth_manager.get_access_token()?;
    let device_id = auth_manager.get_device_id()?;

    let request_body = ClipboardPushRequest {
        source_device_id: device_id,
        source_device_name: get_device_name(),
        content_type: "text".to_string(),
        text_content: Some(text),
    };

    let client = reqwest::Client::new();
    let response = client
        .post(format!("{}/api/v1/clipboard", get_api_base_url()))
        .bearer_auth(&access_token)
        .json(&request_body)
        .send()
        .await?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        error!("Clipboard push failed with status {}: {}", status, body);
        return Err(AppError::HttpStatusError { status, body });
    }

    let entry: ClipboardEntryResponse = response.json().await?;

    info!("Shared to mobile: entry_id={}", entry.id);
    Ok(entry)
}

/// The ONE process-wide `arboard::Clipboard`, kept alive for the runner's life.
///
/// THE DEFECT this replaces: every clipboard site did `Clipboard::new()`,
/// wrote, and dropped the instance at end of scope. On Linux (X11 and
/// Wayland) the clipboard has no storage of its own — its content is SERVED
/// by whichever process last claimed the selection, and arboard serves it from
/// a thread that lives only while some `Clipboard` instance does. Dropping the
/// last instance hands the content to a clipboard manager if one is running,
/// and otherwise the content is gone. A headless Xvfb + openbox box (the
/// runner on nilan, viewed over x11vnc) runs no clipboard manager, so every
/// copy "succeeded" and the clipboard read back empty one second later
/// (measured 2026-11-08, recorded in qontinui-runner#2762:
/// `/ui-bridge/control/clipboard/write` -> `written:
/// true`, then `/read` -> `text: null`). x11vnc could never forward it to
/// the viewer, and the runner's own paste had nothing to read.
///
/// Holding one instance keeps the runner owning the selection until another
/// app claims it. On Windows and macOS an instance holds no OS resource
/// between calls, so keeping it is harmless there.
static SYSTEM_CLIPBOARD: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);

/// Run `op` against the shared clipboard, creating it on first use.
///
/// A failed OPERATION normally keeps the instance: on X11 a read can fail
/// because the current owner never answered, and discarding the instance then
/// would drop whatever the runner itself is still serving — the bug this
/// exists to fix. The exception is `arboard::Error::Unknown`, which is how a
/// dead X connection surfaces: that instance is discarded so the next call
/// reconnects. A failed initialisation leaves the slot empty for a retry.
///
/// Trade-off: a `static` is never dropped, so at runner exit arboard's
/// hand-off to a clipboard manager does not run; the runner's last copy is
/// not preserved past exit on a box that has a manager.
///
/// BLOCKING: on X11 a read waits for the selection owner's reply, which can be
/// the runner's own webview. Never call this on the main thread; async
/// callers go through [`run_system_clipboard`].
pub fn with_system_clipboard<T>(
    op: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
) -> Result<T, String> {
    let mut guard = SYSTEM_CLIPBOARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard =
            Some(arboard::Clipboard::new().map_err(|e| format!("Clipboard init failed: {}", e))?);
    }
    let clipboard = guard.as_mut().expect("initialised above");
    op(clipboard).map_err(|e| {
        // `Unknown` is how arboard reports a dead X connection or a stopped
        // server thread (e.g. Xvfb restarted). That instance can never answer
        // again, so drop it and let the next call reconnect.
        if matches!(e, arboard::Error::Unknown { .. }) {
            *guard = None;
        }
        e.to_string()
    })
}

/// Read the clipboard's text, answering `Ok(None)` for a clipboard that is
/// empty or holds no text, which is not an error.
pub fn system_clipboard_read_text() -> Result<Option<String>, String> {
    with_system_clipboard(|clipboard| match clipboard.get_text() {
        Ok(text) => Ok(Some(text)),
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(e) => Err(e),
    })
}

/// Run a blocking clipboard call off the async runtime's worker (and off the
/// main thread), so a slow X selection owner cannot stall either.
pub async fn run_system_clipboard<T: Send + 'static>(
    call: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // Counted for resource_guard's graded thread reading: an untracked body
        // reads as an idle pool thread.
        let _slot = qontinui_runner_lib::wedge_diagnostics::BlockingSlot::enter();
        call()
    })
    .await
    .map_err(|e| format!("clipboard task failed: {}", e))?
}

/// Write text to the local OS clipboard.
///
/// The browser Async Clipboard API (`navigator.clipboard.writeText`) is
/// unreliable inside the Tauri webview: it requires document focus /
/// transient user activation and silently rejects otherwise, which is why
/// terminal copy "often doesn't work". Routing through `arboard` on the
/// native side writes to the OS clipboard directly with no focus
/// requirement — via the shared instance, see [`SYSTEM_CLIPBOARD`].
#[tauri::command]
pub async fn clipboard_write_text(text: String) -> Result<(), String> {
    run_system_clipboard(move || with_system_clipboard(|clipboard| clipboard.set_text(&text)))
        .await
        .map_err(|e| format!("Clipboard write failed: {}", e))
}

/// Read text from the local OS clipboard; `""` when it is empty or holds no
/// text. The native twin of [`clipboard_write_text`], for the same reason:
/// `navigator.clipboard.readText()` needs focus and a permission grant that
/// the webview (WebView2, WebKitGTK) does not reliably give, so the terminal
/// paste paths read through here first.
///
/// `async` + [`run_system_clipboard`]: a sync command runs on the main thread,
/// and when the runner's own webview owns the selection the reply it waits for
/// is handled on that same thread.
#[tauri::command]
pub async fn clipboard_read_text() -> Result<String, String> {
    run_system_clipboard(system_clipboard_read_text)
        .await
        .map(|text| text.unwrap_or_default())
        .map_err(|e| format!("Clipboard read failed: {}", e))
}

/// Response from POST /api/v1/files/upload
#[derive(Debug, Serialize, Deserialize)]
pub struct SharedFileResponse {
    pub id: String,
    pub user_id: String,
    pub source_device_id: String,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: i64,
    pub created_at: String,
    pub expires_at: String,
}

/// Upload a file to the backend for mobile access.
///
/// # Arguments
/// * `file_path` - Absolute path to the file on disk
///
/// # Returns
/// The created shared file entry from the backend
#[tauri::command]
pub async fn share_file_to_mobile(file_path: String) -> Result<SharedFileResponse, String> {
    share_file_to_mobile_impl(file_path)
        .await
        .map_err(String::from)
}

async fn share_file_to_mobile_impl(file_path: String) -> Result<SharedFileResponse, AppError> {
    let path = PathBuf::from(&file_path);

    if !path.exists() {
        return Err(AppError::Raw(format!("File not found: {}", file_path)));
    }

    // Check file size before reading into memory (50 MB limit, matches backend).
    // `?` lifts std::io::Error via the blanket From impl.
    let metadata = tokio::fs::metadata(&path).await?;
    const MAX_FILE_SIZE: u64 = 50 * 1024 * 1024;
    if metadata.len() > MAX_FILE_SIZE {
        return Err(AppError::Raw(format!(
            "File too large ({:.1} MB). Maximum size is {} MB.",
            metadata.len() as f64 / (1024.0 * 1024.0),
            MAX_FILE_SIZE / (1024 * 1024)
        )));
    }

    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();

    let file_bytes = tokio::fs::read(&path).await?;

    let size = file_bytes.len();
    info!("Sharing file to mobile: {} ({} bytes)", filename, size);

    let auth_manager = AuthManager::new();

    if !auth_manager.has_tokens() {
        return Err(AppError::AuthError(
            "Not authenticated. Please log in first.".to_string(),
        ));
    }

    let access_token = auth_manager.get_access_token()?;
    let device_id = auth_manager.get_device_id()?;

    // Guess MIME type from extension
    let mime_type = mime_guess::from_path(&path)
        .first_or_octet_stream()
        .to_string();

    let file_part = multipart::Part::bytes(file_bytes)
        .file_name(filename.clone())
        .mime_str(&mime_type)?;

    let form = multipart::Form::new()
        .text("source_device_id", device_id)
        .part("file", file_part);

    let client = reqwest::Client::new();
    let response = client
        .post(format!("{}/api/v1/files/upload", get_api_base_url()))
        .bearer_auth(&access_token)
        .multipart(form)
        .send()
        .await?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        error!("File upload failed with status {}: {}", status, body);
        return Err(AppError::HttpStatusError { status, body });
    }

    let entry: SharedFileResponse = response.json().await?;

    info!(
        "File shared to mobile: id={}, filename={}",
        entry.id, entry.filename
    );
    Ok(entry)
}

/// Build the Tauri plugin that registers this module's command handlers.
///
/// See `commands/mod.rs` for the migration guide explaining the plugin pattern.
pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    PluginBuilder::new("qontinui_clipboard")
        .invoke_handler(tauri::generate_handler![
            share_to_mobile,
            share_file_to_mobile,
            clipboard_write_text,
            clipboard_read_text,
        ])
        .build()
}
