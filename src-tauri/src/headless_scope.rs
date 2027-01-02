//! Every headless agent start gets a systemd user scope of its own: the
//! `claude` sessions and one-shots, and the ACP and pi agents.
//!
//! Plan `2027-01-02-the-runner-keeps-its-window-and-its-clean-up-on-a-busy-machine`,
//! Phase 9. A pane's `claude` runs in a scope of its own, because its PTY holder
//! is started through `qontinui_pty_holder::spawn::scope_command`. A headless
//! `claude` had no holder and stayed a plain child in the runner's service
//! cgroup, so the kernel charged the session, and every test and hook it ran, to
//! the runner. Headless starts go through the same function here.
//!
//! # When a start is scoped
//!
//! Under the rule the panes use ([`decide_route`] for
//! [`RouteRequest::Auto`]): Linux, the runner inside a systemd unit's cgroup,
//! and a reachable user manager with `systemd-run` on `PATH`. One condition is
//! added: the runner's unit must belong to that user manager, or the scope could
//! not be tied to it (next section). Everywhere else the start is the direct
//! child it always was.
//!
//! # What stays the same for the caller
//!
//! * **The process.** In scope mode `systemd-run` moves ITSELF into the scope and
//!   then execs the program. The pid, the parent, the process group, the pipes
//!   and the exit status are the program's own, so stopping it by pid, killing
//!   its group and waiting for it work as before. [`spawn`] returns only once the
//!   exec has happened, so nobody records a pid whose image is still
//!   `systemd-run`.
//! * **The environment and argv.** `systemd-run` passes its environment through,
//!   so nothing from it goes onto a command line. Its default unit description
//!   WOULD copy the program's argv, which can be a whole prompt, into the journal;
//!   a fixed description replaces it.
//! * **The lifetime.** A stop, restart or crash of the runner's unit ends its
//!   whole cgroup, and so ended headless sessions. A session with its pipes cut
//!   has nobody left to report to, so that is kept: the scope is bound to the
//!   runner's unit by `BindsTo=` (the unit ends by itself) and
//!   `StopPropagatedFrom=` (it is stopped or RESTARTED — a restart passes too
//!   quickly for `BindsTo=` alone; measured on systemd 257).
//! * **One runner's sessions at a time.** Without an order the next runner starts
//!   while the last one's sessions are still ending, and two writers share a
//!   worktree. `Before=` makes a new start of the unit wait until the scope is
//!   gone, after a restart and after a crash alike (measured on systemd 257), and
//!   still lets the runner get its SIGTERM first. `After=` would stop the sessions
//!   before it. A session that ignores its SIGTERM is killed after
//!   `TimeoutStopSec=`, so the wait is bounded.
//! * **`OOMPolicy=` is not set here.** systemd before 253 refuses it on a scope,
//!   which would fail every start; the fleet's session memory guard sets it by a
//!   drop-in, where an unknown key is only ignored.
//!
//! # When the scope cannot be made
//!
//! The start falls back to the direct child, and the first time in the process's
//! life one `warn!` says why. The fallback never runs a program twice: it happens
//! only after `systemd-run` ended, or was killed, without having execed it. A
//! program that is not launchable right now also takes the direct way, because
//! the direct spawn reports the `ENOENT` / `EACCES` that
//! `claude_cli_spawn` retries on and the callers classify.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use qontinui_pty_holder::spawn::{
    decide_route, find_systemd_run, scope_command_with, HostFacts, ResolvedRoute, RouteRequest,
    HEADLESS_UNIT_PREFIX,
};
use tracing::{debug, warn};

use crate::process_helpers::{park_detached, wait_for_drain, PipeDrain, COMPLETED_DRAIN_GRACE};

/// How long `systemd-run` may take to make the scope and exec the program. Past
/// it the attempt is killed and the program started directly. Below the 30 s a
/// pane's holder gets, because here a direct start is a full substitute.
const SCOPE_DEADLINE: Duration = Duration::from_secs(10);

/// How long a session may take to end after its SIGTERM before it is killed. The
/// next start of the runner's unit waits for it (module docs).
const STOP_TIMEOUT: &str = "--property=TimeoutStopSec=30";

/// What the scope's unit description says instead of the program's argv.
const DESCRIPTION: &str = "--description=qontinui headless session";

/// One standard stream of a headless child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stream {
    Inherit,
    Null,
    Piped,
}

impl From<Stream> for Stdio {
    fn from(s: Stream) -> Stdio {
        match s {
            Stream::Inherit => Stdio::inherit(),
            Stream::Null => Stdio::null(),
            Stream::Piped => Stdio::piped(),
        }
    }
}

