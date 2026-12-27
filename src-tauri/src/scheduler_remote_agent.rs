//! Scheduled `RemoteAgent` launch through the runner's OWN spawn seam.
//!
//! Plan `2026-09-13-nightly-return-to-main-sweep`, Phase 5b.
//!
//! ## What was wrong
//!
//! `SchedulerService::launch_remote_agent` used to `POST /prompts/run` to the
//! runner's own HTTP API, whose `run_prompt` handler spawns
//! `qontinui-claude-config/scripts/spawn-independent-claude.py`. Three defects,
//! all measured in that plan's Phase 0 (2026-09-13, runner build `82a0c8b75`):
//!
//! 1. **It needs a `qontinui-claude-config` checkout.** A runner-only device —
//!    the population the nightly `/return-to-main` job is meant to reach — has
//!    no such checkout, so the launch fails there before any session exists.
//!    And even where the checkout exists, the path provisions no bundled fleet
//!    commands or skills: `/whereami` resolved on the operator box only because
//!    that box has the config repo.
//! 2. **The scheduler could not observe completion.** The session exited 0 and
//!    was still marked `failed: "Auto-failed by zombie sweep: no sessions ever
//!    started"`, with the scheduler history stuck at `running` — the spawn
//!    wrapper never wrote the `task_runs` row the poller watches.
//! 3. **The prompt was buried.** The task prompt landed at line 291 of a
//!    387-line generated wrapper, and a probe session refused its task as a
//!    suspected prompt injection.
//!
//! ## What this does instead
//!
//! The same primitives the gate-continuation and looping-agent spawns use —
//! `.mcp.json` provisioning, the bundled fleet commands and skills, the
//! most-available-account pin, the trust pre-accept, the runner-context
//! briefing — feed ONE headless `claude` child spawned by
//! [`crate::agent_runtime::spawn_claude_child`], with the task prompt as the
//! child's primary instruction and nothing wrapped around it. The scheduler
//! then AWAITS the child: exit code 0 is success, anything else is a failure
//! with the code, and the task's `timeout_seconds` kills it. Completion is the
//! child exiting, which needs no `task_runs` row and no zombie sweep.
//!
//! ## Why a headless child and not the visible terminal seam
//!
//! The plan's vet pointed at `run_continuation_terminal` (a visible, INTERACTIVE
//! tab). The property it wanted from that seam was *provisioning built in and
//! no ccfg dependency* — which the headless child also has — but an interactive
//! session has no exit: it idles at its prompt after the work, so "the job
//! finished" is unobservable without an idle heuristic, `--max-turns` is a
//! print-mode flag the interactive CLI ignores, and the terminal seam needs a
//! Tauri webview, which is exactly what a headless Linux runner lacks — the
//! plan's Linux Phase-7 continuation, gate `c59bd18e`, recorded
//! `consumed_outcome: "spawn_failed: no Tauri AppHandle (runner has no webview
//! runtime) — cannot open a visible terminal"` at 2026-09-14T11:13Z
//! (`coord_gate_list`, work unit `2026-09-13-nightly-return-to-main-sweep`). A
//! scheduled job is
//! unattended by definition — nobody is at the keyboard to answer an
//! `AskUserQuestion` — so the interactive property bought nothing and cost the
//! completion signal. The headless child is the shape whose end is its exit.
//!
//! The child's stdout/stderr are pumped to `~/.qontinui/scheduler-runs/<execution>.log`
//! so a night's transcript survives the process.
//!
//! ## The child's tree, and the runner's own end
//!
//! The child is the leader of its own process group (a job object on Windows),
//! so the timeout kill reaches the `bash` / `git` / MCP descendants a
//! `/return-to-main` session is mid-way through, not `claude` alone; on a clean
//! exit the group is released rather than reaped, and on an unreadable exit
//! status it is reaped, matching [`crate::process_helpers::run_with_timeout`]
//! on both arms. What
//! this path does NOT do is watch the scheduler's `stop_signal` or the
//! runtime's shutdown. What happens to the child then depends on HOW the
//! runner ends: on the `std::process::exit` paths `main.rs` takes no
//! destructor runs, the child outlives the runner, and its history row stays
//! `running` until the next runner start's reconciler looks at it; on a path
//! that DROPS the detached task holding the guard (a runtime shutdown, a
//! `JoinHandle::abort`) the guard's drop kills the whole tree with no
//! `finalize_async_execution`; and under a systemd unit with
//! `KillMode=control-group` the cgroup kill takes the child regardless of
//! process group. That is the same posture every other `tokio::spawn`ed
//! scheduler task has today (`stop_scheduler_service` has no caller), stated
//! here with its conditions rather than implied.

use std::path::PathBuf;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{info, warn};

use qontinui_types::scheduler::McpConnectionRef;

/// Everything a scheduled `RemoteAgent` task carries that the spawn needs.
#[derive(Debug, Clone)]
pub(crate) struct RemoteAgentSpec {
    pub task_name: String,
    /// The scheduler history row this run writes — names the log file.
    pub execution_id: String,
    pub prompt: String,
    pub working_directory: Option<String>,
    pub model: Option<String>,
    pub allowed_tools: Vec<String>,
    pub mcp_connections: Vec<McpConnectionRef>,
    pub max_turns: u32,
    pub timeout: Duration,
}

/// How a scheduled run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteAgentOutcome {
    pub success: bool,
    pub error: Option<String>,
    pub exit_code: Option<i64>,
    pub timed_out: bool,
    /// The child exited non-zero and its own log ends on an account-limit
    /// answer (plan
    /// `2026-11-13-devops-scheduled-remote-agent-relaunches-into-an-exhausted-account`).
    /// The scheduler cools that account and relaunches the slot elsewhere;
    /// it never answers this with an auto-fix session.
    pub rate_limited: Option<RateLimited>,
}

