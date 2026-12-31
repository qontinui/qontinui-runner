//! Managed process: spawn, stop, stream reading.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, RwLock};
use tracing::{info, warn};

use crate::error_monitor::types::ErrorEvent;
use regex::Regex;

use super::health;
use super::stream_parser::StreamErrorParser;
use super::types::*;

/// Filter errors by removing any whose message or raw_entry matches an ignore pattern.
fn filter_ignored_errors(errors: Vec<ErrorEvent>, ignore_patterns: &[Regex]) -> Vec<ErrorEvent> {
    if ignore_patterns.is_empty() {
        return errors;
    }
    errors
        .into_iter()
        .filter(|e| {
            !ignore_patterns
                .iter()
                .any(|pat| pat.is_match(&e.message) || pat.is_match(&e.raw_entry))
        })
        .collect()
}

/// Message from reader tasks to the process owner.
pub(crate) enum ProcessMessage {
    /// A line of output was captured.
    OutputLine(OutputLine),
    /// Errors detected from stream parsing.
    Errors(Vec<ErrorEvent>),
    /// The child process exited.
    Exited { code: Option<i32>, pid: Option<u32> },
}

/// Early-exit signal populated by the exit-monitor task as soon as
/// `child.wait()` returns, BEFORE sending the `Exited` message through the
/// process channel.
///
/// `await_ready` polls this each tick as the equivalent of `child.try_wait()`
/// for our wrapped-child architecture (the child is owned by the exit-monitor
/// closure, so the manager can't call `try_wait` directly). This lets the
/// readiness loop detect an immediate child exit (e.g. `'next' is not
/// recognized`, missing binary, `npm install` incomplete) within one poll
/// interval, instead of waiting for the `process_event_loop` to drain all
/// stdout/stderr output that may precede the `Exited` channel message.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EarlyExitInfo {
    pub code: Option<i32>,
}

/// A managed child process with stream readers and ring buffer.
pub(crate) struct ManagedProcess {
    pub config: ProcessConfig,
    pub runtime: ProcessRuntime,
    pub output_buffer: Arc<RwLock<VecDeque<OutputLine>>>,
    /// Early-exit signal — see [`EarlyExitInfo`]. Cleared on each `start()`,
    /// set by the exit-monitor task as the first action after `child.wait()`
    /// returns. Synchronous mutex so `await_ready` can read it without an
    /// await point.
    pub early_exit: Arc<std::sync::Mutex<Option<EarlyExitInfo>>>,
    /// Handles for spawned reader/monitor tasks.
    task_handles: Vec<tokio::task::JoinHandle<()>>,
    /// Health check task handle.
    health_task: Option<tokio::task::JoinHandle<()>>,
    /// Always-on per-process reconcile loop handle (Phase B1).
    ///
    /// Spawned once from `register` and kept alive across stop/start cycles so
    /// the loop can detect Stopped→ExternallyOwned drift while the managed
    /// process is not running. Never aborted by `stop()` — use
    /// `abort_reconcile_loop` to shut it down.
    pub reconcile_task: Option<tokio::task::JoinHandle<()>>,
    /// The spawned child, read right after the spawn, when its number cannot
    /// name anything else. `None` when it had already ended, or its start
    /// could not be read; always on Windows, where the first discovery pass
    /// makes the record.
    root: Option<super::port_listeners::LiveRecord>,
}

impl ManagedProcess {
    pub fn new(config: ProcessConfig) -> Self {
        let buffer_size = config.buffer_size;
        Self {
            config,
            runtime: ProcessRuntime::default(),
            output_buffer: Arc::new(RwLock::new(VecDeque::with_capacity(buffer_size))),
            early_exit: Arc::new(std::sync::Mutex::new(None)),
            task_handles: Vec::new(),
            health_task: None,
            reconcile_task: None,
            root: None,
        }
    }

    /// The spawned child as a record, for the orphan state.
    pub(crate) fn root_record(&self) -> Option<super::process_tree::PidWithSpawnedAt> {
        self.root.map(|r| r.record)
    }

    /// Whether the end of the child `pid` is the end of the current run, rather
    /// than of an earlier one whose child lived on beside it.
    pub(crate) fn is_current_run(&self, pid: Option<u32>) -> bool {
        self.runtime.pid.is_none() || self.runtime.pid == pid
    }

    /// The child's number while it still names the child. The exit monitor
    /// reaps the child, and `runtime.pid` is cleared only when the manager has
    /// handled the exit: until then the number may have gone to a stranger.
    ///
    /// A start that cannot be read does not rule the child out: until the
    /// monitor has reaped it, nothing else can get its number.
    fn living_root(&self) -> Option<u32> {
        let pid = self.runtime.pid?;
        #[cfg(unix)]
        if self.root.is_some_and(|r| r.record.pid != pid) {
            return None;
        }
        if self.early_exit.lock().map_or(true, |exit| exit.is_some()) {
            return None;
        }
        #[cfg(unix)]
        if self.root.is_some_and(|r| r.was_replaced()) {
            return None;
        }
        Some(pid)
    }