/// The parts of a start that a [`Command`] cannot be asked for, so that the
/// scoped command can be given the same ones. [`spawn`] and [`start_tokio`] set
/// them on the caller's command too: this value is what the child gets, whatever
/// the command said before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Launch {
    pub(crate) stdin: Stream,
    pub(crate) stdout: Stream,
    pub(crate) stderr: Stream,
    /// Make the child the leader of its own process group (Unix), as
    /// `ChildTreeGuard::arm` does.
    pub(crate) own_process_group: bool,
}

impl Launch {
    /// stdin, stdout and stderr all piped to the runner.
    pub(crate) const PIPED: Launch = Launch {
        stdin: Stream::Piped,
        stdout: Stream::Piped,
        stderr: Stream::Piped,
        own_process_group: false,
    };

    fn apply(self, cmd: &mut Command) {
        cmd.stdin(self.stdin)
            .stdout(self.stdout)
            .stderr(self.stderr);
        if self.own_process_group {
            crate::process_helpers::ChildTreeGuard::arm(cmd);
        }
    }

    fn apply_tokio(self, cmd: &mut tokio::process::Command) {
        cmd.stdin(self.stdin)
            .stdout(self.stdout)
            .stderr(self.stderr);
        if self.own_process_group {
            crate::process_helpers::ChildTreeGuard::arm_tokio(cmd);
        }
    }
}

type CgroupOf = Arc<dyn Fn(u32) -> Option<String> + Send + Sync>;

/// How to scope a start on this host.
#[derive(Clone)]
struct Route {
    systemd_run: PathBuf,
    /// The runner's own unit, which the scope must not outlive.
    runner_unit: String,
    /// `/proc/<pid>/cgroup` of a process. A test answers for processes no
    /// manager has moved.
    cgroup_of: CgroupOf,
    deadline: Duration,
}

/// The [`Route`] for a start made now, or `None` for a direct child.
#[cfg(not(test))]
fn route() -> Option<Route> {
    probe_route()
}

/// A unit test starts no scope on the box it runs on unless it asks for one
/// (`tests::with_route`): half of the crate's tests start a stub `claude`.
#[cfg(test)]
fn route() -> Option<Route> {
    tests::ROUTE.with(|r| r.borrow().clone())
}

#[cfg_attr(test, allow(dead_code))] // only the live, ignored test probes a host
fn probe_route() -> Option<Route> {
    let facts = HostFacts::probe();
    if !facts.linux || !facts.in_unit_cgroup {
        // Nothing to leave: no unit is charged for this child.
        return None;
    }
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    match route_for(&facts, &own, find_systemd_run()) {
        Ok(route) => Some(route),
        Err(why) => {
            note_unscoped(why);
            None
        }
    }
}

/// [`probe_route`] over given facts, for a runner inside some unit.
fn route_for(
    facts: &HostFacts,
    own_cgroup: &str,
    systemd_run: Option<PathBuf>,
) -> Result<Route, &'static str> {
    let scoped =
        decide_route(RouteRequest::Auto, facts).is_ok_and(|d| d.route == ResolvedRoute::Scope);
    let (true, Some(systemd_run)) = (scoped, systemd_run) else {
        return Err("no systemd-run on PATH, or no reachable user manager");
    };
    let runner_unit = user_manager_unit(own_cgroup)
        .ok_or("the runner's unit does not belong to the user manager")?;
    Ok(Route {
        systemd_run,
        runner_unit,
        cgroup_of: Arc::new(|pid| std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()),
        deadline: SCOPE_DEADLINE,
    })
}

/// The deepest unit on a `/proc/<pid>/cgroup` body's path, when a user manager
/// (`user@<uid>.service`) runs it: the unit that manager can bind a scope to.
/// `None` for a system unit, which the user manager does not know.
fn user_manager_unit(cgroup: &str) -> Option<String> {
    cgroup.lines().find_map(|line| {
        let path = line.splitn(3, ':').nth(2)?.trim();
        let below = path.split('/').skip_while(|c| {
            if crate::window_thread::fault("p9-08") {
                !c.ends_with(".slice")
            } else {
                !c.starts_with("user@")
            }
        });
        below
            .skip(1)
            .filter(|c| c.ends_with(".service") || c.ends_with(".scope"))
            .last()
            .map(str::to_string)
    })
}

