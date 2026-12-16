//! The synchronous steps of a session spawn, run on the blocking pool rather
//! than on an `app-rt` async worker.
//!
//! ## Why this module exists
//!
//! On 2026-10-27 a burst of gate continuations overloaded the runner and the
//! box was hard-restarted (plan
//! `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`,
//! D2 / Phase 3). The spawn paths are `async`, but they made synchronous calls
//! that can block for seconds or minutes. Each such call holds the worker it
//! runs on for its whole duration:
//!
//! - **The PTY create** (`create_tracked_terminal_session_backend`, its wrapper
//!   `spawn_resumed_pane`, and `TerminalManager::create` on the HTTP and relay
//!   doors). One create was measured at 38 s (20:22:41 -> 20:23:19). Completions
//!   of other tasks then landed in a batch within 80 ms of that create returning.
//! - **The fleet commands / skills provisioning**
//!   (`provision_fleet_commands_for_session`,
//!   `provision_fleet_skills_for_session`). Each pass fetches the registry on a
//!   joined OS thread and polls a `git ls-files` child with
//!   `std::thread::sleep` for up to 5 s. Phase 1 found 20 of these passes
//!   running strictly one after another from 19:55:18 to 20:22:39, before the
//!   first PTY create.
//!
//! The app runtime has at most 16 workers (`APP_RUNTIME_WORKER_THREADS_MAX`), and
//! the API runtime the HTTP doors run on has fewer. A burst of spawns can
//! therefore hold all of a runtime's workers. Then it polls nothing else: on the
//! app runtime, not the claim heartbeats or the coord calls of the other
//! continuations; on the API runtime, not `/livez`. A timer cannot fire either,
//! because the time driver only advances when a worker reaches the scheduler
//! (see [`crate::off_runtime`]).
//!
//! ## What it provides
//!
//! Two seams, so that every async call site uses the same mechanism:
//!
//! - [`run_terminal_create_off_worker`] for the PTY create;
//! - [`run_provisioning_off_worker`] for session-cwd provisioning.
//!
//! And [`run_detached`], for a request handler that awaits a create: without it,
//! a client disconnect could abandon the handler after the PTY opened.
//!
//! The tests below pin the async call sites they list to these seams (see
//! `tests`), so moving a listed site back inline fails the build's tests. The
//! list is kept by hand: a NEW spawn path has to be added to it. The worktree
//! `git fetch` + `git worktree add` step has its own seam,
//! `agent_worktree::materialize_serial`, because it must also hold the
//! per-checkout lock.

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use tracing::warn;

/// Run a synchronous terminal-session create on the blocking pool and await
/// it.
///
/// `create` is the call exactly as the site would have made it inline. It
/// returns the create's own `Ok` / `Err`, so the site's result handling is
/// unchanged.
///
/// If the create does not complete (it panicked, or the runtime is shutting
/// down), this returns an `Err` that says so. The site's existing failure arm
/// then runs, for example `report_spawn_failed`, rather than the whole spawn
/// task unwinding with nothing reported. In that case it is UNKNOWN whether a
/// PTY opened before the panic. The message says only that the task did not
/// complete; it does not claim that nothing was created.
///
/// Dropping the returned future does NOT cancel `create`, because a blocking
/// task cannot be cancelled. Every caller today runs on its own detached spawn
/// task and awaits this to completion.
pub(crate) async fn run_terminal_create_off_worker<T, E, F>(create: F) -> Result<T, E>
where
    F: FnOnce() -> Result<T, E> + Send + 'static,
    T: Send + 'static,
    E: CreateTaskIncomplete + Send + 'static,
{
    spawn_blocking_tracked(create).await.unwrap_or_else(|e| {
        Err(E::create_task_incomplete(format!(
            "terminal create task did not complete: {e}"
        )))
    })
}

/// The error a create site already handles, built for a create task that did
/// not complete. Implemented for each error type a create returns, so the
/// seam hands back the site's own type and its failure arm is unchanged.
pub(crate) trait CreateTaskIncomplete {
    fn create_task_incomplete(message: String) -> Self;
}

impl CreateTaskIncomplete for String {
    fn create_task_incomplete(message: String) -> Self {
        message
    }
}

/// UNKNOWN whether a child started before the task ended, so this claims one
/// did: `child_started` gates removing the session's worktree, and removing a
/// tree a live child holds is the worse error.
impl CreateTaskIncomplete for crate::terminal::spawn_refusal::SpawnFailure {
    fn create_task_incomplete(message: String) -> Self {
        Self::after_child(message)
    }
}

/// The isolated edit context rode the create's closure and is lost with the
/// task, so the failure carries none.
impl CreateTaskIncomplete for crate::commands::terminal::BackendSpawnFailure {
    fn create_task_incomplete(message: String) -> Self {
        Self {
            failure: crate::terminal::spawn_refusal::SpawnFailure::create_task_incomplete(message),
            isolated_ctx: None,
        }
    }
}