/// A run that died on an account limit, and the account it ran under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RateLimited {
    /// The config dir the CHILD resolved — its spawn preconditions' own
    /// `account_config_dir`, never the shared global, which a sibling spawn
    /// may have repointed since. `None` when the child ran under the ambient
    /// account (no `CLAUDE_CONFIG_DIR`), which nothing can cool.
    pub account: Option<String>,
    /// The matched pattern and the banner's own reset, if it stated one.
    pub hit: crate::ai_provider::limit_hit::LimitHit,
}

/// The history-row error for a limit hit. An unknown reset renders
/// `UNKNOWN`, never a guess.
pub(crate) fn limit_error(
    account: Option<&str>,
    resets: Option<chrono::DateTime<chrono::Utc>>,
) -> String {
    format!(
        "scheduled session hit the usage limit of {} (resets {})",
        account.unwrap_or("<ambient account>"),
        crate::ai_provider::limit_hit::render_reset(resets)
    )
}

/// The account a limit hit on THIS child cools: the config dir its own spawn
/// resolved, from its `SpawnPreconditions` snapshot. Never the shared
/// resolved dir (`ai_provider::get_resolved_config_dir`), which a sibling
/// spawn may have repointed by the time this child exits.
pub(crate) fn limited_account_dir(
    preconditions: &crate::claude_session::spawn_preconditions::SpawnPreconditions,
) -> Option<String> {
    preconditions.snapshot().account_config_dir
}

/// The last [`LIMIT_TAIL_BYTES`](crate::ai_provider::limit_hit::LIMIT_TAIL_BYTES)
/// of this attempt's log, decoded lossily. `None` when it cannot be read.
pub(crate) async fn read_log_tail(path: &std::path::Path, max: u64) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut f = tokio::fs::File::open(path).await.ok()?;
    let len = f.metadata().await.ok()?.len();
    f.seek(std::io::SeekFrom::Start(len.saturating_sub(max)))
        .await
        .ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).await.ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// A launched run: the identity the scheduler records, plus the future that
/// resolves when the child exits (or is killed at the timeout).
pub(crate) struct RemoteAgentLaunch {
    /// The pinned Claude session id — what the scheduler history row records
    /// as its `session_id`.
    pub session_id: String,
    pub workdir: String,
    pub log_path: Option<PathBuf>,
    pub completion: std::pin::Pin<Box<dyn std::future::Future<Output = RemoteAgentOutcome> + Send>>,
}

/// Where a scheduled run's transcript lands: `~/.qontinui/scheduler-runs/`.
pub(crate) fn scheduler_logs_root() -> Option<PathBuf> {
    qontinui_runner_lib::ambient::qontinui_dir().map(|d| d.join("scheduler-runs"))
}

/// The directory under `~/.qontinui` a scheduled run gets when neither the task
/// nor the machine names one.
const SCHEDULED_TASKS_DIR: &str = "scheduled-tasks";

/// Which source answered [`resolve_workdir`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkdirSource {
    Configured,
    WorkspaceRoot,
    RunnerOwned,
}

/// The cwd the session runs in: the task's `working_directory`, else the
/// workspace root (the directory whose depth-1 children are the primary
/// checkouts — what `/return-to-main` needs), else the runner's own
/// `~/.qontinui/scheduled-tasks/`, created when absent.
///
/// The runner's process cwd is never used: on an installed build it is
/// whatever the launcher started it in, which no task chose.
///
/// A configured directory that does not exist is a launch FAILURE, not a
/// silent fallback: the task named a place and it is not there.
pub(crate) fn resolve_workdir(configured: Option<&str>) -> Result<PathBuf, String> {
    let (dir, source) = resolve_workdir_from(
        configured,
        crate::workspace_paths::workspace_root,
        qontinui_runner_lib::ambient::qontinui_dir,
    )?;
    info!(workdir = %dir.display(), ?source, "scheduled run: working directory resolved");
    Ok(dir)
}

/// Core of [`resolve_workdir`] over injected sources. They are closures so a
/// task that names its directory reads neither of the other two.
fn resolve_workdir_from(
    configured: Option<&str>,
    workspace_root: impl FnOnce() -> Option<PathBuf>,
    qontinui_dir: impl FnOnce() -> Option<PathBuf>,
) -> Result<(PathBuf, WorkdirSource), String> {
    if let Some(dir) = configured.map(str::trim).filter(|d| !d.is_empty()) {
        let p = PathBuf::from(dir);
        return if p.is_dir() {
            Ok((p, WorkdirSource::Configured))
        } else {
            Err(format!(
                "working_directory '{dir}' is not a directory on this device"
            ))
        };
    }
    if let Some(root) = workspace_root() {
        return Ok((root, WorkdirSource::WorkspaceRoot));
    }
    const REMEDY: &str =
        "Set the task's working directory, or the \"Workspace root\" setting, and run it again";
    let Some(home) = qontinui_dir() else {
        return Err(format!(
            "this task names no working directory, no workspace root is set, and this device has \
             no home directory to hold the runner's {SCHEDULED_TASKS_DIR} folder. {REMEDY}"
        ));
    };
    let dir = home.join(SCHEDULED_TASKS_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| {
        format!(
            "this task names no working directory, no workspace root is set, and the runner's \
             folder {} could not be created: {e}. {REMEDY}",
            dir.display()
        )
    })?;
    Ok((dir, WorkdirSource::RunnerOwned))
}