/// A unit name for one start. `--collect` removes the unit when it ends, and no
/// two starts of one machine share a name.
fn unit_name() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "{HEADLESS_UNIT_PREFIX}{:x}-{nanos:x}-{:x}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// `cmd` as `route` starts it: the same program, arguments, environment changes
/// and directory, behind `systemd-run`. Stdio and process group are the caller's
/// to set ([`Launch::apply`]).
fn scoped_twin(cmd: &Command, route: &Route, unit: &str) -> Command {
    let args: Vec<OsString> = cmd.get_args().map(OsStr::to_os_string).collect();
    // systemd-run unquotes the value, so a literal backslash (an escaped unit
    // name, `app-x\x2dy.scope`) is doubled.
    let runner = route.runner_unit.replace('\\', r"\\");
    let options: [OsString; 5] = [
        DESCRIPTION.into(),
        format!("--property=BindsTo={runner}").into(),
        format!("--property=StopPropagatedFrom={runner}").into(),
        format!("--property=Before={runner}").into(),
        STOP_TIMEOUT.into(),
    ];
    let options: Vec<OsString> = options
        .into_iter()
        .filter(|option| {
            let option = option.to_string_lossy();
            let before = option.starts_with("--property=Before=");
            let stop = option == STOP_TIMEOUT;
            !(crate::window_thread::fault("p9-06")
                || (crate::window_thread::fault("p9-13") && before)
                || (crate::window_thread::fault("p9-14") && stop))
        })
        .collect();
    let mut twin = scope_command_with(
        &route.systemd_run,
        unit,
        &options,
        Path::new(cmd.get_program()),
        &args,
    );
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => twin.env(k, v),
            None => twin.env_remove(k),
        };
    }
    if let Some(dir) = cmd.get_current_dir() {
        twin.current_dir(dir);
    }
    twin
}

/// Whether an exec of `cmd`'s program would find a launchable file now. A bare
/// name is looked up on the `PATH` the child gets, as both `execvp` and
/// `systemd-run` look it up. A relative path is not judged here (`false`).
fn program_is_launchable(cmd: &Command) -> bool {
    let launchable = |p: &Path| crate::terminal::pane_io::probe_launchable(p).is_ok();
    let program = Path::new(cmd.get_program());
    if program.components().count() > 1 {
        if !program.is_absolute() {
            note_unscoped("its program is a relative path");
            return false;
        }
        return launchable(program);
    }
    let path = match cmd.get_envs().find(|(k, _)| *k == "PATH") {
        Some((_, set)) => set.map(OsStr::to_os_string),
        None => std::env::var_os("PATH"),
    };
    path.is_some_and(|path| std::env::split_paths(&path).any(|dir| launchable(&dir.join(program))))
}

/// What a just-started `systemd-run` has come to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// Still making the scope.
    Pending,
    /// The program is running, or has run, in its scope.
    Launched,
    /// It ended without ever having execed the program.
    Ended,
}

/// Judge a start from its `/proc/<pid>/stat` and `/proc/<pid>/cgroup` bodies.
///
/// Both stay readable for a zombie, and the caller has not reaped the child, so
/// a program that ended at once still reads `Launched` and is never run again.
/// A running child must have left the name `systemd-run` AND be in the scope. For
/// a zombie the name does: on cgroup v1 it is no longer listed in its scope, and a
/// `systemd-run` that could not be execed is the spawn's own error and never gets
/// here. What cannot be read is `Pending`, never `Ended`.
fn judge(stat: Option<&str>, cgroup: Option<&str>, unit: &str, systemd_run: &Path) -> Seen {
    let Some((name, state)) = stat.and_then(|s| {
        // The name is parenthesised and may itself contain `)`.
        let (head, rest) = s.rsplit_once(')')?;
        Some((head.split_once('(')?.1, rest.trim_start().chars().next()?))
    }) else {
        return Seen::Pending;
    };
    let scope = format!("{unit}.scope");
    let in_scope = cgroup.is_some_and(|c| {
        c.lines().any(|l| {
            l.trim_end()
                .trim_end_matches(" (deleted)")
                .split('/')
                .any(|seg| seg == scope)
        })
    });
    // The kernel keeps 15 bytes of the file name.
    let launcher: String = systemd_run
        .file_name()
        .map(|n| n.to_string_lossy().chars().take(15).collect())
        .unwrap_or_default();
    let over = matches!(state, 'Z' | 'X');
    let launched = if crate::window_thread::fault("p9-03") {
        in_scope && !over
    } else if crate::window_thread::fault("p9-15") {
        in_scope
    } else {
        in_scope || over
    };
    if name != launcher && launched {
        Seen::Launched
    } else if over {
        Seen::Ended
    } else {
        Seen::Pending
    }
}