/// Run synchronous session-cwd provisioning on the blocking pool and await it.
/// This covers the fleet commands and skills, `.mcp.json` where it is part of
/// the same pass, and the agent definitions.
///
/// Provisioning is fail-soft by contract: the provisioners log and swallow
/// their own errors, and a failure must never abort a spawn that could
/// otherwise launch. A pass that does not complete (it panicked) is handled
/// the same way. It is logged with `workdir` and returns `None`, and each
/// caller decides what `None` means for the value it needed.
pub(crate) async fn run_provisioning_off_worker<R, F>(workdir: &str, work: F) -> Option<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    match spawn_blocking_tracked(work).await {
        Ok(out) => Some(out),
        Err(e) => {
            warn!(
                workdir = %workdir,
                error = %e,
                "session provisioning did not complete (continuing the spawn; the session may \
                 lack its fleet commands, skills or agent definitions)"
            );
            None
        }
    }
}

/// Run a request handler's body detached from the request, and await it.
///
/// A create that ran inline could not be interrupted. Once a handler awaits it
/// off-worker, that await is a cancel point: a client that disconnects drops the
/// handler, while the blocking task goes on to open the PTY, and whatever the
/// handler does next (recording the session, typing its initial command, parking
/// its isolated context) never runs. Detached, the body always runs to its end.
/// A client that disconnects earlier therefore still gets its terminal.
///
/// A panic in the body is still a caught panic, as it was inline: its crash dump
/// is downgraded (see [`run_detached_with`]) and the panic is re-raised on this
/// task, so the API's `CatchPanicLayer` answers its 500. The request's tracing
/// span goes with the body.
pub(crate) async fn run_detached<F>(body: F) -> F::Output
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    run_detached_with(body, || {
        crate::logging::retract_last_crash_dump("detached request body panic");
    })
    .await
}

/// [`run_detached`], with what to do on the thread that panicked injected.
///
/// The panic hook leaves the crash dump's path in a thread-local, and
/// `resume_unwind` runs no hook, so `CatchPanicLayer` could only find that path
/// when the request's task happened to run on the same worker. So the panic is
/// caught inside the detached task, where `catch_unwind` resumes on the thread
/// that panicked, and `on_panic` runs there.
async fn run_detached_with<F>(body: F, on_panic: impl FnOnce() + Send + 'static) -> F::Output
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    use futures::FutureExt;
    let caught =
        std::panic::AssertUnwindSafe(tracing::Instrument::in_current_span(body)).catch_unwind();
    let joined = tokio::spawn(async move {
        let out = caught.await;
        if out.is_err() {
            on_panic();
        }
        out
    })
    .await;
    match joined {
        Ok(Ok(out)) => out,
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(e) => panic!("detached request body did not complete: {e}"),
    }
}

/// Test support shared by every off-worker seam's tests: the latency harness
/// and the source pin.
#[cfg(test)]
pub(crate) mod test_support {
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    /// Worker threads of the harness runtime. Two, so that the harness can
    /// hold every worker with only a few blocked tasks.
    pub(crate) const WORKERS: usize = 2;
    /// The unrelated timer task's own sleep.
    pub(crate) const SLEEPER: Duration = Duration::from_millis(50);
    /// The most the blocked spawn steps may add to [`SLEEPER`].
    pub(crate) const MAX_EXTRA_DELAY: Duration = Duration::from_millis(500);