    /// Start the process, spawning stream reader and exit monitor tasks.
    /// Returns a receiver for process messages (output lines, errors, exit).
    pub fn start(&mut self) -> Result<mpsc::Receiver<ProcessMessage>, String> {
        if self.runtime.state != ProcessState::Stopped
            && self.runtime.state != ProcessState::Failed
            && self.runtime.state != ProcessState::Building
        {
            return Err(format!(
                "Process '{}' is in state {}, cannot start",
                self.config.name,
                self.runtime.state.as_str()
            ));
        }

        self.runtime.state = ProcessState::Starting;
        // Reset port-health each spawn so a restarted process doesn't briefly
        // inherit the prior generation's `port_healthy` value. The manager's
        // port-health loop overwrites this within one poll interval.
        self.runtime.port_healthy = None;
        // Descendant tree and inner service PID are repopulated by the
        // post-spawn discovery task ~3s after Running.
        self.runtime.descendant_pids.clear();
        self.runtime.service_pid = None;
        // A signal of its own for this run: a child of an earlier run can still
        // be alive (a start is allowed from `Failed`), and its end must not
        // read as the end of this one.
        self.early_exit = Arc::new(std::sync::Mutex::new(None));

        let (msg_tx, msg_rx) = mpsc::channel::<ProcessMessage>(500);

        // Build and spawn the command
        let mut cmd = self.build_command();
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn '{}': {}", self.config.name, e))?;

        let pid = child.id();
        info!("Spawned process '{}' (PID: {:?})", self.config.name, pid);

        // Assign the spawned child to the singleton Job Object so it (and
        // — via `KILL_ON_JOB_CLOSE` on the parent JobObject's lifetime —
        // its descendant tree) auto-terminates when the runner exits, even
        // on crash. Mirrors `claude_session/runner.rs::assign_process_to_job`
        // and `terminal/session.rs:522`. Best-effort: if the JobObject
        // failed to initialize at boot, this is a silent no-op.
        #[cfg(target_os = "windows")]
        {
            if let Some(handle) = child.raw_handle() {
                // SAFETY: `handle` came from the live `child` this scope owns.
                unsafe {
                    qontinui_runner_win32::assign_process_to_job(
                        handle as windows_sys::Win32::Foundation::HANDLE,
                    )
                };
            } else {
                tracing::warn!(
                    "Spawned process '{}' has no raw handle; skipping Job Object assignment",
                    self.config.name
                );
            }
        }

        self.runtime.pid = pid;
        #[cfg(unix)]
        {
            // Before the exit monitor exists, so nothing has reaped the child.
            self.root = pid.and_then(super::port_listeners::LiveRecord::of);
        }
        self.runtime.state = ProcessState::Running;
        self.runtime.started_at = Some(std::time::Instant::now());

        // Take stdout and stderr for reading
        let stdout = child.stdout.take().ok_or("Failed to capture stdout")?;
        let stderr = child.stderr.take().ok_or("Failed to capture stderr")?;

        // Compile ignore patterns once for both stdout/stderr tasks
        let compiled_ignore: Arc<Vec<Regex>> = Arc::new(
            self.config
                .ignore_patterns
                .iter()
                .filter_map(|p| match Regex::new(p) {
                    Ok(r) => Some(r),
                    Err(e) => {
                        warn!("Invalid ignore pattern '{}': {}", p, e);
                        None
                    }
                })
                .collect(),
        );

        // Spawn stdout reader task
        let stdout_tx = msg_tx.clone();
        let source_name = self.config.name.clone();
        let parser_type = self.config.parser.clone();
        let ignore = Arc::clone(&compiled_ignore);
        let stdout_handle = tokio::spawn(async move {
            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();
            let mut parser = StreamErrorParser::new(&parser_type, &source_name);

            while let Ok(Some(line)) = lines.next_line().await {
                let output_line = OutputLine {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    stream: OutputStream::Stdout,
                    line: line.clone(),
                };
                let _ = stdout_tx
                    .send(ProcessMessage::OutputLine(output_line))
                    .await;

                let errors = filter_ignored_errors(parser.process_line(&line), &ignore);
                if !errors.is_empty() {
                    let _ = stdout_tx.send(ProcessMessage::Errors(errors)).await;
                }
            }

            let errors = filter_ignored_errors(parser.flush(), &ignore);
            if !errors.is_empty() {
                let _ = stdout_tx.send(ProcessMessage::Errors(errors)).await;
            }
        });

        // Spawn stderr reader task
        let stderr_tx = msg_tx.clone();
        let source_name = self.config.name.clone();
        let parser_type = self.config.parser.clone();
        let ignore = Arc::clone(&compiled_ignore);
        let stderr_handle = tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut lines = reader.lines();
            let mut parser = StreamErrorParser::new(&parser_type, &source_name);

            while let Ok(Some(line)) = lines.next_line().await {
                let output_line = OutputLine {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    stream: OutputStream::Stderr,
                    line: line.clone(),
                };
                let _ = stderr_tx
                    .send(ProcessMessage::OutputLine(output_line))
                    .await;

                let errors = filter_ignored_errors(parser.process_line(&line), &ignore);
                if !errors.is_empty() {
                    let _ = stderr_tx.send(ProcessMessage::Errors(errors)).await;
                }
            }

            let errors = filter_ignored_errors(parser.flush(), &ignore);
            if !errors.is_empty() {
                let _ = stderr_tx.send(ProcessMessage::Errors(errors)).await;
            }
        });

        self.task_handles.push(stdout_handle);
        self.task_handles.push(stderr_handle);

        // Spawn exit monitor task. As the FIRST action after `child.wait()`
        // returns, populate the shared `early_exit` signal so the manager's
        // `await_ready` poll detects the exit on its next tick — independent
        // of how much buffered stdout/stderr the `process_event_loop` still
        // has to drain before the `Exited` channel message lands.
        let exit_tx = msg_tx;
        let early_exit = Arc::clone(&self.early_exit);
        let exit_handle = tokio::spawn(async move {
            let status = child.wait().await;
            let code = status.ok().and_then(|s| s.code());
            if let Ok(mut g) = early_exit.lock() {
                *g = Some(EarlyExitInfo { code });
            }
            let _ = exit_tx.send(ProcessMessage::Exited { code, pid }).await;
        });
        self.task_handles.push(exit_handle);

        // Spawn health check task if port configured
        if let Some(_port) = self.config.health_port {
            // Health polling is handled by the manager's event loop
        }

        Ok(msg_rx)
    }

    /// Stop the process gracefully, then force kill if needed.
    pub async fn stop(&mut self) {
        if self.runtime.state == ProcessState::Stopped {
            return;
        }
        // The manager refuses this first. An adopted process is not the
        // runner's, and there may be no record of a child to tell them apart.
        if self.runtime.state == ProcessState::ExternallyOwned {
            warn!(
                "Process '{}' is not the runner's own and was left running",
                self.config.name
            );
            return;
        }

        self.runtime.state = ProcessState::Stopping;
        info!("Stopping process '{}'", self.config.name);

        // Cancel health check task
        if let Some(handle) = self.health_task.take() {
            handle.abort();
        }

        // Look at the tree once more while the root lives. After it has gone,
        // a listener it started can only be recognised by a record, and a
        // process stopped within seconds of its start has none yet.
        if let (Some(root), Some(_)) = (self.living_root(), self.config.health_port) {
            self.track_living_tree(root).await;
        }

        // Kill the child process
        if let Some(pid) = self.living_root() {
            #[cfg(windows)]
            {
                // On Windows, end the process tree in-process. Bounded and
                // off the runtime: `stop()` is reached from the 30s restate
                // health loop's restart path, and a kill that never returned
                // used to park this tokio worker thread outright.
                if let Err(e) =
                    crate::tree_kill::kill_tree_by_pid_async(pid, Duration::from_secs(10)).await
                {
                    tracing::warn!("process_capture::process: tree kill of pid {pid}: {e}");
                }
            }

            #[cfg(not(windows))]
            {
                // By number, right after the check above: between the two the
                // child would have to end, be reaped, and its number be reused.
                // SAFETY: kill(2) takes no pointers.
                unsafe {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
                // The exit monitor reaps the child, and its number may name
                // another process by now.
                match (self.living_root(), self.root) {
                    (Some(_), Some(root)) => {
                        if !super::port_listeners::end_if_same(pid, root.stamp) {
                            warn!(
                                "Process '{}' (pid {pid}) got no SIGKILL: it has just ended, or \
                                 its start could not be read again",
                                self.config.name
                            );
                        }
                    }
                    // No start to compare with; the same short time remains.
                    // SAFETY: kill(2) takes no pointers.
                    (Some(_), None) => unsafe {
                        libc::kill(pid as i32, libc::SIGKILL);
                    },
                    (None, _) => {}
                }
            }
        }

        // Wait briefly for tasks to finish
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Abort remaining tasks
        for handle in self.task_handles.drain(..) {
            handle.abort();
        }

        // If health port is configured, ensure it's free. The root's tree kill
        // cannot reach a worker whose parent already exited (a reloader that
        // handed its listener to a child and died), so a port still held is
        // freed by reaping the TRACKED descendants first — each checked
        // against its recorded creation time — then the port's owner if it is
        // one of them or descends from one, then waiting again
        // (`health::free_port_after_stop`). The tracked set is
        // taken here, before the clear below, because this is its last use.
        if let Some(port) = self.config.health_port {
            let tracked = std::mem::take(&mut self.runtime.descendant_pids);
            let own = &tracked;
            let freed = health::free_port_after_stop(
                &self.config.name,
                port,
                &tracked,
                |p| health::wait_for_port_free(p, Duration::from_secs(5)),
                health::kill_descendant_tree,
                |p| async move { !health::kill_port_process(p, own).await.killed.is_empty() },
            )
            .await;
            // An empty set says that nothing could be read, and would erase
            // the record there is.
            if !freed && !tracked.is_empty() {
                // The next start frees the port only from what is recorded.
                super::orphan_state::record_tree(&self.config.id, &tracked);
            }
        }

        self.runtime.state = ProcessState::Stopped;
        self.runtime.pid = None;
        self.runtime.port_healthy = None;
        self.runtime.descendant_pids.clear();
        self.runtime.service_pid = None;

        info!("Process '{}' stopped", self.config.name);
    }

    /// Add the root's living descendants, and the root itself, to the tracked
    /// set. Where the process table cannot be read (always on macOS), the root is
    /// added, and what listens on the port if it descends from the root.
    async fn track_living_tree(&mut self, root: u32) {
        use super::process_tree::{discover_descendants_with_parent_map, merge_tracked};
        if let Some(found) = discover_descendants_with_parent_map(root).await {
            // The table was read by number. If the child ended meanwhile, the
            // number and the tree under it may be a stranger's.
            if self.living_root() != Some(root) {
                return;
            }
            let mut tracked = merge_tracked(
                &self.runtime.descendant_pids,
                found.descendants,
                &found.snapshot,
            );
            tracked.push(found.root);
            self.runtime.descendant_pids = tracked;
        } else if let Some(root) = self.root_record() {
            #[allow(unused_mut)]
            let mut seen = vec![root];
            #[cfg(unix)]
            if let Some(port) = self.config.health_port {
                let holders =
                    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
                        super::port_listeners::holders_under(
                            root,
                            super::port_listeners::read_port(port),
                        )
                    });
                seen.extend(holders.await.unwrap_or_default());
            }
            for record in seen {
                if !self.runtime.descendant_pids.contains(&record) {
                    self.runtime.descendant_pids.push(record);
                }
            }
        }
    }

    /// Build the platform-appropriate command.
    fn build_command(&self) -> Command {
        // An `npx next dev|build` spawn carries the bundler flag the app's own
        // `package.json` script declares. Resolved before the platform split,
        // so the Windows `/C` join and the non-Windows args both carry it.
        let args = crate::dev_services::mirror_next_bundler_flag(
            std::path::Path::new(&self.config.cwd),
            &self.config.command,
            &self.config.args,
        );

        let mut cmd;

        #[cfg(windows)]
        {
            #[allow(unused_imports)]
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;

            let full_command = if args.is_empty() {
                self.config.command.clone()
            } else {
                format!("{} {}", self.config.command, args.join(" "))
            };

            cmd = Command::new("cmd");
            cmd.args(["/C", &full_command]);
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        }

        #[cfg(not(windows))]
        {
            cmd = crate::process_helpers::tokio_no_window(&self.config.command);
            cmd.args(&args);
            // Unix analog to the Windows Job Object KILL_ON_JOB_CLOSE: ask
            // the kernel to deliver SIGKILL to this child if our process
            // (the runner) dies. Combined with the descendant-tree reap on
            // graceful shutdown, this keeps orphan dev servers from
            // accumulating across crashes.
            #[cfg(target_os = "linux")]
            unsafe {
                use std::os::unix::process::CommandExt;
                cmd.pre_exec(|| {
                    // PR_SET_PDEATHSIG = 1; SIGKILL = 9.
                    let r = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
                    if r != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        cmd.current_dir(&self.config.cwd);
        cmd.envs(&self.config.env);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.stdin(std::process::Stdio::null());

        cmd
    }

    /// Push a line to the ring buffer, evicting old entries if at capacity.
    pub async fn push_output(&self, line: OutputLine) {
        let mut buf = self.output_buffer.write().await;
        if buf.len() >= self.config.buffer_size {
            buf.pop_front();
        }
        buf.push_back(line);
    }

    /// Get the last N lines of output.
    pub async fn get_output(&self, tail: usize) -> Vec<OutputLine> {
        let buf = self.output_buffer.read().await;
        let start = if buf.len() > tail {
            buf.len() - tail
        } else {
            0
        };
        buf.iter().skip(start).cloned().collect()
    }

    /// Test-only accessor for the early-exit signal. Used by the unit test
    /// that validates immediate-child-exit detection without spinning up a
    /// full `ProcessCaptureManager` (which would need a `tauri::AppHandle`).
    #[cfg(test)]
    pub fn early_exit_handle(&self) -> Arc<std::sync::Mutex<Option<EarlyExitInfo>>> {
        Arc::clone(&self.early_exit)
    }

    /// Build a ProcessStatus from current runtime state.
    pub fn status(&self) -> ProcessStatus {
        ProcessStatus {
            id: self.config.id.clone(),
            name: self.config.name.clone(),
            state: self.runtime.state,
            pid: self.runtime.pid,
            uptime_secs: self.runtime.started_at.map(|s| s.elapsed().as_secs()),
            port_healthy: self.runtime.port_healthy,
            restart_count: self.runtime.restart_count,
            error_count: self.runtime.error_count,
            category: self.config.category.clone(),
            has_build_command: self.config.rebuild_enabled
                && self
                    .config
                    .build_command
                    .as_ref()
                    .is_some_and(|s| !s.is_empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the immediate-child-exit detection signal (`early_exit`).
    //!
    //! Iter 2 added a 30s readiness poll in `manager.rs::await_ready`. Iter 3
    //! (this file) adds an out-of-band signal so the manager can detect an
    //! immediate-exit child within a single poll interval instead of waiting
    //! for the deadline. These tests validate the signal end-to-end on
    //! `ManagedProcess` without standing up the full manager (which would
    //! need a `tauri::AppHandle`).

    use super::*;
    use std::collections::HashMap;

    /// Build a `ProcessConfig` for a child that exits non-zero immediately,
    /// using the cheapest process available on each platform.
    ///
    /// `build_command` already wraps the command in `cmd /C` on Windows, so
    /// `command: "exit"` becomes `cmd /C "exit 1"` — cmd's own builtin, one
    /// lightweight process. On POSIX the command is invoked directly, so
    /// `sh -c "exit 1"` is a single fork+exec.
    ///
    /// This used to spawn `powershell -c "exit 1"` on Windows, which put a
    /// second, .NET-hosted process (profile load, module autodiscovery, JIT)
    /// *behind* that cmd. Measured on a dev box under moderate load, 10 spawns
    /// each: `cmd /C "exit 1"` averaged 1.2s, `cmd /C "powershell -c exit 1"`
    /// averaged 6.2s — 5.1x. The `test (windows-latest)` CI leg runs this test
    /// binary at 4-way test parallelism on a 4-core/16 GB hosted runner that
    /// ci.yml deliberately gives a 32 GB pagefile to survive link-time OOM, so
    /// that multiplier lands on an already paging box and the child's exit
    /// could exceed even a 30s bound. POSIX never had an interpreter to wait
    /// for, which is why the same tests only ever failed on Windows.
    fn immediate_exit_config() -> ProcessConfig {
        #[cfg(windows)]
        let (command, args) = ("exit", vec!["1".to_string()]);
        #[cfg(not(windows))]
        let (command, args) = ("sh", vec!["-c".to_string(), "exit 1".to_string()]);

        ProcessConfig {
            id: "test-immediate-exit".to_string(),
            name: "Immediate Exit Test".to_string(),
            command: command.to_string(),
            args,
            cwd: std::env::temp_dir().to_string_lossy().to_string(),
            env: HashMap::new(),
            health_port: None,
            parser: ParserType::default(),
            auto_start: false,
            category: "test".to_string(),
            buffer_size: 100,
            enabled: true,
            ignore_patterns: Vec::new(),
            start_group: 0,
            dev_only: false,
            rebuild_enabled: false,
            build_command: None,
            build_args: Vec::new(),
        }
    }

    /// A child that is ended with the test, however the test ends.
    #[cfg(unix)]
    struct Ended(std::process::Child);

    #[cfg(unix)]
    impl Drop for Ended {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The check that spares a stranger must not spare the child itself, in
    /// the first run or after a restart.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn stop_ends_its_own_living_child_again_after_a_restart() {
        use super::super::port_listeners::LiveRecord;
        let mut config = immediate_exit_config();
        config.command = "sleep".to_string();
        config.args = vec!["900".to_string()];
        let mut process = ManagedProcess::new(config);
        for run in ["first", "second"] {
            let _messages = process.start().unwrap();
            let pid = process.runtime.pid.unwrap();
            let child = LiveRecord::of(pid).unwrap();
            let recorded = process.root_record();
            let known = process.living_root();
            process.stop().await;
            let alive = child.is_live();
            super::super::port_listeners::end_if_same(pid, child.stamp);
            assert!(!alive, "stop() left the child of the {run} run alive");
            assert_eq!(recorded, Some(child.record), "{run} run");
            assert_eq!(known, Some(pid), "{run} run");
        }
    }

    /// A process that is stopped within seconds of its start has no recorded
    /// tree yet. The look `stop()` takes while the root lives finds it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_living_tree_is_tracked_before_the_root_is_stopped() {
        use std::io::BufRead;
        // The child ends when its stdin does, and that is this guard's.
        let mut root = Ended(
            crate::process_helpers::no_window("bash")
                .args(["-c", "cat <&0 >/dev/null & echo $!; wait"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut line = String::new();
        std::io::BufReader::new(root.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let child: u32 = line.trim().parse().unwrap();

        let mut process = ManagedProcess::new(immediate_exit_config());
        process.runtime.pid = Some(root.0.id());
        process.track_living_tree(root.0.id()).await;
        let tracked = process.runtime.descendant_pids.clone();
        for pid in [child, root.0.id()] {
            assert!(
                tracked
                    .iter()
                    .any(|t| t.pid == pid && t.spawned_at_unix > 0),
                "{pid} is not in {tracked:?}"
            );
        }
    }

    /// The child ends while the table is read, and its number goes to somebody
    /// else. What is tracked is ended by `stop()`, so that tree must not be.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_tree_of_a_stranger_under_the_childs_number_is_not_tracked() {
        use super::super::port_listeners::LiveRecord;
        let stranger = Ended(
            crate::process_helpers::no_window("sleep")
                .arg("900")
                .spawn()
                .unwrap(),
        );
        let live = LiveRecord::of(stranger.0.id()).unwrap();
        let mut earlier = live;
        earlier.stamp -= 1;
        for (root, exited) in [(live, true), (earlier, false)] {
            let mut process = ManagedProcess::new(immediate_exit_config());
            process.runtime.pid = Some(stranger.0.id());
            process.root = Some(root);
            if exited {
                *process.early_exit.lock().unwrap() = Some(EarlyExitInfo { code: Some(0) });
            }
            process.track_living_tree(stranger.0.id()).await;
            let tracked = &process.runtime.descendant_pids;
            assert!(tracked.is_empty(), "a stranger is tracked: {tracked:?}");
        }
    }

    /// A start is allowed from `Failed` while the earlier child still lives.
    /// When that one ends later, the new run goes on, and can be stopped.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn the_end_of_an_earlier_run_is_not_the_end_of_this_one() {
        use super::super::port_listeners::{end_if_same, LiveRecord};
        let mut config = immediate_exit_config();
        config.command = "sleep".to_string();
        config.args = vec!["900".to_string()];
        let mut process = ManagedProcess::new(config);
        let mut earlier_rx = process.start().unwrap();
        let earlier = LiveRecord::of(process.runtime.pid.unwrap()).unwrap();
        process.runtime.state = ProcessState::Failed;

        let _messages = process.start().unwrap();
        let pid = process.runtime.pid.unwrap();
        let child = LiveRecord::of(pid).unwrap();
        end_if_same(earlier.record.pid, earlier.stamp);
        await_child_exit(&mut earlier_rx).await;

        let known = process.living_root();
        let current = [Some(earlier.record.pid), Some(pid)].map(|p| process.is_current_run(p));
        process.stop().await;
        let alive = child.is_live();
        end_if_same(pid, child.stamp);
        assert_eq!(known, Some(pid));
        assert_eq!(current, [false, true]);
        assert!(!alive, "stop() left the child of the current run alive");
    }

    /// The child has ended and its number now names a process of somebody
    /// else, which `stop()` must neither signal nor take for its own. Both
    /// signs of it are tried: the exit monitor has seen the end, and the start
    /// under that number is another one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn stop_spares_a_stranger_that_took_over_the_childs_number() {
        use super::super::port_listeners::LiveRecord;
        let mut stranger = Ended(
            crate::process_helpers::no_window("sleep")
                .arg("900")
                .spawn()
                .unwrap(),
        );
        let live = LiveRecord::of(stranger.0.id()).unwrap();
        let mut earlier = live;
        earlier.stamp -= 1;

        // One that was adopted, by an entry that never started a child.
        let mut adopted = ManagedProcess::new(immediate_exit_config());
        adopted.runtime.state = ProcessState::ExternallyOwned;
        adopted.runtime.pid = Some(stranger.0.id());
        adopted.stop().await;

        for (root, exited) in [(live, true), (earlier, false)] {
            let mut process = ManagedProcess::new(immediate_exit_config());
            process.runtime.state = ProcessState::Running;
            process.runtime.pid = Some(stranger.0.id());
            process.root = Some(root);
            if exited {
                *process.early_exit.lock().unwrap() = Some(EarlyExitInfo { code: Some(0) });
            }
            assert_eq!(process.living_root(), None);
            process.stop().await;
        }
        assert!(
            stranger.0.try_wait().unwrap().is_none(),
            "stop() ended a process it did not start"
        );
    }

    /// Drain the process channel until the child's `Exited` message lands,
    /// returning the exit code it carried.
    ///
    /// This is a *causal* wait, not a timed one. `start`'s exit-monitor task
    /// populates `early_exit` and only THEN sends `ProcessMessage::Exited`, so
    /// receiving `Exited` is a happens-before edge: once it arrives, the
    /// signal is already written. Callers can therefore assert on `early_exit`
    /// with no polling and no wall-clock bound.
    ///
    /// That ordering is not incidental — it is the whole contract
    /// `manager.rs::await_ready` relies on (it reads the signal each tick
    /// precisely so it does not have to wait for the channel to drain). Going
    /// through `Exited` tests the guarantee instead of racing it: the previous
    /// version polled the mutex against a 30s deadline, which asserted nothing
    /// about ordering and failed on Windows CI whenever the child was simply
    /// slow to exit.
    ///
    /// `HANG_GUARD` bounds only a genuine hang (libtest has no per-test
    /// timeout, so a never-exiting child would wedge the suite instead of
    /// failing it). No assertion depends on how long the child takes.
    async fn await_child_exit(rx: &mut mpsc::Receiver<ProcessMessage>) -> Option<i32> {
        const HANG_GUARD: Duration = Duration::from_secs(120);

        let exited = tokio::time::timeout(HANG_GUARD, async {
            while let Some(msg) = rx.recv().await {
                if let ProcessMessage::Exited { code, .. } = msg {
                    return Some(code);
                }
            }
            None
        })
        .await
        .expect("timed out waiting for the child to exit — `Exited` was never published");

        exited.expect("process channel closed before the `Exited` message was published")
    }

    /// Spawn an immediately-exiting child and assert that the `early_exit`
    /// signal fires. This is the test_wait()-equivalent guarantee that
    /// `await_ready` relies on to fail-fast on crashed-spawn children (`'next'
    /// is not recognized`, missing binary, partial `npm install`) instead of
    /// timing out at 30s.
    ///
    /// The assertion is on the ORDERING: by the time `Exited` reaches the
    /// channel, `early_exit` must already carry the same code. A regression
    /// that drops the write, or moves it after the send, fails here regardless
    /// of machine speed.
    #[tokio::test]
    async fn early_exit_signal_fires_on_immediate_exit() {
        let mut process = ManagedProcess::new(immediate_exit_config());

        // Spawn the child + reader tasks.
        let mut msg_rx = process
            .start()
            .expect("start should succeed for valid command");

        // Pre-condition: signal starts empty. No task has been polled yet.
        let early_exit = process.early_exit_handle();
        assert!(
            early_exit.lock().unwrap().is_none(),
            "early_exit must start as None"
        );

        let channel_code = await_child_exit(&mut msg_rx).await;

        let info = early_exit
            .lock()
            .unwrap()
            .expect("early_exit must already be populated when `Exited` is published");

        assert_eq!(
            info.code, channel_code,
            "early_exit must carry the same exit code the channel reports"
        );

        // `cmd /C "exit 1"` returns exit code 1. POSIX `sh -c "exit 1"` likewise.
        // We assert the code is Some (i.e. we captured it) and is non-zero —
        // platforms occasionally normalize 1 → other small ints, so don't pin
        // the exact value beyond "non-zero meaning failure was observed."
        assert!(
            info.code.is_some(),
            "expected exit code to be captured, got None"
        );
        assert_ne!(
            info.code,
            Some(0),
            "expected non-zero exit code from `exit 1`, got {:?}",
            info.code
        );
    }

    /// Restarting after an immediate-exit must clear the prior generation's
    /// `early_exit` signal, otherwise the next readiness poll would see a
    /// stale flag and fail without actually re-spawning.
    #[tokio::test]
    async fn early_exit_signal_clears_on_restart() {
        let mut process = ManagedProcess::new(immediate_exit_config());

        // First spawn: child exits immediately, signal populates.
        let mut gen1_rx = process.start().expect("first start should succeed");
        await_child_exit(&mut gen1_rx).await;
        assert!(
            process.early_exit.lock().unwrap().is_some(),
            "first generation early_exit should have populated"
        );

        // Force state back to Stopped so `start()` will accept a re-spawn
        // (the existing exit path normally does this via the event loop, but
        // we're testing `ManagedProcess` directly without the manager).
        process.runtime.state = ProcessState::Stopped;

        let mut gen2_rx = process.start().expect("second start should succeed");

        // The clear is now asserted DIRECTLY, and deterministically. `start()`
        // replaces the slot synchronously before it spawns, and `#[tokio::test]`
        // builds a current-thread runtime — so no `tokio::spawn`ed task,
        // including generation 2's exit monitor, can have been polled between
        // `start()` returning and the next `.await` below. There is no race to
        // lose. (The earlier version could not make this assertion and said so;
        // it holds as long as this test is not moved to `multi_thread`.)
        let early_exit = process.early_exit_handle();
        assert!(
            early_exit.lock().unwrap().is_none(),
            "start() must clear the prior generation's early_exit signal"
        );

        // ...and the new generation then re-populates it.
        await_child_exit(&mut gen2_rx).await;
        assert!(
            early_exit.lock().unwrap().is_some(),
            "second generation early_exit should populate after restart"
        );
    }

    /// A stub `npx` in `dir` that writes its arguments to `argv.txt` in its
    /// working directory and exits 0.
    fn write_npx_stub(dir: &std::path::Path) {
        #[cfg(windows)]
        std::fs::write(dir.join("npx.cmd"), "@echo %*> argv.txt\r\n")
            .expect("write the npx.cmd stub");
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let stub = dir.join("npx");
            std::fs::write(&stub, "#!/bin/sh\nprintf '%s\\n' \"$@\" > argv.txt\n")
                .expect("write the npx stub");
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))
                .expect("make the npx stub executable");
        }
    }

    /// `ManagedProcess::start` on `config`, retried while the stub it spawns is
    /// ETXTBSY: a test thread forking concurrently can briefly hold the freshly
    /// written stub's write descriptor (the same transient
    /// `canonical_corpus::test_support::executable_script` waits out). Returns
    /// the started process with its channel, so the child outlives the call.
    async fn start_when_spawnable(
        config: &ProcessConfig,
    ) -> (ManagedProcess, mpsc::Receiver<ProcessMessage>) {
        for _ in 0..200 {
            let mut process = ManagedProcess::new(config.clone());
            match process.start() {
                Ok(rx) => return (process, rx),
                Err(e) if cfg!(unix) && e.contains("os error 26") => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                Err(e) => panic!("start should spawn the stub npx: {e}"),
            }
        }
        panic!("the npx stub stayed ETXTBSY for 2 s");
    }

    /// A frontend dev-service spawn, entered through `ManagedProcess::start`
    /// as every dev-service spawn is (`ProcessCaptureManager::start_process`),
    /// carries the bundler flag its `package.json` `dev` script declares.
    ///
    /// The `npx` is a stub in a fresh temp dir. The config's `env` puts that dir
    /// first on the child's `PATH`, and `build_command` hands `env` to the
    /// child, so `cmd /C` and the non-Windows spawn both find the stub before
    /// any real `npx`, and the test changes no process-global state. Plan
    /// `2026-12-07-qontinui-web-moves-to-next-16-before-next-15-security-support-ends`,
    /// Phase 6.
    #[tokio::test]
    async fn npx_next_dev_spawn_through_start_carries_the_package_json_bundler_flag() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"scripts":{"dev":"next dev --webpack --port 3001 --hostname 0.0.0.0"}}"#,
        )
        .expect("write package.json");
        write_npx_stub(dir.path());

        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&inherited)),
        )
        .expect("join the child's PATH");
        let mut env = HashMap::new();
        env.insert("PATH".to_string(), path.to_string_lossy().into_owned());

        let config = ProcessConfig {
            id: "test-next-bundler-flag".to_string(),
            name: "Next Bundler Flag Test".to_string(),
            command: "npx".to_string(),
            args: ["next", "dev", "--port", "3001", "--hostname", "0.0.0.0"]
                .map(String::from)
                .to_vec(),
            cwd: dir.path().to_string_lossy().into_owned(),
            env,
            health_port: None,
            parser: ParserType::default(),
            auto_start: false,
            category: "test".to_string(),
            buffer_size: 100,
            enabled: true,
            ignore_patterns: Vec::new(),
            start_group: 0,
            dev_only: false,
            rebuild_enabled: false,
            build_command: None,
            build_args: Vec::new(),
        };

        let (_process, mut msg_rx) = start_when_spawnable(&config).await;
        let code = await_child_exit(&mut msg_rx).await;

        let argv = std::fs::read_to_string(dir.path().join("argv.txt")).unwrap_or_else(|e| {
            panic!("the stub npx never wrote argv.txt (exit code {code:?}): {e}")
        });
        assert!(
            argv.contains("--webpack"),
            "the spawned npx was not given the dev script's --webpack; it got: {argv:?}"
        );
    }
}