/// A `systemd-run` whose exec of the program is still awaited.
struct Pending {
    pid: u32,
    unit: String,
    route: Route,
    since: Instant,
    poll: Duration,
}

impl Pending {
    fn new(pid: u32, unit: String, route: Route) -> Self {
        Self {
            pid,
            unit,
            route,
            since: Instant::now(),
            poll: Duration::from_millis(2),
        }
    }

    fn look(&self) -> Seen {
        judge(
            std::fs::read_to_string(format!("/proc/{}/stat", self.pid))
                .ok()
                .as_deref(),
            (self.route.cgroup_of)(self.pid).as_deref(),
            &self.unit,
            &self.route.systemd_run,
        )
    }

    /// The last look at a `systemd-run` that was killed at the deadline and not
    /// reaped. `true`: the exec had happened after all, between the look before
    /// and the kill. The program may have done something, so it must not be
    /// started a second time; the caller gets the killed child. A process with
    /// the kill pending runs no further instruction, so a look that still sees
    /// `systemd-run` is final.
    fn ran_before_the_kill(&self) -> bool {
        !crate::window_thread::fault("p9-11") && self.look() == Seen::Launched
    }

    /// How long to sleep before the next look, or `None` past the deadline.
    fn next_pause(&mut self) -> Option<Duration> {
        if self.since.elapsed() >= self.route.deadline {
            return None;
        }
        let pause = self.poll;
        self.poll = (self.poll * 2).min(Duration::from_millis(50));
        Some(pause)
    }
}

/// Start `cmd` in its own scope, or directly where that is not possible.
/// Blocking, for at most [`SCOPE_DEADLINE`] beyond the spawn itself.
pub(crate) fn spawn(cmd: &mut Command, launch: Launch) -> io::Result<Child> {
    launch.apply(cmd);
    let scoped = if crate::window_thread::fault("p9-02") {
        None
    } else {
        spawn_scoped(cmd, launch)
    };
    if let Some(child) = scoped {
        return Ok(child);
    }
    cmd.spawn()
}

fn spawn_scoped(cmd: &Command, launch: Launch) -> Option<Child> {
    let route = route()?;
    if !program_is_launchable(cmd) && !crate::window_thread::fault("p9-05") {
        return None;
    }
    let unit = unit_name();
    let mut twin = scoped_twin(cmd, &route, &unit);
    launch.apply(&mut twin);
    let mut child = match twin.spawn() {
        Ok(child) => child,
        Err(e) => {
            not_spawned(&e);
            return None;
        }
    };
    let mut pending = Pending::new(child.id(), unit, route);
    loop {
        match pending.look() {
            Seen::Launched => return Some(child),
            Seen::Ended => {
                note_unscoped(&ended(&last_words(&mut child)));
                if crate::window_thread::fault("p9-04") {
                    return Some(child);
                }
                let_go(child);
                return None;
            }
            Seen::Pending => match pending.next_pause() {
                Some(pause) => std::thread::sleep(pause),
                None => {
                    let _ = child.kill();
                    if pending.ran_before_the_kill() {
                        return Some(child);
                    }
                    let_go(child);
                    note_unscoped(&timed_out(pending.route.deadline));
                    return None;
                }
            },
        }
    }
}

/// How much of a failed `systemd-run`'s stderr is logged.
const SAID_BYTES: usize = 1024;

/// What an ended `systemd-run` left on stderr. Not read to the end at any price: a
/// process it started may still hold the pipe.
fn last_words(child: &mut Child) -> String {
    let (out, err) = PipeDrain::for_child(child, SAID_BYTES);
    let times = if crate::window_thread::fault("p9-20") {
        300
    } else {
        1
    };
    wait_for_drain(&out, &err, COMPLETED_DRAIN_GRACE * times);
    String::from_utf8_lossy(&err.snapshot()).into_owned()
}

/// Reap a `systemd-run` that has ended or was killed, without waiting for it: one
/// that the kill has not ended yet is reaped by a later sweep.
fn let_go(mut child: Child) {
    if matches!(child.try_wait(), Ok(None)) {
        park_detached(child);
    }
}

/// A started `tokio` child that may still be a `systemd-run` on its way to the
/// program. Only [`Started::settle`] hands the child out. Dropped before that, it
/// kills the child: a start whose caller was cancelled would otherwise leave a
/// session that nobody owns. (tokio reaps it.)
pub(crate) struct Started {
    /// `None` once handed out or reaped.
    child: Option<tokio::process::Child>,
    pending: Option<Pending>,
}

