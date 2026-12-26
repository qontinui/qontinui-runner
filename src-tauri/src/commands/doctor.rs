//! Tauri command surface for the Doctor health monitoring service.
//!
//! Lives here rather than in `crate::doctor` because it resolves
//! `Arc<AppState>` out of Tauri's managed state, and Tauri resolves
//! managed state by concrete type — so the handler has to name
//! `AppState`, which this module already owns. `crate::doctor` stays a
//! monitoring service that names nothing in `crate::commands`.

use std::sync::{Arc, Mutex};

use crate::commands::AppState;
use crate::doctor::service::ProcessStatus;

/// Query current Doctor health status of all monitored processes.
#[tauri::command]
pub async fn doctor_get_status(
    app_state: tauri::State<'_, Arc<AppState>>,
) -> Result<Vec<ProcessStatus>, String> {
    let handle_lock = app_state.doctor_handle.lock().await;
    match handle_lock.as_ref() {
        Some(handle) => handle.query_status().await,
        None => Ok(vec![]), // Doctor not started yet
    }
}

/// Force stop a process by PID.
#[tauri::command]
pub async fn stop_process_by_pid(
    app_state: tauri::State<'_, Arc<AppState>>,
    pid: u32,
) -> Result<(), String> {
    tracing::warn!("Doctor: Force stopping process PID {} by user request", pid);
    untrack_for_stop(&app_state.ai_pid_tracker, pid);

    #[cfg(target_os = "windows")]
    {
        // In-process tree kill: no process is created to end one.
        let report =
            crate::tree_kill::kill_tree_by_pid_async(pid, std::time::Duration::from_secs(5))
                .await
                .map_err(|e| format!("Failed to force-stop process tree: {e}"))?;
        tracing::info!(
            "Doctor: Successfully force-stopped process PID {} (tree: {:?})",
            pid,
            report.killed
        );
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    {
        // On Unix-like systems, send SIGTERM
        let result = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        if result == 0 {
            tracing::info!("Doctor: Successfully sent SIGTERM to process PID {}", pid);
            Ok(())
        } else {
            Err(format!("Failed to kill process {}", pid))
        }
    }
}

/// Take `pid` out of the AI pid tracker, which marks its exit as asked for
/// (`AppState::ai_pid_tracker`). Called before the signal, because the process
/// can be gone, and its session's exit judged, a moment after it.
fn untrack_for_stop(tracker: &Mutex<Vec<u32>>, pid: u32) {
    tracker
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|&tracked| tracked != pid);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::structured_exit::{untrack_exited_pid, PidTracking};

    /// The badge's stop is seen as a stop when the process then exits.
    #[test]
    fn a_doctor_stop_marks_the_exit_as_requested() {
        let tracker = Mutex::new(vec![41, 42]);
        untrack_for_stop(&tracker, 42);
        assert_eq!(
            untrack_exited_pid(Some(&tracker), 42),
            PidTracking::StopRequested
        );
        assert_eq!(
            untrack_exited_pid(Some(&tracker), 41),
            PidTracking::StillTracked
        );
    }

    #[test]
    fn the_doctor_stop_untracks_before_it_signals() {
        let src = include_str!("doctor.rs");
        let body = src
            .split_once(concat!("pub async fn stop_process", "_by_pid("))
            .expect("the command")
            .1;
        let untracked = body.find("untrack_for_stop(").expect("untracks");
        for signal in ["libc::kill(", "kill_tree_by_pid_async("] {
            assert!(untracked < body.find(signal).expect(signal), "{signal}");
        }
    }
}