/// The prompt the child receives: the task prompt FIRST and verbatim, with the
/// declared MCP connection refs (if any) appended as a trailing section rather
/// than a header. Phase 0 measured a session refusing a task that arrived
/// inside a wrapper; the task must be the first thing the model reads.
pub(crate) fn compose_prompt(prompt: &str, mcp_connections: &[McpConnectionRef]) -> String {
    if mcp_connections.is_empty() {
        return prompt.to_string();
    }
    let mut out = String::from(prompt.trim_end());
    out.push_str(
        "\n\n---\n\n## Requested MCP connections\n\nThis scheduled task declared the following MCP \
         connection refs. They are resolved against the runner's existing MCP config; \
         per-call overrides are not wired.\n\n",
    );
    for conn in mcp_connections {
        match &conn.url {
            Some(url) => out.push_str(&format!("- **{}** (override URL: {url})\n", conn.name)),
            None => out.push_str(&format!(
                "- **{}** (use the runner's configured URL)\n",
                conn.name
            )),
        }
    }
    out
}

/// The CLI flags that make the child a bounded, single-shot run. Pure, so the
/// argv shape is pinned by a test rather than by whatever the CLI accepted last.
///
/// `-p` (print mode) is what makes `--max-turns` honoured and what makes the
/// child EXIT when the task is done — an interactive session would idle at its
/// prompt forever. `--dangerously-skip-permissions` for the same reason every
/// autonomous spawn carries it: nobody is at the keyboard to click Allow.
///
/// When the operator selected the allow-list session posture
/// (`settings.claude_session_permission`, plan
/// `2026-10-09-spec-front-end-of-the-software-factory` D7), bypass is replaced by
/// `--permission-mode dontAsk` and a tool list that can only NARROW the
/// operator's: the INTERSECTION of the task's `allowed_tools` and the
/// operator's list (review M1), or the operator's list when the task declares
/// none. A task whose tools share nothing with the operator's list is refused —
/// running it with the task's wider list, or with none, would both be wrong.
/// `--allowedTools` is rendered by the shared
/// [`allowed_tools_args`](crate::session::launch_spec::allowed_tools_args).
pub(crate) fn claude_args(
    session_id: &str,
    model: Option<&str>,
    allowed_tools: &[String],
    max_turns: u32,
    session_permission: &crate::session::launch_spec::SessionPermissionSetting,
) -> Result<Vec<String>, String> {
    use crate::session::launch_spec::{allowed_tools_args, intersect_tool_lists, PermissionMode};

    let task_tools = allowed_tools_args(allowed_tools);
    let (permission, tools_tail) = match session_permission.apply(PermissionMode::DangerouslySkip) {
        PermissionMode::AllowList { tools } => {
            let effective = if task_tools.is_empty() {
                tools.clone()
            } else {
                let kept = intersect_tool_lists(&tools, allowed_tools);
                if kept.is_empty() {
                    return Err(format!(
                        "scheduled task refused: none of its allowed_tools {allowed_tools:?} is on \
                         the operator's session allow-list {tools:?}"
                    ));
                }
                kept
            };
            (
                PermissionMode::AllowList { tools: Vec::new() }.render(),
                allowed_tools_args(&effective),
            )
        }
        other => (other.render(), task_tools),
    };

    let mut args = vec!["-p".to_string()];
    args.extend(permission);
    args.extend([
        "--session-id".to_string(),
        session_id.to_string(),
        "--max-turns".to_string(),
        max_turns.to_string(),
    ]);
    if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
        args.push("--model".to_string());
        args.push(m.to_string());
    }
    args.extend(tools_tail);
    Ok(args)
}

/// Classify a child's end into the scheduler's `(success, error)` pair.
///
/// `log_tail` is the end of THIS attempt's log and `account_dir` the config
/// dir the child resolved. A non-zero exit whose tail carries a limit answer
/// is `rate_limited`, with an error naming the account and its reset; any
/// other non-zero exit keeps `"scheduled session exited with code N"`.
pub(crate) fn classify_exit(
    status: Result<Option<i32>, String>,
    timed_out: bool,
    timeout: Duration,
    log_tail: Option<&str>,
    account_dir: Option<&str>,
) -> RemoteAgentOutcome {
    if timed_out {
        return RemoteAgentOutcome {
            success: false,
            error: Some(format!(
                "scheduled session exceeded timeout_seconds={} and was killed",
                timeout.as_secs()
            )),
            exit_code: None,
            timed_out: true,
            rate_limited: None,
        };
    }
    match status {
        Ok(Some(0)) => RemoteAgentOutcome {
            success: true,
            error: None,
            exit_code: Some(0),
            timed_out: false,
            rate_limited: None,
        },
        Ok(Some(code)) => {
            let hit = log_tail.and_then(crate::ai_provider::limit_hit::classify_limit_tail);
            match hit {
                Some(hit) => RemoteAgentOutcome {
                    success: false,
                    error: Some(limit_error(account_dir, hit.banner_reset)),
                    exit_code: Some(i64::from(code)),
                    timed_out: false,
                    rate_limited: Some(RateLimited {
                        account: account_dir.map(str::to_string),
                        hit,
                    }),
                },
                None => RemoteAgentOutcome {
                    success: false,
                    error: Some(format!("scheduled session exited with code {code}")),
                    exit_code: Some(i64::from(code)),
                    timed_out: false,
                    rate_limited: None,
                },
            }
        }
        Ok(None) => RemoteAgentOutcome {
            success: false,
            error: Some("scheduled session was terminated by a signal".to_string()),
            exit_code: None,
            timed_out: false,
            rate_limited: None,
        },
        Err(e) => RemoteAgentOutcome {
            success: false,
            error: Some(format!("waiting on the scheduled session failed: {e}")),
            exit_code: None,
            timed_out: false,
            rate_limited: None,
        },
    }
}

