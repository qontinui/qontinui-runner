//! What a headless start goes through, with a stand-in `systemd-run`.
//!
//! The stand-in records its own argv and unit and execs the program, as the real
//! one does; the cgroup it cannot enter is answered from the unit it recorded.
//! `a_live_headless_start_is_in_its_own_scope` is the one test that uses the
//! real one; it is ignored because a CI host has no user manager.

use super::*;
use std::cell::RefCell;

thread_local! {
    /// The route [`super::route`] answers on this test thread. None: direct.
    pub(super) static ROUTE: RefCell<Option<Route>> = const { RefCell::new(None) };
}

/// Holds a route for the current test thread.
struct RouteGuard;

impl RouteGuard {
    fn set(route: Route) -> Self {
        ROUTE.with(|r| *r.borrow_mut() = Some(route));
        RouteGuard
    }
}

impl Drop for RouteGuard {
    fn drop(&mut self) {
        ROUTE.with(|r| *r.borrow_mut() = None);
    }
}

fn facts() -> HostFacts {
    HostFacts {
        windows: false,
        linux: true,
        in_unit_cgroup: true,
        scope_tooling: true,
    }
}

const MGR: &str = "/user.slice/user-1000.slice/user@1000.service";

#[test]
fn a_runner_outside_a_user_managers_unit_has_no_route() {
    let run = || Some(PathBuf::from("/usr/bin/systemd-run"));
    let own = format!("0::{MGR}/app.slice/qontinui-runner.service\n");
    let route = route_for(&facts(), &own, run()).expect("a route");
    assert_eq!(route.runner_unit, "qontinui-runner.service");

    // A sub-cgroup of the unit still names the unit, a desktop scope counts.
    for (path, unit) in [
        (format!("{MGR}/app.slice/r.service/init"), "r.service"),
        (format!("{MGR}/app.slice/app-x-1.scope"), "app-x-1.scope"),
    ] {
        let got = user_manager_unit(&format!("0::{path}\n"));
        assert_eq!(got.as_deref(), Some(unit), "{path}");
    }
    // The user manager cannot bind a scope to a system unit, and a scope that is
    // bound to nothing would outlive the runner.
    let system = "0::/system.slice/qontinui-runner.service\n";
    assert!(route_for(&facts(), system, run()).is_err());
    assert_eq!(user_manager_unit(&format!("0::{MGR}\n")), None);

    let no_manager = HostFacts {
        scope_tooling: false,
        ..facts()
    };
    assert!(route_for(&no_manager, &own, run()).is_err());
    assert!(route_for(&facts(), &own, None).is_err());
}

#[test]
fn a_start_is_judged_by_its_scope_and_its_name() {
    let run = Path::new("/usr/bin/systemd-run");
    let cg = format!("0::{MGR}/app.slice/u.scope\n");
    let gone = format!("0::{MGR}/app.slice/u.scope (deleted)\n");
    let runners = format!("0::{MGR}/app.slice/qontinui-runner.service\n");
    let see = |stat: Option<&str>, cg: &str| judge(stat, Some(cg), "u", run);

    assert_eq!(see(Some("7 (claude) S 1 1"), &cg), Seen::Launched);
    // On cgroup v1 a zombie is listed under no unit any more.
    assert_eq!(
        see(Some("7 (claude) Z 1 1"), "1:name=systemd:/\n"),
        Seen::Launched
    );
    // It ended at once. Reading this as Ended would start it a second time.
    assert_eq!(see(Some("7 (claude) Z 1 1"), &gone), Seen::Launched);
    assert_eq!(see(Some("7 (systemd-run) S 1 1"), &runners), Seen::Pending);
    assert_eq!(see(Some("7 (systemd-run) S 1 1"), &cg), Seen::Pending);
    assert_eq!(see(Some("7 (systemd-run) Z 1 1"), &runners), Seen::Ended);
    // Before the exec of systemd-run the child carries the runner's thread name,
    // which is not the program's.
    assert_eq!(see(Some("7 (app-rt) R 1 1"), &runners), Seen::Pending);
    assert_eq!(see(Some("7 (a) b) S 1 1"), &cg), Seen::Launched);
    // Unreadable is unknown, never "it did not run".
    assert_eq!(see(None, &cg), Seen::Pending);
    assert_eq!(
        judge(Some("7 (claude) S 1 1"), None, "u", run),
        Seen::Pending
    );
}