    /// Start `tasks` futures from `make(i, entered)` on a fresh
    /// [`WORKERS`]-worker runtime. Each future's blocking body must increment
    /// `entered` when it starts. Wait until [`WORKERS`] bodies have started,
    /// then time an unrelated `tokio::time::sleep(SLEEPER)` task.
    ///
    /// Returns how much LONGER than [`SLEEPER`] that task took, and the
    /// futures' outputs in spawn order.
    ///
    /// The timing is measured on this test thread with std channels, outside
    /// the runtime. A blocked runtime cannot run its own timer, so a
    /// measurement taken inside it would also stall (see
    /// [`crate::off_runtime`]). The harness waits for [`WORKERS`] bodies, not
    /// one, because that is how many it takes to hold every worker when the
    /// bodies run inline. With fewer, one worker stays free, the timer task runs
    /// on it, and the test could not fail.
    pub(crate) fn timer_delay_while_blocked<T, Fut>(
        tasks: usize,
        make: impl Fn(usize, Arc<AtomicUsize>) -> Fut,
    ) -> (Duration, Vec<T>)
    where
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        assert!(
            tasks >= WORKERS,
            "fewer tasks than workers cannot hold every worker"
        );
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(WORKERS)
            .enable_all()
            .build()
            .expect("runtime");
        let entered = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = mpsc::channel::<(usize, T)>();
        for i in 0..tasks {
            let fut = make(i, entered.clone());
            let done_tx = done_tx.clone();
            rt.spawn(async move {
                let out = fut.await;
                let _ = done_tx.send((i, out));
            });
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while entered.load(Ordering::SeqCst) < WORKERS {
            assert!(
                Instant::now() < deadline,
                "the blocking bodies never started"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let started = Instant::now();
        let (tick_tx, tick_rx) = mpsc::channel::<Instant>();
        rt.spawn(async move {
            tokio::time::sleep(SLEEPER).await;
            let _ = tick_tx.send(Instant::now());
        });
        let ticked = tick_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the timer task never ran");
        let extra = ticked.duration_since(started).saturating_sub(SLEEPER);

        let mut outs: Vec<(usize, T)> = (0..tasks)
            .map(|_| {
                done_rx
                    .recv_timeout(Duration::from_secs(60))
                    .expect("a spawned task never finished")
            })
            .collect();
        outs.sort_by_key(|(i, _)| *i);
        (extra, outs.into_iter().map(|(_, out)| out).collect())
    }

    /// The body of the top-level `fn name` in `src`: its declaration line up to
    /// the first `}` in column 0 after it. Comment lines are dropped. `None`
    /// when no such fn exists.
    pub(crate) fn fn_body(src: &str, name: &str) -> Option<String> {
        let decl = regex::Regex::new(&format!(
            r"^(?:pub(?:\([a-z]+\))?\s+)?(?:async\s+)?fn\s+{}\b",
            regex::escape(name)
        ))
        .expect("fn decl regex");
        let lines: Vec<&str> = src.lines().collect();
        let start = lines.iter().position(|l| decl.is_match(l))?;
        let end = (start + 1..lines.len()).find(|&i| lines[i].starts_with('}'))?;
        Some(
            lines[start..=end]
                .iter()
                .filter(|l| !l.trim_start().starts_with("//"))
                .copied()
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    /// Byte ranges of the argument list of every `seam(` call in `body`, from
    /// its `(` to the matching `)`. A turbofish (`seam::<..>(`) counts as the
    /// same call. String and char literals are skipped while matching, so a
    /// paren inside one cannot unbalance the count.
    fn seam_spans(body: &str, seam: &str) -> Vec<(usize, usize)> {
        let re = regex::Regex::new(&format!(
            r"\b{}\s*(?:::\s*<[^()]*>)?\s*\(",
            regex::escape(seam)
        ))
        .expect("seam re");
        let bytes = body.as_bytes();
        let mut spans = Vec::new();
        for m in re.find_iter(body) {
            let open = m.end() - 1;
            let mut depth = 0usize;
            let mut i = open;
            while i < bytes.len() {
                match bytes[i] {
                    b'"' => {
                        i += 1;
                        while i < bytes.len() && bytes[i] != b'"' {
                            if bytes[i] == b'\\' {
                                i += 1;
                            }
                            i += 1;
                        }
                    }
                    b'\'' if i + 2 < bytes.len() && bytes[i + 2] == b'\'' => i += 2,
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            spans.push((open, i));
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        spans
    }

    /// `call(` as a regex. The `\b` before the name and the `\s*\(` after it
    /// mean `provision_session_cwd(` does not match
    /// `provision_session_cwd_off_worker(`.
    fn call_re(call: &str) -> regex::Regex {
        regex::Regex::new(&format!(r"\b{}\s*\(", regex::escape(call))).expect("call re")
    }

    /// Every `call(` in `body` as `(inside, outside)`: `inside` counts the calls
    /// that sit within the argument list of a `seam(` call, and `outside`
    /// counts the bare ones.
    pub(crate) fn calls_inside_and_outside(body: &str, seam: &str, call: &str) -> (usize, usize) {
        let spans = seam_spans(body, seam);
        call_re(call)
            .find_iter(body)
            .fold((0, 0), |(inside, outside), m| {
                if spans.iter().any(|&(s, e)| m.start() > s && m.start() < e) {
                    (inside + 1, outside)
                } else {
                    (inside, outside + 1)
                }
            })
    }

    /// How many times `body` calls `call(`.
    pub(crate) fn count_calls(body: &str, call: &str) -> usize {
        call_re(call).find_iter(body).count()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        calls_inside_and_outside, count_calls, fn_body, timer_delay_while_blocked, MAX_EXTRA_DELAY,
    };
    use super::*;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    const AGENT_RUNTIME: &str = include_str!("agent_runtime.rs");
    const LOOPING: &str = include_str!("looping_agent_supervisor.rs");
    const RESPAWN: &str = include_str!("session/respawn.rs");
    const RESUME_DOOR: &str = include_str!("session/resume_door.rs");
    const ACCOUNT_MIGRATION: &str = include_str!("terminal/account_migration.rs");
    const SCHEDULER_REMOTE: &str = include_str!("scheduler_remote_agent.rs");
    const ISOLATED_EDIT: &str = include_str!("agent_worktree/isolated_edit.rs");
    const AI_SESSION_EXECUTOR: &str = include_str!("orchestration_loop/ai_session_executor.rs");
    const TERMINALS: &str = include_str!("mcp/terminals.rs");
    const STEWARD: &str = include_str!("mcp/steward.rs");
    const TAURI_PROXY: &str = include_str!("mcp/tauri_proxy.rs");
    const BACKEND_RELAY: &str = include_str!("mcp/backend_relay.rs");
    const ACP_CONTINUATION: &str = include_str!("agent_runtime/acp_continuation.rs");
    const AI_SESSION: &str = include_str!("commands/ai_session.rs");

    /// Every async fn that creates an unattended terminal session:
    /// `(file, source, fn, seam, create call)`. Each create call must sit
    /// inside the seam's argument list. The `create_tracked_…` sites and the
    /// HTTP and relay doors' `TerminalManager::create` use
    /// [`run_terminal_create_off_worker`]. Boot resume, account migration and
    /// the respawn receiver are NOT here: they keep `spawn_resumed_pane` inline
    /// on purpose so a cancel lands before or after the spawn, never inside it
    /// (see `resume_door.rs`); [`resume_paths_keep_their_create_inline`] pins
    /// that exclusion.
    const TERMINAL_CREATE_SITES: &[(&str, &str, &str, &str, &str)] = &[
        (
            "agent_runtime.rs",
            AGENT_RUNTIME,
            "run_continuation_terminal",
            "run_terminal_create_off_worker",
            "create_tracked_terminal_session_backend",
        ),
        (
            "agent_runtime.rs",
            AGENT_RUNTIME,
            "run_agent_terminal",
            "run_terminal_create_off_worker",
            "create_tracked_terminal_session_backend",
        ),
        (
            "agent_runtime.rs",
            AGENT_RUNTIME,
            "run_condition_check_terminal",
            "run_terminal_create_off_worker",
            "create_tracked_terminal_session_backend",
        ),
        (
            "looping_agent_supervisor.rs",
            LOOPING,
            "spawn_looping_agent_terminal",
            "run_terminal_create_off_worker",
            "create_tracked_terminal_session_backend",
        ),
        (
            "mcp/terminals.rs",
            TERMINALS,
            "create_terminal_handler",
            "run_terminal_create_off_worker",
            ".create",
        ),
        (
            "mcp/steward.rs",
            STEWARD,
            "start_steward",
            "run_terminal_create_off_worker",
            ".create",
        ),
        (
            "mcp/tauri_proxy.rs",
            TAURI_PROXY,
            "dispatch",
            "run_terminal_create_off_worker",
            ".create",
        ),
        (
            "mcp/backend_relay.rs",
            BACKEND_RELAY,
            "handle_terminal_create",
            "run_terminal_create_off_worker",
            ".create",
        ),
    ];

    /// The resume paths' create is deliberately inline: handed to the blocking
    /// pool it would outlive a cancelled future and open a pane, re-keying the
    /// row onto it, that the respawn's close hold never learns about. Moving it
    /// off-worker needs a cancel-aware design first, not a pin entry. None of
    /// these files uses the create seam at all, and no call sits inside any of
    /// the three blocking-pool seams' argument lists. A hand-off through a bound
    /// closure, a helper that spawns internally, or a renamed re-export from
    /// another module is NOT caught by these checks; the comments at the calls
    /// in `resume_door.rs` and `account_migration.rs` are the guard there
    /// (respawn's call has none).
    ///
    /// Mutation check: wrap respawn's `spawn_resumed_pane` in
    /// `run_terminal_create_off_worker` (or `tokio::task::spawn_blocking`), and
    /// this test fails.
    #[test]
    fn resume_paths_keep_their_create_inline() {
        let definition = regex::Regex::new(r"(?m)^\s*pub\(crate\) fn spawn_resumed_pane\(")
            .expect("definition regex");
        for (file, src) in [
            ("session/respawn.rs", RESPAWN),
            ("session/resume_door.rs", RESUME_DOOR),
            ("terminal/account_migration.rs", ACCOUNT_MIGRATION),
        ] {
            let src = definition.replace_all(src, "");
            assert!(
                count_calls(&src, "spawn_resumed_pane") >= 1,
                "{file} no longer calls spawn_resumed_pane; re-read this pin"
            );
            // A substring ban, not `count_calls`: a turbofish call
            // (`run_terminal_create_off_worker::<..>(`) or a `use .. as` alias
            // would slip past the `name(` regex. Comment lines are dropped
            // first, so a guard comment that names the seam is not a hit.
            let code = src
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !code.contains("run_terminal_create_off_worker"),
                "{file} names the create seam; that breaks the resume cancel invariant"
            );
            for seam in [
                "run_terminal_create_off_worker",
                "spawn_blocking",
                "spawn_blocking_tracked",
            ] {
                let (inside, _) = calls_inside_and_outside(&src, seam, "spawn_resumed_pane");
                assert_eq!(
                    inside, 0,
                    "{file} hands spawn_resumed_pane to {seam}; that breaks the resume cancel invariant"
                );
            }
        }
    }

    /// Every async fn that provisions a session cwd, with the provisioning calls
    /// it makes. Each such call must sit inside a `run_provisioning_off_worker(`
    /// call. Phase 1 of the plan named the fleet pair. `provision_session_cwd`
    /// is the guarded operator-cwd pass that runs the same pair, and
    /// `provision_agent_definitions_recorded` sits in the same block of
    /// `run_agent_subprocess`.
    const PROVISIONING_SITES: &[(&str, &str, &str, &[&str])] = &[
        (
            "agent_runtime.rs",
            AGENT_RUNTIME,
            "run_continuation_terminal",
            &[
                "provision_fleet_commands_for_session",
                "provision_fleet_skills_for_session",
            ],
        ),
        (
            "agent_runtime.rs",
            AGENT_RUNTIME,
            "run_continuation_headless",
            &[
                "provision_agent_definitions_recorded",
                "provision_fleet_commands_for_session",
                "provision_fleet_skills_for_session",
            ],
        ),
        (
            "agent_runtime.rs",
            AGENT_RUNTIME,
            "run_agent_subprocess",
            &[
                "provision_agent_definitions_recorded",
                "provision_fleet_commands_for_session",
                "provision_fleet_skills_for_session",
            ],
        ),
        (
            "looping_agent_supervisor.rs",
            LOOPING,
            "spawn_looping_agent_terminal",
            &[
                "provision_fleet_commands_for_session",
                "provision_fleet_skills_for_session",
            ],
        ),
        (
            "scheduler_remote_agent.rs",
            SCHEDULER_REMOTE,
            "launch",
            &["provision_fleet_for_cwd"],
        ),
        (
            "agent_worktree/isolated_edit.rs",
            ISOLATED_EDIT,
            "provision_session_cwd_off_worker",
            &["provision_session_cwd"],
        ),
    ];

    /// Async fns that provision coord-mcp for the session they spawn. Each must
    /// reach the synchronous `provision_coord_mcp_for_session` only through
    /// `provision_coord_mcp_for_session_off_worker`: the pass reads the secure
    /// store and can fall back to an OS-keychain call before it writes the
    /// session's coord-mcp config. The terminal chokepoint
    /// (`provision_session_cwd`) is not here: it is itself run off the worker,
    /// and is pinned above.
    const COORD_MCP_CALLERS: &[(&str, &str, &str)] = &[
        (
            "agent_runtime.rs",
            AGENT_RUNTIME,
            "run_continuation_terminal",
        ),
        (
            "agent_runtime.rs",
            AGENT_RUNTIME,
            "run_continuation_headless",
        ),
        (
            "agent_runtime/acp_continuation.rs",
            ACP_CONTINUATION,
            "run_continuation_acp",
        ),
        (
            "looping_agent_supervisor.rs",
            LOOPING,
            "spawn_looping_agent_terminal",
        ),
        ("scheduler_remote_agent.rs", SCHEDULER_REMOTE, "launch"),
        ("commands/ai_session.rs", AI_SESSION, "resume_ai_sessions"),
        ("mcp/backend_relay.rs", BACKEND_RELAY, "handle_chat_create"),
    ];

    /// Async fns that once called the synchronous `provision_session_cwd`. They
    /// must now reach it only through `provision_session_cwd_off_worker`.
    const PROVISION_SESSION_CWD_CALLERS: &[(&str, &str, &str)] = &[
        (
            "agent_worktree/isolated_edit.rs",
            ISOLATED_EDIT,
            "acquire_for_terminal",
        ),
        (
            "agent_worktree/isolated_edit.rs",
            ISOLATED_EDIT,
            "acquire_for_worker",
        ),
        (
            "orchestration_loop/ai_session_executor.rs",
            AI_SESSION_EXECUTOR,
            "dispatch_subtask",
        ),
    ];

    /// The PTY-create pin: every unattended terminal-create site makes its
    /// create call inside its seam, and makes it at least once. This is the
    /// test that enters through each real call site. The latency of the seam
    /// itself is `agent_runtime::tests::continuation_terminal_create_runs_off_the_async_workers`.
    ///
    /// Mutation check: replace a site's `run_terminal_create_off_worker(move ||
    /// …).await` with the bare create call, and this test names that site.
    #[test]
    fn continuation_terminal_create_sites_all_run_off_the_async_workers() {
        for (file, src, func, seam, call) in TERMINAL_CREATE_SITES {
            let body = fn_body(src, func).unwrap_or_else(|| panic!("{file}: no fn {func}"));
            let (inside, outside) = calls_inside_and_outside(&body, seam, call);
            assert_eq!(
                outside, 0,
                "{file}::{func} calls {call}( on the async worker — wrap it in {seam}"
            );
            assert!(inside >= 1, "{file}::{func} no longer calls {call}(");
        }
    }

    /// Each HTTP door runs its whole body through [`run_detached`], because
    /// awaiting the create gives it a cancel point it did not have inline. The
    /// relay's own detachment (`runs_off_read_loop`) predates this plan.
    #[test]
    fn the_http_create_doors_run_detached_from_their_request() {
        for (file, src, func, body_fn) in [
            (
                "mcp/terminals.rs",
                TERMINALS,
                "create_terminal_detached",
                "create_terminal_handler",
            ),
            (
                "mcp/steward.rs",
                STEWARD,
                "start_steward_detached",
                "start_steward",
            ),
            (
                "mcp/tauri_proxy.rs",
                TAURI_PROXY,
                "tauri_invoke_handler",
                "dispatch",
            ),
        ] {
            let body = fn_body(src, func).unwrap_or_else(|| panic!("{file}: no fn {func}"));
            assert_eq!(
                calls_inside_and_outside(&body, "run_detached", body_fn),
                (1, 0),
                "{file}::{func} must run {body_fn} inside run_detached"
            );
        }
    }

    /// A create that panics after its child started must not read as "no
    /// child": `child_started` gates removing the session's worktree, so the
    /// typed doors would remove a tree a live child holds.
    ///
    /// Mutation check: map `SpawnFailure` to `before_child`, and this fails.
    #[tokio::test]
    async fn an_incomplete_typed_create_claims_a_child_started() {
        let err =
            run_terminal_create_off_worker::<(), crate::terminal::spawn_refusal::SpawnFailure, _>(
                || panic!("create panicked after CreateProcess"),
            )
            .await
            .expect_err("a panicked create must be an Err");
        assert!(err.child_started, "{}", err.message);
        assert!(err.message.contains("did not complete"), "{}", err.message);
    }

    /// The backend failure carries the same verdict, and no isolated context:
    /// that rode the closure and unwound with it.
    ///
    /// Mutation check: build its failure with `before_child`, and this fails.
    #[tokio::test]
    async fn an_incomplete_backend_create_claims_a_child_and_carries_no_context() {
        let err = run_terminal_create_off_worker::<
            (),
            crate::commands::terminal::BackendSpawnFailure,
            _,
        >(|| panic!("backend create panicked"))
        .await
        .expect_err("a panicked create must be an Err");
        assert!(err.failure.child_started, "{}", err.failure.message);
        assert!(
            err.failure.message.contains("did not complete"),
            "{}",
            err.failure.message
        );
        assert!(err.isolated_ctx.is_none());
    }

    /// The body outlives the request: this is what a client disconnect is.
    ///
    /// Mutation check: make [`run_detached`] just `body.await`. Aborting the
    /// request then drops the body, and the channel below closes unsent.
    #[tokio::test]
    async fn a_detached_body_runs_to_its_end_when_the_request_is_dropped() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let request = tokio::spawn(run_detached(async move {
            let _ = started_tx.send(());
            let _ = go_rx.await;
            let _ = done_tx.send(());
        }));
        started_rx.await.expect("the body never started");
        request.abort();
        let _ = request.await;
        let _ = go_tx.send(());
        done_rx
            .await
            .expect("dropping the request dropped the detached body");
    }

    /// The crash dump's path is only readable on the thread that panicked, so
    /// that is where `on_panic` must run, whichever worker the request's task is
    /// on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_detached_panic_is_retracted_on_the_thread_that_panicked() {
        use std::sync::{Arc, Mutex};
        let panicked_on = Arc::new(Mutex::new(None));
        let retracted_on = Arc::new(Mutex::new(None));
        let (p, r) = (panicked_on.clone(), retracted_on.clone());
        let joined = tokio::spawn(run_detached_with(
            async move {
                *p.lock().unwrap() = Some(std::thread::current().id());
                panic!("stand-in body panic");
            },
            move || *r.lock().unwrap() = Some(std::thread::current().id()),
        ))
        .await;
        assert!(joined.unwrap_err().is_panic());
        let panicked = panicked_on.lock().unwrap().expect("the body never ran");
        assert_eq!(*retracted_on.lock().unwrap(), Some(panicked));
    }

    /// A panic comes back as the same panic, on the request's own task, so the
    /// API's `CatchPanicLayer` answers its 500. A `JoinError` turned into a
    /// normal response would skip that.
    #[tokio::test]
    async fn a_detached_body_panic_is_re_raised_on_the_request_task() {
        let joined = tokio::spawn(run_detached(async { panic!("stand-in body panic") })).await;
        let payload = joined.unwrap_err().into_panic();
        assert_eq!(
            payload.downcast_ref::<&str>().copied(),
            Some("stand-in body panic")
        );
    }

    /// D2, the provisioning half: a burst of provisioning passes must not hold
    /// the async workers. The stand-in sleeps 2 s, roughly a `git ls-files`
    /// probe at its 5 s bound under a slow `CreateProcess`. Four such passes on
    /// a 2-worker runtime must not delay an unrelated 50 ms timer by more than
    /// 500 ms.
    ///
    /// Mutation check: make `run_provisioning_off_worker` call `work()` inline
    /// instead of through `spawn_blocking_tracked`. Then both workers stay
    /// blocked for 2 s and this test fails.
    #[test]
    fn provisioning_off_worker_does_not_delay_the_async_workers() {
        let (extra, outs) = timer_delay_while_blocked(4, |i, entered| async move {
            run_provisioning_off_worker("D:/stand-in/workdir", move || {
                entered.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_secs(2));
                i * 10
            })
            .await
        });
        assert!(
            extra <= MAX_EXTRA_DELAY,
            "four 2 s provisioning passes delayed a 50 ms timer by {extra:?} (bound 500ms) — \
             they ran on the async workers"
        );
        assert_eq!(outs, vec![Some(0), Some(10), Some(20), Some(30)]);
    }

    /// A pass that panics is the fail-soft `None`, never a panic in the spawn
    /// task.
    #[tokio::test]
    async fn provisioning_off_worker_answers_none_for_a_pass_that_panicked() {
        let out: Option<u8> = run_provisioning_off_worker("D:/stand-in/workdir", || {
            panic!("stand-in provisioning panic")
        })
        .await;
        assert_eq!(out, None);
    }

    /// The real pair, run through the seam into a scratch cwd, writes the
    /// bundle. This shows that the provisioners work on a blocking-pool thread
    /// (their registry fetch builds its own runtime on its own thread, which
    /// must not panic there). `vet-plan.md` is one of the commands
    /// `fleet_commands` bundles.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn provisioning_off_worker_writes_the_fleet_bundle_into_the_session_cwd() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let wd = dir.path().to_string_lossy().to_string();
        let work_wd = wd.clone();
        let out = run_provisioning_off_worker(&wd, move || {
            crate::fleet_commands::provision_fleet_commands_for_session(&work_wd);
            crate::fleet_skills::provision_fleet_skills_for_session(&work_wd);
        })
        .await;
        assert_eq!(out, Some(()));
        assert!(
            dir.path()
                .join(".claude")
                .join("commands")
                .join("vet-plan.md")
                .is_file(),
            "the fleet commands were not written into the session cwd"
        );
        assert!(
            dir.path().join(".claude").join("skills").is_dir(),
            "the fleet skills were not written into the session cwd"
        );
    }

    /// The pin: every listed async fn makes each of its provisioning calls
    /// inside `run_provisioning_off_worker(`, and makes it at least once. A fn
    /// that is renamed or loses its call fails here instead of passing
    /// vacuously.
    #[test]
    fn provisioning_off_worker_covers_every_async_call_site() {
        for (file, src, func, calls) in PROVISIONING_SITES {
            let body = fn_body(src, func).unwrap_or_else(|| panic!("{file}: no fn {func}"));
            for call in *calls {
                let (inside, outside) =
                    calls_inside_and_outside(&body, "run_provisioning_off_worker", call);
                assert_eq!(
                    outside, 0,
                    "{file}::{func} calls {call}( on the async worker — wrap it in \
                     run_provisioning_off_worker"
                );
                assert!(inside >= 1, "{file}::{func} no longer calls {call}(");
            }
        }
        for (file, src, func) in PROVISION_SESSION_CWD_CALLERS {
            let body = fn_body(src, func).unwrap_or_else(|| panic!("{file}: no fn {func}"));
            assert_eq!(
                count_calls(&body, "provision_session_cwd"),
                0,
                "{file}::{func} calls the synchronous provision_session_cwd( — use \
                 provision_session_cwd_off_worker"
            );
            assert!(
                count_calls(&body, "provision_session_cwd_off_worker") >= 1,
                "{file}::{func} no longer provisions its cwd"
            );
        }
    }

    /// The coord-mcp pin: every async spawn path that provisions coord-mcp
    /// awaits the off-worker wrapper, and never calls the synchronous pass.
    ///
    /// Mutation check: replace a site's
    /// `provision_coord_mcp_for_session_off_worker(..).await` with the bare
    /// `provision_coord_mcp_for_session(..)`, or drop its `.await`, and this
    /// test names that site.
    #[test]
    fn coord_mcp_provisioning_sites_all_run_off_the_async_workers() {
        for (file, src, func) in COORD_MCP_CALLERS {
            let body = fn_body(src, func).unwrap_or_else(|| panic!("{file}: no fn {func}"));
            assert_eq!(
                count_calls(&body, "provision_coord_mcp_for_session"),
                0,
                "{file}::{func} calls the synchronous `provision_coord_mcp_for_session` on \
                 the async worker — await `provision_coord_mcp_for_session_off_worker`"
            );
            let wrapper_calls = count_calls(&body, "provision_coord_mcp_for_session_off_worker");
            assert!(
                wrapper_calls >= 1,
                "{file}::{func} no longer provisions coord-mcp"
            );
            // An un-awaited wrapper call compiles (with only an unused-future
            // warning) and provisions nothing, so each call must be awaited.
            let awaited = regex::Regex::new(
                r"\bprovision_coord_mcp_for_session_off_worker\s*\([^;]*?\)\s*\.await\b",
            )
            .expect("awaited-call regex")
            .find_iter(&body)
            .count();
            assert_eq!(
                awaited, wrapper_calls,
                "{file}::{func} calls `provision_coord_mcp_for_session_off_worker` without \
                 awaiting it, so the pass never runs"
            );
        }
    }

    /// The census half of the coord-mcp pin. The rosters above are kept by
    /// hand, so a NEW caller of either synchronous pass anywhere in the crate
    /// fails here until it is routed through its off-worker door.
    ///
    /// Each source file is read with comments, string literals and char
    /// literals removed (an assert message naming a call is not a call), and a
    /// `fn <name>(` definition is not counted as a call. Calls are then allowed
    /// only inside the named fns: the off-worker door that wraps the pass, and
    /// for the coord-mcp pass also `provision_session_cwd` — which is allowed
    /// only because its own census below confines it to
    /// `provision_session_cwd_off_worker`.
    fn sync_pass_calls_outside_their_doors(pass: &str, allowed_in: &[(&str, &str)]) -> Vec<String> {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read src dir").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        // Whole-line `//` comments are dropped; then char literals (so a `'"'`
        // cannot open a string), then string literals, are blanked.
        fn code_only(src: &str) -> String {
            let no_comments = src
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            let chars = regex::Regex::new(r#"'(?:\\.|[^'\\\n])'"#).expect("char literal re");
            let strings = regex::Regex::new(r#"(?s)"(?:\\.|[^"\\])*""#).expect("string literal re");
            let no_chars = chars.replace_all(&no_comments, "' '");
            strings.replace_all(&no_chars, "\"\"").into_owned()
        }
        let definition = regex::Regex::new(&format!(r"\bfn\s+{}\s*\(", regex::escape(pass)))
            .expect("definition re");

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&root, &mut files);
        assert!(
            files.len() > 100,
            "the census read only {} source files under {} — it is not looking at the crate",
            files.len(),
            root.display()
        );
        let mut offenders = Vec::new();
        for path in files {
            let rel = path
                .strip_prefix(&root)
                .expect("under src")
                .to_string_lossy()
                .replace('\\', "/");
            let src = std::fs::read_to_string(&path).expect("read source file");
            let code = code_only(&src);
            let calls = count_calls(&code, pass) - definition.find_iter(&code).count();
            let allowed: usize = allowed_in
                .iter()
                .filter(|(file, _)| *file == rel)
                .map(|(file, func)| {
                    let body =
                        fn_body(&src, func).unwrap_or_else(|| panic!("{file}: no fn {func}"));
                    count_calls(&code_only(&body), pass)
                })
                .sum();
            if calls > allowed {
                offenders.push(format!("{rel} ({calls} call(s), {allowed} allowed)"));
            }
        }
        offenders
    }

    /// No caller of the synchronous coord-mcp pass outside its doors.
    ///
    /// Mutation check: add a bare `provision_coord_mcp_for_session(` call to any
    /// source file (an async fn in `coord_mcp.rs` included), and this test
    /// names the file.
    #[test]
    fn only_the_off_worker_doors_call_the_synchronous_coord_mcp_pass() {
        let offenders = sync_pass_calls_outside_their_doors(
            "provision_coord_mcp_for_session",
            &[
                ("coord_mcp.rs", "provision_coord_mcp_for_session_off_worker"),
                ("agent_worktree/isolated_edit.rs", "provision_session_cwd"),
            ],
        );
        assert!(
            offenders.is_empty(),
            "the synchronous `provision_coord_mcp_for_session` is called outside its \
             off-worker doors: {offenders:?}"
        );
    }

    /// No caller of the synchronous `provision_session_cwd` outside
    /// `provision_session_cwd_off_worker`. This is what makes the coord-mcp
    /// census's `provision_session_cwd` allowance sound: the pass that one
    /// allows is itself only reachable off the worker.
    ///
    /// Mutation check: call `provision_session_cwd(` from any async fn, and this
    /// test names the file.
    #[test]
    fn only_its_off_worker_door_calls_the_synchronous_provision_session_cwd() {
        let offenders = sync_pass_calls_outside_their_doors(
            "provision_session_cwd",
            &[(
                "agent_worktree/isolated_edit.rs",
                "provision_session_cwd_off_worker",
            )],
        );
        assert!(
            offenders.is_empty(),
            "the synchronous `provision_session_cwd` is called outside \
             `provision_session_cwd_off_worker`: {offenders:?}"
        );
    }

    /// The pin's mutation twin: a bare call is counted outside the seam, a call
    /// wrapped in a multi-statement closure is counted inside it, and a paren
    /// in a string literal does not end the span early.
    #[test]
    fn provisioning_off_worker_pin_tells_a_bare_call_from_a_wrapped_one() {
        let bare = "async fn f() {\n    provision_fleet_skills_for_session(&wd);\n}";
        assert_eq!(
            calls_inside_and_outside(
                bare,
                "run_provisioning_off_worker",
                "provision_fleet_skills_for_session"
            ),
            (0, 1)
        );
        let wrapped = "async fn f() {\n    run_provisioning_off_worker(&wd, move || {\n        \
                       warn!(\"a ) in a string\");\n        provision_fleet_skills_for_session(&w);\n    \
                       })\n    .await;\n}";
        assert_eq!(
            calls_inside_and_outside(
                wrapped,
                "run_provisioning_off_worker",
                "provision_fleet_skills_for_session"
            ),
            (1, 0)
        );
    }
}