impl Drop for Started {
    fn drop(&mut self) {
        if let Some(child) = self
            .child
            .as_mut()
            .filter(|_| !crate::window_thread::fault("p9-12"))
        {
            let _ = child.start_kill();
        }
    }
}

/// The `tokio` twin of [`spawn`], in two steps because the caller's retry loop
/// takes a synchronous attempt: this one spawns, [`Started::settle`] waits for
/// the exec. `scoped: false` is the direct start, for the attempt after a scope
/// that could not be made.
pub(crate) fn start_tokio(
    cmd: &mut tokio::process::Command,
    launch: Launch,
    scoped: bool,
) -> io::Result<Started> {
    launch.apply_tokio(cmd);
    if let Some(started) = scoped.then(|| start_scoped_tokio(cmd, launch)).flatten() {
        return Ok(started);
    }
    Ok(Started {
        child: Some(cmd.spawn()?),
        pending: None,
    })
}

/// [`start_tokio`] and [`Started::settle`] in one, for a caller without a retry
/// loop.
pub(crate) async fn spawn_tokio(
    cmd: &mut tokio::process::Command,
    launch: Launch,
) -> io::Result<tokio::process::Child> {
    match start_tokio(cmd, launch, true)?.settle().await {
        Some(child) => Ok(child),
        None => cmd.spawn(),
    }
}

fn start_scoped_tokio(cmd: &tokio::process::Command, launch: Launch) -> Option<Started> {
    let route = route()?;
    if !program_is_launchable(cmd.as_std()) {
        return None;
    }
    let unit = unit_name();
    let mut twin = tokio::process::Command::from(scoped_twin(cmd.as_std(), &route, &unit));
    launch.apply_tokio(&mut twin);
    twin.kill_on_drop(cmd.get_kill_on_drop());
    let child = match twin.spawn() {
        Ok(child) => child,
        Err(e) => {
            not_spawned(&e);
            return None;
        }
    };
    let Some(pid) = child.id() else {
        note_unscoped("the started systemd-run has no pid");
        return None;
    };
    Some(Started {
        child: Some(child),
        pending: Some(Pending::new(pid, unit, route)),
    })
}

impl Started {
    /// The child once it is the program itself, or `None` when its scope could
    /// not be made: then the program never ran, and the caller starts it
    /// directly.
    pub(crate) async fn settle(mut self) -> Option<tokio::process::Child> {
        let Some(mut pending) = self.pending.take() else {
            return self.child.take();
        };
        loop {
            match pending.look() {
                Seen::Launched => return self.child.take(),
                Seen::Ended => {
                    use tokio::io::AsyncReadExt;
                    let mut said = Vec::new();
                    if let Some(err) = self.child.as_mut()?.stderr.take() {
                        // As in `last_words`.
                        let mut err = err.take(SAID_BYTES as u64);
                        let read = err.read_to_end(&mut said);
                        if crate::window_thread::fault("p9-21") {
                            let _ = read.await;
                        } else {
                            let _ = tokio::time::timeout(COMPLETED_DRAIN_GRACE, read).await;
                        }
                    }
                    note_unscoped(&ended(&String::from_utf8_lossy(&said)));
                    return None; // the drop reaps it
                }
                Seen::Pending => match pending.next_pause() {
                    Some(pause) => tokio::time::sleep(pause).await,
                    None => {
                        let child = self.child.as_mut()?;
                        let _ = child.start_kill();
                        if pending.ran_before_the_kill() {
                            return self.child.take();
                        }
                        note_unscoped(&timed_out(pending.route.deadline));
                        return None; // the drop reaps it
                    }
                },
            }
        }
    }
}

/// The direct start that follows meets the same error (no such directory, no
/// descriptors) and reports it to the caller, unless it is `systemd-run`'s own.
fn not_spawned(e: &io::Error) {
    note_unscoped(&format!("systemd-run could not be started: {e}"));
}

fn ended(said: &str) -> String {
    format!(
        "systemd-run ended without starting the program: {}",
        said.trim()
    )
}

fn timed_out(deadline: Duration) -> String {
    format!(
        "systemd-run made no scope within {}s",
        deadline.as_secs_f64()
    )
}

/// Say once per process that headless sessions run in the runner's own group.
fn note_unscoped(why: &str) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if first(&SAID) {
        warn!(
            "headless_scope: a headless session gets no systemd scope of its own ({why}); it is \
             started as a direct child and counts to the runner's own group. Said once per process"
        );
    } else {
        debug!("headless_scope: started as a direct child ({why})");
    }
}

/// True for the first caller only.
fn first(said: &AtomicBool) -> bool {
    !said.swap(!crate::window_thread::fault("p9-07"), Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) mod tests;