#[test]
fn the_scope_is_bound_to_the_runner_and_does_not_describe_itself_by_the_prompt() {
    let route = Route {
        systemd_run: "/usr/bin/systemd-run".into(),
        runner_unit: r"app-x\x2dy-1.scope".into(),
        cgroup_of: Arc::new(|_| None),
        deadline: SCOPE_DEADLINE,
    };
    let mut cmd = Command::new("/opt/claude");
    cmd.args(["-p", "a prompt"])
        .env("ACCOUNT_DIR", "value-of-the-environment")
        .env_remove("CLAUDECODE")
        .current_dir("/some/tree");
    let twin = scoped_twin(&cmd, &route, "qontinui-headless-1");
    let args: Vec<&str> = twin.get_args().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(twin.get_program(), "/usr/bin/systemd-run");
    assert_eq!(
        args,
        [
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--unit=qontinui-headless-1",
            "--description=qontinui headless session",
            r"--property=BindsTo=app-x\\x2dy-1.scope",
            r"--property=StopPropagatedFrom=app-x\\x2dy-1.scope",
            r"--property=Before=app-x\\x2dy-1.scope",
            "--property=TimeoutStopSec=30",
            "--",
            "/opt/claude",
            "-p",
            "a prompt",
        ]
    );
    assert_eq!(twin.get_current_dir(), Some(Path::new("/some/tree")));
    let envs: Vec<_> = twin.get_envs().collect();
    assert_eq!(envs, cmd.get_envs().collect::<Vec<_>>());
    assert!(!args.iter().any(|a| a.contains("value-of-the-environment")));
}

#[test]
fn the_missing_scope_is_said_once() {
    let said = AtomicBool::new(false);
    assert!(first(&said));
    assert!(!first(&said));
    assert!(!first(&said));
}

/// Every production fn that starts a headless agent, and the one call that
/// scopes it. `ClaudeSession::spawn_body` and the inline runner need a Tauri
/// `AppHandle`, so their call is pinned here instead of driven.
#[test]
fn every_headless_session_start_goes_through_the_scope() {
    for (file, src, needle) in [
        (
            "agent_runtime.rs",
            include_str!("../agent_runtime.rs"),
            "claude_cli_spawn::spawn_tokio_with_retry(&mut cmd, Some(Path::new(workdir)), launch)",
        ),
        (
            "claude_session/session.rs",
            include_str!("../claude_session/session.rs"),
            "let mut child = match crate::headless_scope::spawn(&mut cmd, launch) {",
        ),
        (
            "claude_session/runner.rs",
            include_str!("../claude_session/runner.rs"),
            "let mut child = match crate::headless_scope::spawn(&mut cmd, launch) {",
        ),
        (
            "ai_provider/process.rs",
            include_str!("../ai_provider/process.rs"),
            "let child = crate::headless_scope::spawn(cmd, launch)?;",
        ),
        (
            "ai_provider/claude_cli.rs",
            include_str!("../ai_provider/claude_cli.rs"),
            "&|cmd| crate::headless_scope::spawn(cmd, launch),",
        ),
        (
            "commands/command_interpreter.rs",
            include_str!("../commands/command_interpreter.rs"),
            "claude_cli_spawn::spawn_tokio_with_retry(&mut cmd, None, launch)",
        ),
        (
            "orchestration_loop/fix_agent.rs",
            include_str!("../orchestration_loop/fix_agent.rs"),
            "claude_cli_spawn::spawn_tokio_with_retry(&mut cmd, None, launch)",
        ),
        (
            "ai_provider/pi_cli.rs",
            include_str!("../ai_provider/pi_cli.rs"),
            "let mut child = match crate::headless_scope::spawn(&mut cmd, launch) {",
        ),
        (
            "acp_session/client.rs",
            include_str!("../acp_session/client.rs"),
            "crate::headless_scope::spawn_tokio(&mut cmd, stdio)",
        ),
        (
            "mcp/shared.rs",
            include_str!("../mcp/shared.rs"),
            "crate::headless_scope::spawn(&mut cmd, launch)",
        ),
    ] {
        let src = crate::window_thread::faulted(file, src);
        let code: Vec<&str> = src
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with("//"))
            .collect();
        assert!(
            code.join(" ").contains(needle),
            "{file} no longer starts its headless session through headless_scope ({needle})"
        );
    }
}

#[cfg(unix)]
mod started {
    use super::*;
    use std::io::Write;