/// `stop()` frees a still-held health port from its TRACKED descendants
/// before it forgets them: the set is taken, handed to
/// `health::free_port_after_stop` (whose sequence `health`'s own tests pin)
/// with `kill_descendant_tree` as the reap, and only then cleared. Read from
/// this file's source, because driving `stop()` itself would kill real pids.
#[cfg(test)]
mod stop_order_tests {
    const SRC: &str = include_str!("process.rs");

    #[test]
    fn stop_frees_the_port_from_the_tracked_set_before_clearing_it() {
        let mut body: Vec<&str> = Vec::new();
        for line in SRC.lines() {
            if body.is_empty() {
                if line == "    pub async fn stop(&mut self) {" {
                    body.push(line);
                }
                continue;
            }
            body.push(line);
            if line == "    }" {
                break;
            }
        }
        assert_eq!(
            body.last(),
            Some(&"    }"),
            "no complete `stop` in process.rs"
        );
        let pos = |needle: &str| {
            body.iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("`{needle}` not in stop():\n{}", body.join("\n")))
        };
        let take = pos("std::mem::take(&mut self.runtime.descendant_pids)");
        let free = pos("health::free_port_after_stop(");
        let tracked = pos("&tracked,");
        let reap = pos("health::kill_descendant_tree,");
        let clear = pos("self.runtime.descendant_pids.clear()");
        assert!(
            take < free && free < tracked && tracked < reap && reap < clear,
            "stop() must take the tracked set, reap it through free_port_after_stop, then \
             clear (take {take}, free {free}, tracked {tracked}, reap {reap}, clear {clear})"
        );
    }
}
