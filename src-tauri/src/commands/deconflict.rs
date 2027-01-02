//! The Tauri command behind the in-session deconflict surface.
//!
//! - `resolve_escalation` — the deconflict advisory banner
//!   (`src/components/terminal/DeconflictAdvisoryBanner.tsx`) listens for the
//!   `coordinator-decision-created` event the `crate::deconflict` loop emits
//!   and dismisses an advisory through this command, which is the same
//!   `project.coordinator_decisions` row update the deleted Coordinator
//!   dashboard's Escalations panel used.

use crate::commands::require_app_state;

/// Mark an escalation resolved with a free-form `resolution` note. Returns
/// `true` if a row was updated (i.e. the decision existed and wasn't
/// already resolved).
#[tauri::command]
pub async fn resolve_escalation(
    app_handle: tauri::AppHandle,
    decision_id: String,
    resolution: String,
) -> Result<bool, String> {
    let app_state = require_app_state(&app_handle)?;
    app_state
        .pg_db
        .resolve_coordinator_decision(&decision_id, &resolution)
        .await
}