/// Launch the run. Provisioning, account pin and the spawn happen HERE; the
/// returned `completion` future owns the child and resolves when it ends.
///
/// `account` is the caller's choice of config dir. `None` (a scheduled tick)
/// picks the most-available account. `Some(dir)` (a limit relaunch whose
/// decision named an account) skips the picker and spawns the child under
/// exactly that dir — the spawn's account override — so the picker, whose
/// snapshot reads a failed probe as exhausted, cannot land it elsewhere.
pub(crate) async fn launch(
    spec: RemoteAgentSpec,
    bound_port: Option<u16>,
    account: Option<String>,
) -> Result<RemoteAgentLaunch, String> {
    let workdir = resolve_workdir(spec.working_directory.as_deref())?;
    let workdir_s = workdir.to_string_lossy().to_string();

    // UNATTENDED spawn — respect the critical resource floor, exactly like the
    // gate-continuation and looping-agent spawns. A refusal is a launch
    // failure the scheduler's backoff path retries; it never starts a `claude`
    // on a starved box.
    crate::resource_guard::precheck_spawn("scheduled remote agent", false)?;

    // Provision what a session on a runner-only device has no other source
    // for: the coord-mcp door, the bundled fleet commands, the bundled fleet
    // skills (`/return-to-main` among them) and the bundled subagent
    // definitions.
    //
    // The working directory is the OPERATOR's choice (or, when nobody chose, the
    // runner's own `scheduled-tasks` folder), so the fleet trees go through the
    // same gate the terminal chokepoint uses
    // (`isolated_edit::provision_fleet_for_cwd`): where the cwd's `.claude/` is
    // tracked by its repository, commands and skills are skipped whole-tree,
    // and agent definitions are written only into an allocated agent worktree
    // — an operator's checkout gets no untracked agent files. Elsewhere all
    // three are provisioned as before, each skipping a destination the
    // enclosing repo tracks.
    let coord_mcp =
        crate::coord_mcp::provision_coord_mcp_for_session_off_worker(&workdir_s, bound_port, None)
            .await;
    // The fleet provisioning on the blocking pool: each pass joins a registry
    // fetch and polls a `git ls-files` child (plan
    // 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap, D2).
    {
        let wd = workdir_s.clone();
        crate::spawn_off_worker::run_provisioning_off_worker(&workdir_s, move || {
            crate::agent_worktree::isolated_edit::provision_fleet_for_cwd(&wd);
        })
        .await;
    }

    // No account pick here: with no pin, `spawn_claude_child` takes this
    // spawn's own most-available pick, so the child does not spawn under a
    // quota-exhausted default and die on its first request. A caller that
    // already chose an account pins it through the spawn override below.

    let session_id = uuid::Uuid::new_v4().to_string();
    let prompt = compose_prompt(&spec.prompt, &spec.mcp_connections);
    let args = claude_args(
        &session_id,
        spec.model.as_deref(),
        &spec.allowed_tools,
        spec.max_turns,
        &crate::settings::get_claude_session_permission(),
    )?;

    // A chosen account is a PIN for this spawn; `None` lets the spawn take its
    // own pick.
    let account_pin = account.map(crate::ai_provider::AccountChoice::Pinned);
    let (mut child, preconditions) = crate::agent_runtime::spawn_claude_child(
        &workdir_s,
        &prompt,
        account_pin.as_ref(),
        coord_mcp,
        &args,
        true,
        None,
    )
    .await
    .map_err(|e| format!("spawn scheduled session: {e:#}"))?;
    // The account THIS child resolved, read from its own spawn preconditions:
    // the dir a limit hit cools. Never the shared resolved dir, which a
    // sibling spawn may have repointed by the time this child exits.
    let account_dir = limited_account_dir(&preconditions);
    // The whole tree, addressable by one kill (see the module doc).
    let tree = crate::process_helpers::ChildTreeGuard::attach_armed_tokio(&child);

    let pid = child.id();
    if let Some(p) = pid {
        // Exempt from the session-tracking health check for its lifetime — a
        // headless child legitimately has no PTY lifecycle record.
        crate::session::tracking_health::register_headless_claude_pid(p);
    }
    info!(
        "scheduler: RemoteAgent task '{}' spawned headless claude pid={:?} session_id={} cwd={} max_turns={} timeout={}s",
        spec.task_name,
        pid,
        session_id,
        workdir_s,
        spec.max_turns,
        spec.timeout.as_secs()
    );

    let log_path = scheduler_logs_root().map(|d| d.join(format!("{}.log", spec.execution_id)));
    let pump_log = log_path.clone();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let timeout = spec.timeout;
    let task_name = spec.task_name.clone();
    let tail_path = log_path.clone();

    let completion = Box::pin(async move {
        let pump = tokio::spawn(pump_to_log(stdout, stderr, pump_log));
        let waited = tokio::time::timeout(timeout, child.wait()).await;
        let (status, timed_out) = match waited {
            Ok(Ok(st)) => {
                // Clean end: release the group, do not reap what it left.
                tree.disarm();
                (Ok(st.code()), false)
            }
            Ok(Err(e)) => {
                // A tokio `wait()` error means the leader's status could not
                // be read (in effect ECHILD). That says nothing about its
                // descendants — a process group outlives its leader, and the
                // control test on the tree guard relies on exactly that — so
                // an unreadable status is closer to "unknown" than to
                // "clean", and the guard is DROPPED (the group is reaped),
                // as `run_with_timeout` does on its wait-error arm. Unreachable
                // in practice: nothing in this binary does `waitpid(-1)` or
                // ignores SIGCHLD, so tokio cannot lose the status today.
                drop(tree);
                (Err(e.to_string()), false)
            }
            Err(_elapsed) => {
                warn!(
                    "scheduler: RemoteAgent task '{task_name}' hit its {}s timeout — killing pid={pid:?} and its process tree",
                    timeout.as_secs()
                );
                // Drop = kill the whole group / job; then reap the leader.
                drop(tree);
                let _ = child.kill().await;
                (Ok(None), true)
            }
        };
        // Let the pump drain what the child wrote before it died.
        let _ = tokio::time::timeout(Duration::from_secs(5), pump).await;
        if let Some(p) = pid {
            crate::session::tracking_health::unregister_headless_claude_pid(p);
        }
        // A non-zero exit: read the end of THIS attempt's log (one file per
        // execution) for an account-limit answer.
        let tail = match (&status, &tail_path) {
            (Ok(Some(code)), Some(p)) if *code != 0 && !timed_out => {
                read_log_tail(p, crate::ai_provider::limit_hit::LIMIT_TAIL_BYTES).await
            }
            _ => None,
        };
        classify_exit(
            status,
            timed_out,
            timeout,
            tail.as_deref(),
            account_dir.as_deref(),
        )
    });

    Ok(RemoteAgentLaunch {
        session_id,
        workdir: workdir_s,
        log_path,
        completion,
    })
}