    /// Write an executable script from another process: a file this process held
    /// open for writing could fail a sibling test thread's exec with ETXTBSY.
    fn script(path: &Path, body: &str) {
        let ok = Command::new("sh")
            .args(["-c", r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#, "sh"])
            .arg(body)
            .arg(path)
            .status()
            .unwrap();
        assert!(ok.success());
    }

    struct Fake {
        dir: tempfile::TempDir,
    }

    /// Records its argv and its unit, then execs what follows `--`.
    const WORKING: &str = "#!/bin/sh\nd=${0%/*}\nprintf '%s\\n' \"$@\" > \"$d/argv\"\n\
        while [ \"$1\" != -- ]; do case $1 in --unit=*) printf %s \"${1#*=}\" > \"$d/unit\";; esac; \
        shift; done\nshift\nexec \"$@\"\n";

    impl Fake {
        /// A stand-in `systemd-run`, and a `claude` that counts its runs, says
        /// what it was given and exits 7.
        fn new(systemd_run: &str) -> Self {
            let b = Fake {
                dir: tempfile::tempdir().unwrap(),
            };
            script(&b.path("systemd-run"), systemd_run);
            script(
                &b.path("claude"),
                "#!/bin/sh\necho run >> \"${0%/*}/runs\"\nread -r line\n\
                 echo \"args=$* env=$SCOPE_TEST in=$line pid=$$\"\nexit 7\n",
            );
            b
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn lines(&self, name: &str) -> Vec<String> {
            std::fs::read_to_string(self.path(name))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn route(&self, deadline: Duration) -> RouteGuard {
            let unit = self.path("unit");
            RouteGuard::set(Route {
                systemd_run: self.path("systemd-run"),
                runner_unit: "r.service".into(),
                cgroup_of: Arc::new(move |_| {
                    let unit = std::fs::read_to_string(&unit).ok()?;
                    Some(format!("0::{MGR}/app.slice/{unit}.scope\n"))
                }),
                deadline,
            })
        }

        fn command(&self) -> Command {
            let mut cmd = Command::new(self.path("claude"));
            cmd.args(["-p", "two words"]).env("SCOPE_TEST", "kept");
            cmd
        }

        /// The child was started behind the stand-in, once, with the program's
        /// own argv after the `--`.
        fn assert_scoped(&self) {
            let argv = self.lines("argv");
            let claude = self.path("claude").display().to_string();
            let tail: Vec<&str> = argv
                .iter()
                .skip_while(|a| *a != "--")
                .map(String::as_str)
                .collect();
            assert_eq!(tail, ["--", claude.as_str(), "-p", "two words"], "{argv:?}");
            assert!(
                argv.iter()
                    .any(|a| a.starts_with("--unit=qontinui-headless-")),
                "{argv:?}"
            );
            assert_eq!(self.lines("runs").len(), 1);
        }
    }

    const LONG: Duration = Duration::from_secs(60);

    /// Run `cmd` to its end through [`spawn`], as the one-shots do.
    fn output(cmd: Command) -> std::process::Output {
        use crate::process_helpers::{run_with_timeout_input_spawned_by, TimedOutput};
        let launch = Launch {
            own_process_group: true,
            ..Launch::PIPED
        };
        let start = |cmd: &mut Command| spawn(cmd, launch);
        match run_with_timeout_input_spawned_by(cmd, LONG, Vec::new(), &start)
            .unwrap()
            .outcome
        {
            TimedOutput::Completed(out) => out,
            TimedOutput::TimedOut { .. } => panic!("did not end"),
        }
    }

    /// The Gate of Phase 9. Fault: a direct child, as before (`scoped` false in
    /// `spawn_tokio_with_retry`, or a bare `cmd.spawn()`).
    #[tokio::test]
    async fn a_headless_claude_starts_through_the_scope_command() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let b = Fake::new(WORKING);
        let _route = b.route(LONG);
        let mut cmd = tokio::process::Command::from(b.command());
        let launch = Launch {
            own_process_group: true,
            ..Launch::PIPED
        };
        let mut child =
            crate::claude_cli_spawn::spawn_tokio_with_retry(&mut cmd, Some(b.dir.path()), launch)
                .await
                .expect("started");
        let pid = child.id().expect("a live child");
        // SAFETY: getpgid only reads the group of the unreaped child.
        assert_eq!(unsafe { libc::getpgid(pid as i32) }, pid as i32);
        let mut stdin = child.stdin.take().expect("stdin piped");
        stdin.write_all(b"the prompt\n").await.unwrap();
        drop(stdin);
        let mut out = String::new();
        let mut stdout = child.stdout.take().expect("stdout piped");
        stdout.read_to_string(&mut out).await.unwrap();
        // The pid, the exit code, the pipes and the environment are claude's.
        assert_eq!(
            out.trim(),
            format!("args=-p two words env=kept in=the prompt pid={pid}")
        );
        assert_eq!(child.wait().await.unwrap().code(), Some(7));
        b.assert_scoped();
    }

    /// The blocking twin, which the stream-json session, the inline runner and
    /// the one-shots use. Fault: `cmd.spawn()` in `spawn`.
    #[test]
    fn a_blocking_headless_start_goes_through_the_scope_command() {
        let b = Fake::new(WORKING);
        let _route = b.route(LONG);
        let mut child = spawn(&mut b.command(), Launch::PIPED).unwrap();
        let pid = child.id();
        child.stdin.take().unwrap().write_all(b"x\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("args=-p two words env=kept in=x pid={pid}")
        );
        assert_eq!(out.status.code(), Some(7));
        b.assert_scoped();
    }

    /// `output` gives an empty stdin, so the stub reads an empty line and is done long
    /// before the next look. Fault: reading a program that has already ended as
    /// one that never ran, which starts it a second time.
    #[test]
    fn a_program_that_ends_at_once_is_not_run_twice() {
        let b = Fake::new(WORKING);
        let _route = b.route(LONG);
        let out = output(b.command());
        assert_eq!(out.status.code(), Some(7));
        b.assert_scoped();
    }

    /// Fault: handing back the failed or hung `systemd-run` as the session.
    #[tokio::test]
    async fn a_scope_that_cannot_be_made_starts_the_program_directly_once() {
        let refuses = "#!/bin/sh\necho 'Failed to start transient scope unit' >&2\nexit 1\n";
        let hangs = "#!/bin/sh\nexec 2>&-\nwhile :; do sleep 0.05; done\n";
        for (fake, deadline) in [(refuses, LONG), (hangs, Duration::from_millis(300))] {
            let b = Fake::new(fake);
            let _route = b.route(deadline);
            let out = output(b.command());
            assert_eq!(out.status.code(), Some(7), "{fake}");
            assert_eq!(b.lines("runs").len(), 1, "{fake}");

            let mut cmd = tokio::process::Command::from(b.command());
            let launch = Launch {
                stdin: Stream::Null,
                ..Launch::PIPED
            };
            let child = crate::claude_cli_spawn::spawn_tokio_with_retry(&mut cmd, None, launch)
                .await
                .expect("started directly");
            let out = child.wait_with_output().await.unwrap();
            assert_eq!(out.status.code(), Some(7), "{fake}");
            assert_eq!(b.lines("runs").len(), 2, "{fake}");
        }
    }

    /// A failed `systemd-run` leaves a process behind that holds its stderr. The
    /// start goes on without it. Fault: stderr read to its end, which holds the
    /// caller's thread for as long as that process lives.
    #[cfg(target_os = "linux")] // without /proc the start waits for the deadline
    #[tokio::test]
    async fn a_failed_launcher_whose_stderr_stays_open_holds_nobody_up() {
        let b = Fake::new("#!/bin/sh\nsleep 30 &\necho refused >&2\nexit 1\n");
        let _route = b.route(LONG);
        let most = Duration::from_secs(20);

        let since = Instant::now();
        let out = output(b.command());
        assert!(since.elapsed() < most, "the blocking start waited");
        assert_eq!(out.status.code(), Some(7));

        let mut cmd = tokio::process::Command::from(b.command());
        let launch = Launch {
            stdin: Stream::Null,
            ..Launch::PIPED
        };
        let since = Instant::now();
        let child = spawn_tokio(&mut cmd, launch).await.unwrap();
        assert!(since.elapsed() < most, "the async start waited");
        let out = child.wait_with_output().await.unwrap();
        assert_eq!(out.status.code(), Some(7));
    }

    /// The state letter of `/proc/<pid>/stat`, or `None` once it is reaped.
    #[cfg(target_os = "linux")]
    fn state_of(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?.1.trim_start().chars().next()
    }

    #[cfg(target_os = "linux")]
    impl Fake {
        /// A route whose looks all miss the exec until the child is dead: the
        /// program runs (the first look waits for that), the deadline passes, and
        /// only the look after the kill finds the scope.
        fn route_seen_after_the_kill(&self) -> RouteGuard {
            let (runs, unit) = (self.path("runs"), self.path("unit"));
            RouteGuard::set(Route {
                systemd_run: self.path("systemd-run"),
                runner_unit: "r.service".into(),
                cgroup_of: Arc::new(move |pid| {
                    let wait = |done: &dyn Fn() -> bool, most: Duration| {
                        let since = Instant::now();
                        while !done() && since.elapsed() < most {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        done()
                    };
                    wait(&|| runs.exists(), LONG);
                    if !wait(&|| state_of(pid) == Some('Z'), Duration::from_secs(1)) {
                        return None;
                    }
                    let unit = std::fs::read_to_string(&unit).ok()?;
                    Some(format!("0::{MGR}/app.slice/{unit}.scope\n"))
                }),
                deadline: Duration::from_millis(300),
            })
        }
    }

    /// The program was execed between the last look and the kill. Fault: falling
    /// back to a direct start, which runs it a second time.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_program_caught_by_the_deadline_is_not_run_twice() {
        use std::os::unix::process::ExitStatusExt;
        let b = Fake::new(WORKING);
        let _route = b.route_seen_after_the_kill();
        // stdin stays open, so the program waits and only the kill ends it.
        let child = spawn(&mut b.command(), Launch::PIPED).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGKILL));
        b.assert_scoped();

        let b = Fake::new(WORKING);
        let _route = b.route_seen_after_the_kill();
        let mut cmd = tokio::process::Command::from(b.command());
        let child = crate::claude_cli_spawn::spawn_tokio_with_retry(&mut cmd, None, Launch::PIPED)
            .await
            .expect("the killed child, not an error");
        let out = child.wait_with_output().await.unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGKILL));
        b.assert_scoped();
    }

    /// The caller is cancelled while the scope is still being made. Fault: no
    /// kill in `Started`'s drop, which leaves a child that nobody owns.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_cancelled_start_leaves_no_child() {
        let hangs = "#!/bin/sh\nexec 2>&-\nwhile :; do sleep 0.05; done\n";
        let b = Fake::new(hangs);
        let _route = b.route(LONG);
        let mut cmd = tokio::process::Command::from(b.command());
        let started = start_tokio(&mut cmd, Launch::PIPED, true).unwrap();
        let pid = started
            .child
            .as_ref()
            .and_then(|c| c.id())
            .expect("a child");
        let settling = tokio::time::timeout(Duration::from_millis(50), started.settle());
        assert!(settling.await.is_err(), "the scope is still being made");
        for _ in 0..3000 {
            if matches!(state_of(pid), None | Some('Z' | 'X')) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Not left behind by a failed run either.
        // SAFETY: `pid` is this test's own child, which it has not reaped.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        panic!("the child of a cancelled start still runs");
    }

    /// A missing CLI keeps its `ENOENT`, which the retry and the callers
    /// classify. Fault: asking `systemd-run` first, whose own exit would say it.
    #[test]
    fn a_missing_program_reports_the_direct_spawns_error() {
        let b = Fake::new(WORKING);
        let _route = b.route(LONG);
        std::fs::remove_file(b.path("claude")).unwrap();
        let err = spawn(&mut b.command(), Launch::PIPED).expect_err("no such program");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!b.path("argv").exists(), "systemd-run was asked");

        // A bare name is looked up on the child's PATH, not on the runner's.
        let mut bare = Command::new(OsStr::new("claude"));
        bare.env("PATH", b.dir.path());
        assert!(!program_is_launchable(&bare));
        script(&b.path("claude"), "#!/bin/sh\n");
        assert!(program_is_launchable(&bare));
        bare.env_remove("PATH");
        assert!(!program_is_launchable(&bare));
    }

    /// The real `systemd-run`. Run it by name on a Linux box whose tests run
    /// inside a unit of the user manager.
    #[test]
    #[ignore = "starts a transient scope in the user manager of this box"]
    fn a_live_headless_start_is_in_its_own_scope() {
        let _route = RouteGuard::set(probe_route().expect("this host can make a scope"));
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let mut child = spawn(&mut cmd, Launch::PIPED).unwrap();
        let cgroup = std::fs::read_to_string(format!("/proc/{}/cgroup", child.id())).unwrap();
        let name = std::fs::read_to_string(format!("/proc/{}/comm", child.id())).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(name.trim(), "sleep");
        let unit = cgroup.trim().rsplit('/').next().unwrap().to_string();
        assert!(
            unit.starts_with(HEADLESS_UNIT_PREFIX) && unit.ends_with(".scope"),
            "{cgroup}"
        );

        // One that is over before the first look still reads as launched.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo once; exit 3"]);
        let out = output(cmd);
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"once\n");
    }
}
