//! Tauri command surface for the Doctor health monitoring service.
//!
//! Lives here rather than in `crate::doctor` because it resolves
//! `Arc<AppState>` out of Tauri's managed state, and Tauri resolves
//! managed state by concrete type — so the handler has to name
//! `AppState`, which this module already owns. `crate::doctor` stays a
//! monitoring service that names nothing in `crate::commands`.

use std::future::Future;
use std::sync::{Arc, Mutex};

use crate::commands::AppState;
use crate::doctor::service::ProcessStatus;
use crate::doctor::strategies::is_process_alive;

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
    stop_tracked(&app_state.ai_pid_tracker, pid, signal_stop(pid)).await
}

#[cfg(target_os = "windows")]
async fn signal_stop(pid: u32) -> Result<(), String> {
    // In-process tree kill: no process is created to end one.
    let report = crate::tree_kill::kill_tree_by_pid_async(pid, std::time::Duration::from_secs(5))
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
async fn signal_stop(pid: u32) -> Result<(), String> {
    // On Unix-like systems, send SIGTERM
    if unsafe { libc::kill(pid as i32, libc::SIGTERM) } == 0 {
        tracing::info!("Doctor: Successfully sent SIGTERM to process PID {}", pid);
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    Err(format!("Failed to kill process {pid}: {error}"))
}

/// Take `pid` out of the AI pid tracker, which marks its exit as asked for
/// (`AppState::ai_pid_tracker`), and only then run `signal`: the process can be
/// gone, and its session's exit judged, a moment after it. A process that was
/// not signalled goes back in, so a later stop still finds it; one that no
/// longer exists does not, because its pid can be reused.
async fn stop_tracked(
    tracker: &Mutex<Vec<u32>>,
    pid: u32,
    signal: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let pids = || tracker.lock().unwrap_or_else(|p| p.into_inner());
    let was_tracked = pids().contains(&pid);
    pids().retain(|&tracked| tracked != pid);
    let stopped = signal.await;
    if stopped.is_err() && was_tracked && is_process_alive(pid) {
        pids().push(pid);
    }
    stopped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::structured_exit::{untrack_exited_pid, PidTracking};

    fn stop(
        tracker: &Mutex<Vec<u32>>,
        pid: u32,
        signal: impl Future<Output = Result<(), String>>,
    ) -> Result<(), String> {
        tauri::async_runtime::block_on(stop_tracked(tracker, pid, signal))
    }

    /// The badge's stop is seen as a stop when the process then exits, however
    /// soon after the signal that is.
    #[test]
    fn a_doctor_stop_marks_the_exit_as_requested() {
        let tracker = Mutex::new(vec![41, 42]);
        stop(&tracker, 42, async {
            assert_eq!(
                untrack_exited_pid(Some(&tracker), 42),
                PidTracking::StopRequested
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(*tracker.lock().unwrap(), [41]);
    }

    /// A process that could not be signalled can still be stopped later; one
    /// that is gone, or was never tracked, is not added.
    #[test]
    fn a_failed_doctor_stop_leaves_a_running_process_tracked() {
        let alive = std::process::id();
        // This test binary, run to list no test, stands in for a process that
        // has exited.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--list", "no-such-test"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let gone = child.id();
        child.wait().unwrap();
        for (pid, tracked, left) in [
            (alive, vec![alive], vec![alive]),
            (gone, vec![gone], vec![]),
            (alive, vec![], vec![]),
        ] {
            let tracker = Mutex::new(tracked);
            let failed = stop(&tracker, pid, async { Err("not permitted".to_string()) });
            assert_eq!(failed, Err("not permitted".to_string()));
            assert_eq!(*tracker.lock().unwrap(), left);
        }
    }
}