/// Forward `reader`'s lines to `tx`, decoding lossily. Byte-wise (`read_until`)
/// rather than `lines()`, which errors on non-UTF-8 and would end the loop,
/// close the pipe and let the child die on SIGPIPE/EPIPE. Keeps draining until
/// EOF or a real read error; stops early only when the receiver is gone.
async fn read_lossy_lines<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    prefix: &str,
    tx: tokio::sync::mpsc::Sender<String>,
) {
    use tokio::io::AsyncBufReadExt;
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                let line = format!("{prefix}{}", String::from_utf8_lossy(&buf));
                if tx.send(line).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Copy the child's stdout and stderr, line by line, into the run's log file.
/// Fail-soft: a log that cannot be opened costs the transcript, not the run.
pub(crate) async fn pump_to_log(
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    log_path: Option<PathBuf>,
) {
    let mut log = match log_path {
        Some(p) => {
            if let Some(parent) = p.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            match tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&p)
                .await
            {
                Ok(f) => Some(f),
                Err(e) => {
                    warn!("scheduler: cannot open run log {}: {e}", p.display());
                    None
                }
            }
        }
        None => None,
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(256);
    let mut readers = Vec::new();
    if let Some(out) = stdout {
        let tx = tx.clone();
        readers.push(tokio::spawn(async move {
            read_lossy_lines(out, "", tx).await;
        }));
    }
    if let Some(err) = stderr {
        let tx = tx.clone();
        readers.push(tokio::spawn(async move {
            read_lossy_lines(err, "[stderr] ", tx).await;
        }));
    }
    drop(tx);
    while let Some(line) = rx.recv().await {
        if let Some(f) = log.as_mut() {
            let _ = f.write_all(line.as_bytes()).await;
            let _ = f.write_all(b"\n").await;
        }
    }
    for r in readers {
        let _ = r.await;
    }
    if let Some(f) = log.as_mut() {
        let _ = f.flush().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A3: the launch provisions the fleet trees through the operator-cwd gate,
    /// never through the ungated per-provisioner calls. Pinned on the source,
    /// because `launch` spawns a real `claude`.
    #[test]
    fn scheduler_launch_provisions_through_the_operator_cwd_gate() {
        // CRLF-normalised (a Windows checkout may carry `\r\n`), and split rather
        // than sliced so `clippy::string_slice` holds.
        let src = include_str!("scheduler_remote_agent.rs").replace("\r\n", "\n");
        let (_, launch) = src
            .split_once("pub(crate) async fn launch(")
            .expect("launch");
        let (launch, _) = launch.split_once("\n}\n").expect("end of launch");
        assert!(launch.contains("isolated_edit::provision_fleet_for_cwd(&wd)"));
        for ungated in [
            "provision_agent_definitions_recorded(",
            "provision_fleet_commands_for_session(",
            "provision_fleet_skills_for_session(",
        ] {
            assert!(!launch.contains(ungated), "launch calls {ungated} ungated");
        }
    }

    /// A limit relaunch's account is pinned: `launch` hands `Some(account)` to
    /// `spawn_claude_child` as the spawn's account override, and runs no
    /// picker of its own — with no pin, `spawn_claude_child` takes this
    /// spawn's own pick (plan
    /// `2026-11-05-a-spawn-takes-its-own-account-pick-not-the-shared-resolved-dir`).
    /// Pinned on the source, because `launch` spawns a real `claude`.
    #[test]
    fn launch_pins_a_chosen_account_and_runs_no_picker() {
        let src = include_str!("scheduler_remote_agent.rs").replace("\r\n", "\n");
        let (_, launch) = src
            .split_once("pub(crate) async fn launch(")
            .expect("launch");
        let (launch, _) = launch.split_once("\n}\n").expect("end of launch");
        let (sig, body) = launch.split_once(") -> Result<").expect("signature");
        assert!(sig.contains("account: Option<String>,"), "{sig}");
        assert!(
            !body.contains(&["crate::ai_provider::", "pick_best_account"].concat()),
            "launch must not pick: spawn_claude_child takes the spawn's own pick"
        );

        // The spawn receives the chosen account as its override.
        let (_, spawn) = body
            .split_once("crate::agent_runtime::spawn_claude_child(")
            .expect("spawn");
        let (args, _) = spawn.split_once(".await").expect("spawn args");
        let args: Vec<&str> = args.split(',').map(str::trim).collect();
        assert_eq!(args.get(2), Some(&"account_pin.as_ref()"), "{args:?}");
        assert!(
            body.contains("account.map(crate::ai_provider::AccountChoice::Pinned)"),
            "the chosen account is carried as a pin"
        );
    }

    /// A3: through that gate, an operator's checkout whose `.claude/` the
    /// repository tracks (not an allocated worktree) receives no agent files.
    #[test]
    fn scheduler_gate_writes_no_agent_files_into_a_tracked_operator_checkout() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        crate::provision_guard::test_support::git_init(root);
        std::fs::create_dir_all(root.join(".claude/commands")).unwrap();
        std::fs::write(root.join(".claude/commands/own.md"), b"own").unwrap();
        crate::provision_guard::test_support::git_add(
            root,
            std::path::Path::new(".claude/commands/own.md"),
        );

        crate::agent_worktree::isolated_edit::provision_fleet_for_cwd(root.to_str().unwrap());

        let agents = root.join(".claude/agents");
        let written = std::fs::read_dir(&agents).map(|d| d.count()).unwrap_or(0);
        assert_eq!(
            written, 0,
            "no agent file lands in an operator's tracked checkout"
        );
        assert_eq!(
            std::fs::read(root.join(".claude/commands/own.md")).unwrap(),
            b"own",
            "the checkout's own tracked command is byte-unchanged"
        );
        let commands = std::fs::read_dir(root.join(".claude/commands"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(commands, vec!["own.md".to_string()], "no command was added");

        // The skip is RECORDED, not silent: the ledger holds the operator-checkout
        // agent row, and the commands pass as repo-authored.
        let ledger = crate::capability_manifest::session_provision_ledger(root.to_str().unwrap())
            .expect("the gate records its skips against this workdir");
        let agent_rows: Vec<_> = ledger
            .reports
            .iter()
            .filter(|r| r.capability == "agent_definitions")
            .collect();
        assert_eq!(agent_rows.len(), 1, "{agent_rows:?}");
        assert_eq!(agent_rows[0].written, 0);
        assert!(
            agent_rows[0].skipped.iter().any(|u| matches!(
                &u.reason,
                crate::capability_manifest::SkipReason::Unresolved(why)
                    if why.contains("not an allocated agent worktree")
            )),
            "{:?}",
            agent_rows[0].skipped
        );
        assert!(
            ledger
                .reports
                .iter()
                .any(|r| r.capability == "fleet_commands"
                    && r.written == 0
                    && !r.skipped.is_empty()
                    && r.skipped
                        .iter()
                        .all(|u| u.reason == crate::capability_manifest::SkipReason::RepoAuthored)),
            "the commands pass is recorded as repo-authored: {:?}",
            ledger.reports
        );
    }

    #[tokio::test]
    async fn read_lossy_lines_survives_non_utf8_and_keeps_draining() {
        let data: &[u8] = b"ok\n\xff\xfe bad\r\nafter\n";
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        read_lossy_lines(data, "p:", tx).await;
        let mut got = Vec::new();
        while let Some(l) = rx.recv().await {
            got.push(l);
        }
        assert_eq!(got, vec!["p:ok", "p:\u{fffd}\u{fffd} bad", "p:after"]);
    }

    #[test]
    fn prompt_is_first_and_verbatim_when_no_mcp_refs() {
        assert_eq!(
            compose_prompt("/return-to-main --shadow", &[]),
            "/return-to-main --shadow"
        );
    }

    #[test]
    fn mcp_refs_trail_the_prompt_rather_than_head_it() {
        let refs = vec![
            McpConnectionRef {
                name: "coord".into(),
                url: None,
            },
            McpConnectionRef {
                name: "web".into(),
                url: Some("http://127.0.0.1:1/mcp".into()),
            },
        ];
        let p = compose_prompt("do the thing", &refs);
        assert!(p.starts_with("do the thing\n\n---\n\n## Requested MCP connections"));
        assert!(p.contains("- **coord** (use the runner's configured URL)"));
        assert!(p.contains("- **web** (override URL: http://127.0.0.1:1/mcp)"));
    }

    #[test]
    fn args_are_print_mode_bounded_and_pinned() {
        let args = claude_args("sid-1", None, &[], 200, &Default::default()).unwrap();
        assert_eq!(
            args,
            vec![
                "-p",
                "--dangerously-skip-permissions",
                "--session-id",
                "sid-1",
                "--max-turns",
                "200"
            ]
        );
    }

    #[test]
    fn args_carry_model_and_one_token_per_allowed_tool() {
        let tools = vec!["Bash".to_string(), " Read ".to_string(), "".to_string()];
        let args =
            claude_args("sid", Some("claude-opus-5"), &tools, 5, &Default::default()).unwrap();
        assert_eq!(
            args,
            vec![
                "-p",
                "--dangerously-skip-permissions",
                "--session-id",
                "sid",
                "--max-turns",
                "5",
                "--model",
                "claude-opus-5",
                "--allowedTools",
                "Bash",
                "Read"
            ]
        );
    }

    /// Review M1: under the allow-list posture the task's tools are
    /// INTERSECTED with the operator's list — a task can narrow, never widen.
    #[test]
    fn allow_list_posture_intersects_task_and_operator_tools() {
        use crate::session::launch_spec::SessionPermissionSetting;
        let op = SessionPermissionSetting::AllowList {
            tools: vec!["Read".to_string(), "Grep".to_string()],
        };
        let task = vec!["Bash(git status)".to_string(), "Read".to_string()];
        let args = claude_args("sid", None, &task, 3, &op).expect("non-empty intersection");
        assert_eq!(
            args,
            vec![
                "-p",
                "--permission-mode",
                "dontAsk",
                "--session-id",
                "sid",
                "--max-turns",
                "3",
                "--allowedTools",
                "Read"
            ]
        );
        assert!(!args
            .iter()
            .any(|a| a.contains("dangerously") || a.contains("Bash")));

        // No task tools: the operator's list applies.
        let args = claude_args("sid", None, &[], 3, &op).unwrap();
        assert_eq!(
            args[args.len() - 3..].to_vec(),
            vec!["--allowedTools", "Read", "Grep"]
        );
    }

    /// Review M1: a task whose tools share nothing with the operator's list is
    /// refused rather than run with the task's (wider) list or with none.
    #[test]
    fn allow_list_posture_refuses_an_empty_intersection() {
        use crate::session::launch_spec::SessionPermissionSetting;
        let op = SessionPermissionSetting::AllowList {
            tools: vec!["Read".to_string()],
        };
        let err = claude_args("sid", None, &["Bash".to_string()], 3, &op).unwrap_err();
        assert!(err.contains("allow-list"), "{err}");
    }

    #[test]
    fn exit_zero_is_the_only_success() {
        let t = Duration::from_secs(60);
        assert!(classify_exit(Ok(Some(0)), false, t, None, None).success);
        let non_zero = classify_exit(Ok(Some(3)), false, t, None, None);
        assert!(!non_zero.success);
        assert_eq!(non_zero.exit_code, Some(3));
        assert!(non_zero.error.as_deref().unwrap().contains("code 3"));
        let signalled = classify_exit(Ok(None), false, t, None, None);
        assert!(!signalled.success);
        assert!(signalled.error.as_deref().unwrap().contains("signal"));
        let failed = classify_exit(Err("boom".into()), false, t, None, None);
        assert!(failed.error.as_deref().unwrap().contains("boom"));
    }

    /// Plan `2026-11-13-devops-scheduled-remote-agent-relaunches-into-an-exhausted-account`
    /// test (a): each limit shape in the child's own log tail is
    /// `rate_limited`, naming the account the child ran under and the reset.
    #[test]
    fn a_limit_banner_in_the_log_tail_is_rate_limited_with_account_and_reset() {
        let t = Duration::from_secs(600);
        let cases = [
            (
                // Time-only resets: `classify_exit` reads the real clock, and a
                // dated banner goes stale (UNKNOWN) a month after it was written.
                "You've hit your weekly limit \u{b7} resets 10pm (Europe/Berlin)",
                "hit your weekly limit",
            ),
            (
                "You've hit your 5-hour limit \u{b7} resets 3am (UTC)",
                "hit your 5-hour limit",
            ),
            (
                "You've hit your org's monthly spend limit \u{b7} resets 12am (UTC)",
                "spend limit",
            ),
        ];
        for (banner, pattern) in cases {
            let tail = format!("[stderr] starting\n{banner}\n");
            let out = classify_exit(
                Ok(Some(1)),
                false,
                t,
                Some(&tail),
                Some("/home/u/.claude-paktis"),
            );
            assert!(!out.success);
            assert_eq!(out.exit_code, Some(1));
            let rl = out.rate_limited.as_ref().expect(banner);
            assert_eq!(rl.account.as_deref(), Some("/home/u/.claude-paktis"));
            assert_eq!(rl.hit.pattern, pattern);
            let reset = rl.hit.banner_reset.expect("the banner's reset parses");
            let err = out.error.as_deref().unwrap();
            assert!(
                err.starts_with(
                    "scheduled session hit the usage limit of /home/u/.claude-paktis (resets "
                ),
                "{err}"
            );
            assert!(err.contains(&crate::ai_provider::limit_hit::render_reset(Some(reset))));
        }

        // A banner with no reset renders UNKNOWN, never a guess.
        let out = classify_exit(
            Ok(Some(1)),
            false,
            t,
            Some("Claude usage limit reached"),
            None,
        );
        assert_eq!(
            out.error.as_deref(),
            Some("scheduled session hit the usage limit of <ambient account> (resets UNKNOWN)")
        );
    }

    /// Test (b): a plain exit 1 with no limit text keeps the old message.
    #[test]
    fn a_plain_exit_one_keeps_the_unchanged_message() {
        let out = classify_exit(
            Ok(Some(1)),
            false,
            Duration::from_secs(600),
            Some("error[E0425]: cannot find value\nexiting\n"),
            Some("/home/u/.claude-paktis"),
        );
        assert_eq!(out.rate_limited, None);
        assert_eq!(
            out.error.as_deref(),
            Some("scheduled session exited with code 1")
        );
        // Exit 0 is never limited, whatever the transcript quoted.
        let ok = classify_exit(
            Ok(Some(0)),
            false,
            Duration::from_secs(600),
            Some("You've hit your weekly limit"),
            Some("/d"),
        );
        assert!(ok.success && ok.rate_limited.is_none());
    }

    /// Test (d) / A8: the account a limit hit cools is the one the child's
    /// OWN `SpawnPreconditions` resolved, even while the shared resolved dir
    /// names another account (a sibling spawn's draw).
    #[test]
    fn the_limited_account_is_the_spawns_own_not_the_global() {
        use crate::claude_session::spawn_preconditions::SpawnPreconditions;
        let _pin = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(None);
        let _restore = crate::ai_provider::ResolvedConfigDirRestore::capture();
        crate::ai_provider::set_resolved_config_dir(Some("/h/.claude-sibling-draw".to_string()));

        // A plain (non-tokio) test: the credential ladder records NotRun
        // instead of making network calls.
        let cwd = std::env::temp_dir();
        let pre = SpawnPreconditions::evaluate(
            cwd.to_str().unwrap(),
            Some("paktis"),
            Some("/h/.claude-paktis"),
            "test",
        );
        assert_eq!(
            crate::ai_provider::get_resolved_config_dir().as_deref(),
            Some("/h/.claude-sibling-draw")
        );
        assert_eq!(
            limited_account_dir(&pre).as_deref(),
            Some("/h/.claude-paktis")
        );

        // And that dir is what `classify_exit` carries on the outcome.
        let out = classify_exit(
            Ok(Some(1)),
            false,
            Duration::from_secs(600),
            Some("You've hit your weekly limit"),
            limited_account_dir(&pre).as_deref(),
        );
        assert_eq!(
            out.rate_limited.unwrap().account.as_deref(),
            Some("/h/.claude-paktis")
        );
    }

    #[tokio::test]
    async fn the_log_tail_is_only_the_end_of_this_attempts_file() {
        let dir = std::env::temp_dir().join(format!("qontinui-tail-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("exec.log");
        let mut body = "x".repeat(20_000);
        body.push_str("\nYou've hit your weekly limit\n");
        std::fs::write(&p, &body).unwrap();
        let tail = read_log_tail(&p, 64).await.unwrap();
        assert_eq!(tail.len(), 64);
        assert!(tail.ends_with("You've hit your weekly limit\n"));
        assert!(read_log_tail(&dir.join("missing.log"), 64).await.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeout_wins_over_whatever_the_status_says() {
        let out = classify_exit(Ok(Some(0)), true, Duration::from_secs(3600), None, None);
        assert!(!out.success);
        assert!(out.timed_out);
        assert!(out
            .error
            .as_deref()
            .unwrap()
            .contains("timeout_seconds=3600"));
    }

    #[test]
    fn a_configured_directory_that_is_missing_is_a_launch_failure() {
        let missing =
            std::env::temp_dir().join(format!("qontinui-no-such-{}", uuid::Uuid::new_v4()));
        let err = resolve_workdir(Some(missing.to_str().unwrap())).unwrap_err();
        assert!(err.contains("is not a directory"));
    }

    #[test]
    fn a_configured_directory_that_exists_is_used_verbatim() {
        let dir = std::env::temp_dir();
        assert_eq!(resolve_workdir(Some(dir.to_str().unwrap())).unwrap(), dir);
    }

    #[test]
    fn no_directory_and_no_workspace_root_runs_in_the_runners_own_folder() {
        let home = tempfile::tempdir().unwrap();
        // Blank is the form's "not set", so it takes the same arm as absent.
        for configured in [None, Some("  ")] {
            let (dir, source) =
                resolve_workdir_from(configured, || None, || Some(home.path().to_path_buf()))
                    .unwrap();
            assert_eq!(dir, home.path().join("scheduled-tasks"));
            assert_eq!(source, WorkdirSource::RunnerOwned);
            assert!(
                dir.is_dir(),
                "the folder must exist before a child runs in it"
            );
        }
    }

    #[test]
    fn a_workspace_root_wins_over_the_runners_own_folder() {
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (dir, source) = resolve_workdir_from(
            None,
            || Some(root.path().to_path_buf()),
            || Some(home.path().to_path_buf()),
        )
        .unwrap();
        assert_eq!(dir, root.path());
        assert_eq!(source, WorkdirSource::WorkspaceRoot);
        assert!(!home.path().join("scheduled-tasks").exists());
    }

    #[test]
    fn no_home_or_an_uncreatable_folder_names_both_settings() {
        let home = tempfile::tempdir().unwrap();
        // A file where the home directory should be: nothing can be created in it.
        let blocked = home.path().join("not-a-directory");
        std::fs::write(&blocked, b"x").unwrap();
        for qontinui_dir in [None, Some(blocked)] {
            let err = resolve_workdir_from(None, || None, || qontinui_dir).unwrap_err();
            assert!(err.contains("Workspace root"), "{err}");
            assert!(err.contains("Set the task's working directory"), "{err}");
        }
    }

    /// The public entry point hands its core the real sources, and the process
    /// cwd is not one of them. Pinned on the source: a test process always has a
    /// workspace root, so the fallback is unreachable through `resolve_workdir`.
    #[test]
    fn the_process_cwd_is_not_a_source() {
        let src = include_str!("scheduler_remote_agent.rs").replace("\r\n", "\n");
        let (_, body) = src
            .split_once("pub(crate) fn resolve_workdir(")
            .expect("resolve_workdir");
        let (body, _) = body
            .split_once("/// The prompt the child receives")
            .expect("end");
        assert!(!body.contains("current_dir("));
        let (wiring, _) = body.split_once("fn resolve_workdir_from(").expect("core");
        assert!(wiring.contains("crate::workspace_paths::workspace_root,"));
        assert!(wiring.contains("qontinui_runner_lib::ambient::qontinui_dir,"));
    }
}
