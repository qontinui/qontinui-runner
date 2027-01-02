//! Helper functions for spawning child processes on Windows without console windows.
//!
//! On Windows, spawning any console program (cmd, powershell, python, node, npx,
//! git, cargo, etc.) from a GUI app creates a visible console window. These helpers
//! set `CREATE_NO_WINDOW` to suppress that. On non-Windows platforms they are
//! transparent passthroughs.

/// Create a `std::process::Command` with `CREATE_NO_WINDOW` on Windows.
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

pub fn no_window<S: AsRef<std::ffi::OsStr>>(program: S) -> std::process::Command {
    let is_git = program_is_git(program.as_ref());
    let mut cmd = std::process::Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if is_git {
        for (k, v) in qontinui_runner_lib::git_posture::prompt_proof_git_env() {
            cmd.env(k, v);
        }
        // Repository-local env (`GIT_DIR`, `GIT_INDEX_FILE`, …) inherited from
        // whoever launched the runner — a git hook, a shell that exported them —
        // would point THIS git at the launcher's repo, whatever `-C` /
        // `current_dir` says. Scrubbed here, at the one chokepoint, so no call
        // site has to remember.
        qontinui_runner_lib::git_posture::scrub_repo_local_git_env(&mut cmd);
    }
    cmd
}

/// Create a `tokio::process::Command` with `CREATE_NO_WINDOW` on Windows.
pub fn tokio_no_window<S: AsRef<std::ffi::OsStr>>(program: S) -> tokio::process::Command {
    let is_git = program_is_git(program.as_ref());
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(target_os = "windows")]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if is_git {
        for (k, v) in qontinui_runner_lib::git_posture::prompt_proof_git_env() {
            cmd.env(k, v);
        }
        // The same repository-local scrub as [`no_window`], through the same
        // function, so the two constructors cannot drift.
        qontinui_runner_lib::git_posture::scrub_repo_local_git_env(cmd.as_std_mut());
    }
    cmd
}

/// A git command that can only ever address the repository its caller names
/// and whose messages are the untranslated C-locale text.
///
/// The caller's whole repository-local environment
/// ([`qontinui_runner_lib::git_posture::REPO_LOCAL_GIT_ENV`] — `GIT_DIR`,
/// `GIT_WORK_TREE`, `GIT_INDEX_FILE`, the object-store variables and the rest)
/// is removed through the ONE scrub, so an inherited value can never redirect a
/// read or a fetch at some other repository — or borrow its object store —
/// and `LC_ALL` / `LANGUAGE` are `C`, so a stderr match is never defeated by a
/// translation. [`no_window`] also applies the prompt-proof git posture, so a
/// credential prompt fails instead of blocking.
pub fn scrubbed_git(program: &std::ffi::OsStr) -> std::process::Command {
    let mut cmd = no_window(program);
    // Unconditional (no_window scrubs only when `program` is git): the same
    // single list, so this constructor cannot drift from it.
    qontinui_runner_lib::git_posture::scrub_repo_local_git_env(&mut cmd);
    cmd.env("LC_ALL", "C").env("LANGUAGE", "C");
    cmd
}

/// Is this program `git`?
///
/// Matched on the file stem so a bare `git`, an absolute
/// `C:\Program Files\Git\cmd\git.exe` and a `/usr/bin/git` all answer yes,
/// while `git-lfs` and `gitk` answer no.
///
/// Splits on BOTH separators explicitly rather than using `Path::file_stem`,
/// which is platform-dependent: on Linux `\` is an ordinary character, so a
/// Windows git path would be one long stem and this predicate would answer
/// `false` for the very platform the posture matters most on. Deciding it the
/// same way on both platforms is also what lets a Linux CI run pin the Windows
/// behaviour — the alternative is a check that can only be tested where the
/// bug does not occur. Case-insensitive because Windows paths are.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn program_is_git(program: &std::ffi::OsStr) -> bool {
    let s = program.to_string_lossy();
    let base = s.rsplit(['/', '\\']).next().unwrap_or(s.as_ref());
    // Case-insensitive on the SUFFIX too: Windows happily execs `GIT.EXE`.
    // Sliced at a `rfind` result, which is always a char boundary — an
    // arithmetic `len() - 4` would PANIC on a path whose last four BYTES land
    // mid-character, and this function runs on the way to every git spawn.
    let stem = match base.rfind('.') {
        Some(i) if base[i..].eq_ignore_ascii_case(".exe") => &base[..i],
        _ => base,
    };
    stem.eq_ignore_ascii_case("git")
}

/// Convenience alias: `no_window("cmd.exe")`.
pub fn cmd_no_window() -> std::process::Command {
    no_window("cmd.exe")
}

/// Convenience alias: `tokio_no_window("cmd.exe")`.
pub fn tokio_cmd_no_window() -> tokio::process::Command {
    tokio_no_window("cmd.exe")
}

/// Reap a child's whole PROCESS TREE when this guard drops — the thing
/// [`std::process::Child::kill`] does NOT do.
///
/// `Child::kill` is `TerminateProcess` on ONE process. Windows has no `exec`, so
/// a *shim* — a rustup proxy, a volta/pyenv-win shim, any `cmd /c` line — runs
/// the real tool as a GRANDCHILD that inherited the pipe write ends. Killing the
/// child alone leaves that grandchild alive AND holding duplicates of those
/// handles, so anything waiting for EOF on the pipes waits forever and the
/// process itself is simply orphaned.
///
/// Attaching the child to a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
/// makes dropping this guard terminate every process in the tree, which both
/// reaps the orphan and closes the inherited handles.
///
/// **Best-effort by construction.** Creating the job or assigning the child can
/// fail, and no caller may fail because its reaper did: a failed attach degrades
/// to exactly the previous behaviour (the child alone is killed). Distinct from
/// `job_object`'s global singleton, which is a runner-lifetime net owned by the
/// binary crate; this one is a scoped, per-child guard usable from the lib.
///
/// ## Two halves, because the two platforms address a tree differently
///
/// - Windows: the job object is created and the child assigned to it AFTER the
///   spawn — [`ChildTreeGuard::attach`]. [`ChildTreeGuard::arm`] is a no-op.
/// - Unix: a process group has to be established BETWEEN fork and exec, so
///   [`ChildTreeGuard::arm`] must be called on the `Command` before spawning
///   and [`ChildTreeGuard::attach_armed`] afterwards. `attach` on its own stays
///   a deliberate no-op on Unix: killing a group we did not create would signal
///   our OWN process group.
///
/// [`ChildTreeGuard::disarm`] releases the tree without killing it — used on
/// the success path of [`run_with_timeout`], see the comment there.
#[cfg(windows)]
pub struct ChildTreeGuard(Option<windows_sys::Win32::Foundation::HANDLE>);

// SAFETY: the handle is only ever passed to `AssignProcessToJobObject` /
// `CloseHandle`, both thread-safe, and is never mutated after creation.
#[cfg(windows)]
unsafe impl Send for ChildTreeGuard {}
#[cfg(windows)]
unsafe impl Sync for ChildTreeGuard {}

#[cfg(windows)]
impl ChildTreeGuard {
    /// Pre-spawn half of the reaper. No-op on Windows — the job object is
    /// created after the spawn, in [`Self::attach`].
    pub fn arm(_cmd: &mut std::process::Command) {}

    /// Put `child` (and everything it goes on to spawn) in a kill-on-close job.
    ///
    /// Racy at the edges on purpose: std offers no pre-spawn hook, so a
    /// grandchild created in the microseconds before the assignment lands is not
    /// covered. Every realistic shim spawns its target well after that, and the
    /// callers that care do not depend on the guard for correctness.
    pub fn attach(child: &std::process::Child) -> Self {
        use std::os::windows::io::AsRawHandle;
        Self::attach_raw(child.as_raw_handle())
    }

    /// [`Self::attach`] for a `tokio::process::Child`. A tokio child whose
    /// handle is already gone (it exited and was reaped) attaches nothing.
    pub fn attach_tokio(child: &tokio::process::Child) -> Self {
        match child.raw_handle() {
            Some(h) => Self::attach_raw(h),
            None => Self(None),
        }
    }

    fn attach_raw(handle: std::os::windows::io::RawHandle) -> Self {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() || job == INVALID_HANDLE_VALUE {
                return Self(None);
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::addr_of!(info).cast(),
                u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                    .unwrap_or(0),
            );
            if set == 0 {
                CloseHandle(job);
                return Self(None);
            }
            if AssignProcessToJobObject(job, handle as _) == 0 {
                // Closing an EMPTY kill-on-close job kills nothing, so this is a
                // clean degrade rather than a half-armed guard.
                CloseHandle(job);
                return Self(None);
            }
            Self(Some(job))
        }
    }

    /// Put the RUNNING process `pid` — one this process did not spawn itself,
    /// such as a server a launcher started as a grandchild — and everything it
    /// spawns from now on in a kill-on-close job, so it dies with this process
    /// however this process ends (a normal exit, `ExitProcess`, a crash, a kill).
    ///
    /// What it does not cover: processes `pid` spawned BEFORE the assignment
    /// stay outside the job. For a server whose workers exit when it does
    /// (a PostgreSQL postmaster), killing it is enough.
    ///
    /// A process that cannot be opened (gone already, another user's) or
    /// assigned attaches nothing — the same clean degrade as [`Self::attach`].
    pub fn attach_pid(pid: u32) -> Self {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };
        // SAFETY: `OpenProcess` has no preconditions; a null return (no such
        // process, or access denied) is handled below.
        let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
        if process.is_null() {
            return Self(None);
        }
        let guard = Self::attach_raw(process);
        // SAFETY: `process` is the handle opened above and owned here; the job
        // holds its own reference to the process, so closing ours is sound.
        unsafe { CloseHandle(process) };
        guard
    }

    /// Whether a kill-on-close job is attached. False after a failed attach,
    /// which degraded to killing nothing.
    pub fn is_attached(&self) -> bool {
        self.0.is_some()
    }

    /// Post-spawn form for a command that went through [`Self::arm`]. On
    /// Windows that is exactly [`Self::attach`].
    pub fn attach_armed(child: &std::process::Child) -> Self {
        Self::attach(child)
    }

    /// Pre-spawn half for a `tokio::process::Command`. No-op on Windows, as
    /// [`Self::arm`] is.
    pub fn arm_tokio(_cmd: &mut tokio::process::Command) {}

    /// [`Self::attach_armed`] for a `tokio::process::Child`.
    pub fn attach_armed_tokio(child: &tokio::process::Child) -> Self {
        Self::attach_tokio(child)
    }

    /// Release the tree WITHOUT killing it.
    ///
    /// Clears `KILL_ON_JOB_CLOSE` first, so closing the last handle simply
    /// dissolves the job. If clearing fails we still close — a kill is the
    /// safer degrade than leaking a job handle for the process lifetime.
    pub fn disarm(mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        };
        if let Some(job) = self.0.take() {
            unsafe {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = 0;
                let cleared = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    std::ptr::addr_of!(info).cast(),
                    u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                        .unwrap_or(0),
                );
                if cleared == 0 {
                    tracing::debug!(
                        "ChildTreeGuard::disarm could not clear KILL_ON_JOB_CLOSE; \
                         the tree will be terminated instead of released"
                    );
                }
                CloseHandle(job);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            // Kill-on-close: this closes the last handle to the job, which
            // terminates every process still in it.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(job) };
        }
    }
}

/// Non-Windows form — see the Windows one for what this is for.
///
/// Carries the child's process-group id, and ONLY when the command was
/// [`ChildTreeGuard::arm`]ed so that group is one we created.
#[cfg(not(windows))]
pub struct ChildTreeGuard(Option<i32>);

#[cfg(not(windows))]
impl ChildTreeGuard {
    /// Pre-spawn: make the child the leader of its own process group
    /// (`setpgid(0, 0)` between fork and exec), so the child and every
    /// descendant that does not deliberately leave the group are addressable
    /// by a single `killpg`.
    ///
    /// This is the Unix answer to the Windows job object, and it MUST happen
    /// before the spawn — after it, the child may already have exec'd.
    pub fn arm(cmd: &mut std::process::Command) {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    /// [`Self::arm`] for a `tokio::process::Command` — the same `setpgid(0, 0)`
    /// between fork and exec.
    pub fn arm_tokio(cmd: &mut tokio::process::Command) {
        cmd.process_group(0);
    }

    /// No-op: without [`Self::arm`] the child shares OUR process group, and
    /// `killpg` on it would signal this process. Nothing is attached and
    /// nothing is reaped — exactly the previous behaviour.
    pub fn attach(_child: &std::process::Child) -> Self {
        Self(None)
    }

    /// [`Self::attach`] for a `tokio::process::Child` — the same no-op, so a
    /// caller compiles on every platform.
    pub fn attach_tokio(_child: &tokio::process::Child) -> Self {
        Self(None)
    }

    /// No-op: a process this one did not spawn cannot be moved into a process
    /// group from outside (`setpgid` only works on the caller or its own
    /// not-yet-exec'd children), so nothing is attached. A caller that needs
    /// such a process gone at exit stops it itself; see the Windows form for
    /// what this covers there.
    pub fn attach_pid(_pid: u32) -> Self {
        Self(None)
    }

    /// Whether a process group is attached — only for an [`Self::arm`]ed
    /// command's child.
    pub fn is_attached(&self) -> bool {
        self.0.is_some()
    }

    /// Post-spawn form for an [`Self::arm`]ed command: the child *is* its
    /// group leader, so its pid doubles as the pgid.
    pub fn attach_armed(child: &std::process::Child) -> Self {
        Self(i32::try_from(child.id()).ok().filter(|pgid| *pgid > 1))
    }

    /// [`Self::attach_armed`] for a `tokio::process::Child`; a child that has
    /// already been reaped (`id()` is `None`) attaches nothing.
    pub fn attach_armed_tokio(child: &tokio::process::Child) -> Self {
        Self(
            child
                .id()
                .and_then(|pid| i32::try_from(pid).ok())
                .filter(|pgid| *pgid > 1),
        )
    }

    /// Release the group WITHOUT killing it.
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

#[cfg(not(windows))]
impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0.take() {
            // SIGKILL the whole group. Best-effort: ESRCH just means the group
            // is already gone, which is the outcome we wanted anyway.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
    }
}

// ── Bounded-duration child execution ─────────────────────────────────────────
//
// `std::process::Command::output()` has NO timeout. A child that never exits
// parks the calling thread forever, and when that thread came from tokio's
// blocking pool the parked thread is never returned — enough of those and
// `spawn_blocking` stops scheduling, which is stage 1 of the 2026-08-23 runner
// wedge (a hung `git` behind an index.lock / credential prompt / unreachable
// remote held blocking threads until the pool was exhausted).
//
// There are TWO doors here, and which one a call site uses is a statement about
// the CHILD'S LIFETIME that the helper cannot infer:
//
//   * [`run_with_timeout`] & friends — the child's life is bounded by the call.
//     stdout/stderr are piped and captured, and on expiry the whole process TREE
//     is killed and reaped. Every probe belongs here.
//   * [`start_detached`] — the caller declares the child MAY OUTLIVE the call
//     (`fleet`'s `start_command`, whose entire purpose is to leave a server
//     running). Nothing is captured and nothing is ever killed.
//
// Three resources, three independent bounds, none of them a function of how
// long a surviving descendant lives:
//
//   * the calling thread   -> `timeout + COMPLETED_DRAIN_GRACE`
//   * the two reader threads -> abandoned at the return, `READER_ABANDON_POLL`
//   * the captured bytes   -> `2 * MAX_CAPTURED_BYTES`
//
// Making the reader threads independent of pipe EOF is what lets the capture
// door leave a descendant alive without leaking threads or memory. It is ALSO
// why the capture door must never be pointed at a child meant to survive: an
// abandoned reader drops the pipe READ end, and the survivor holding the write
// end is then killed by SIGPIPE (`std::process::Command` resets SIGPIPE to
// `SIG_DFL` in the child). That is what [`start_detached`] exists to avoid, by
// never creating the pipe in the first place.

/// How long the success path will wait for the pipe readers to see EOF after
/// the child has already exited.
///
/// Bounded rather than a `join()`, because EOF is NOT guaranteed to arrive: a
/// grandchild that outlived the child still holds duplicates of both write
/// ends (a `cmd /c` shim, a corepack/volta background update check, a git
/// credential helper). A join there blocks forever *on the success path*,
/// inside a blocking-pool thread — the very leak this module exists to close.
pub const COMPLETED_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How long the timeout path waits for the readers after the tree has been
/// killed. Purely thread hygiene — the output is discarded on that path — and
/// bounded for the same reason as [`COMPLETED_DRAIN_GRACE`].
pub(crate) const KILLED_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// Hard cap on how many bytes ONE pipe will buffer on the caller's behalf.
///
/// Without a cap the reader's `Vec` grows for as long as SOMETHING is writing
/// to the pipe — and on the success path that "something" outlives the call
/// (see [`run_with_timeout`]'s doc). A descendant the child left behind on our
/// inherited stdout — a corepack/volta background update check, a git
/// credential or askpass helper, a `cmd /c` shim's grandchild — would then grow
/// a buffer, in a process measured in weeks, that no one will ever read. That
/// is the same unbounded-resource defect this module exists to close, relocated
/// from threads to memory.
///
/// (A DELIBERATELY long-lived child no longer reaches this door at all — it
/// goes through [`start_detached`], which pipes nothing. The bound still has to
/// hold, because an accidental survivor is not a thing the caller can predict.)
///
/// Past the cap the reader keeps DRAINING and DISCARDS what it reads. It does
/// not stop reading: a reader that stopped would let the pipe buffer fill, and
/// a child blocked writing to a full pipe never exits — turning "produced a lot
/// of output" into "timed out and was killed". Draining costs nothing (the
/// thread is bounded by [`READER_ABANDON_POLL`] anyway) and keeps the child's
/// exit status honest.
///
/// Precedent for the value's shape: `wrappers/registry.rs`'s
/// `MAX_MANIFEST_STDOUT_BYTES` (256 KiB). This one is larger because the
/// callers here include operator-configured BUILD commands, whose legitimate
/// logs run to megabytes.
pub const MAX_CAPTURED_BYTES: usize = 4 * 1024 * 1024;

/// How long a reader blocks in ONE wait before re-checking whether the call
/// that owns its buffer has already returned.
///
/// This is the knob that makes a reader thread's lifetime a property of the
/// CALL rather than of the pipe: EOF may never arrive, but abandonment always
/// does, at the latest one poll after `run_with_timeout` returns.
const READER_ABANDON_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Number of pipe-reader threads currently alive across the whole process.
///
/// Every reader increments on spawn and decrements when it returns, so this is
/// a direct gauge of "reader threads this module is holding". Exposed via
/// [`live_pipe_readers`] so a regression test can assert on evidence rather
/// than on timing.
static LIVE_PIPE_READERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many pipe-reader threads spawned by this module are alive right now.
pub fn live_pipe_readers() -> usize {
    LIVE_PIPE_READERS.load(std::sync::atomic::Ordering::Acquire)
}

/// Outcome of waiting a bounded time for a pipe to become readable.
enum PipeReady {
    /// A `read` will not block — there are bytes, or the write ends closed, or
    /// the wait itself failed and the `read` should surface why.
    Ready,
    /// Nothing happened inside the wait. The caller gets to re-check whether it
    /// has been abandoned before blocking again.
    TimedOut,
}

/// A pipe end this module can wait on WITH A TIMEOUT.
///
/// The whole point of this trait is that a plain `Read::read` on a pipe is an
/// UNINTERRUPTIBLE block: nothing the parent does — not dropping its handles,
/// not setting a flag — wakes a thread parked in that syscall, and closing the
/// fd from another thread does not either. A reader that can only block in
/// `read` therefore lives exactly as long as the write ends stay open, which on
/// the success path is the descendant's lifetime, not the call's.
///
/// Waiting with a timeout first is what converts that into a bounded thread:
/// the reader wakes at least every [`READER_ABANDON_POLL`], notices it has been
/// abandoned, and exits.
trait WaitablePipe: std::io::Read + Send + 'static {
    fn wait_readable(&self, timeout: std::time::Duration) -> PipeReady;
}

#[cfg(not(windows))]
fn wait_readable_raw(fd: std::os::fd::RawFd, timeout: std::time::Duration) -> PipeReady {
    let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one initialised `pollfd` describing a live fd we own.
    let rc = unsafe { libc::poll(std::ptr::addr_of_mut!(pfd), 1, ms) };
    if rc > 0 {
        // Bytes, POLLHUP or POLLERR — in all three the following `read` returns
        // the data, the EOF or the real error, so there is nothing to decide
        // here.
        return PipeReady::Ready;
    }
    if rc == 0 {
        return PipeReady::TimedOut;
    }
    // rc < 0. **EINTR must NOT become `Ready`.** `poll(2)` is explicitly not
    // restarted by `SA_RESTART` (signal(7)), and this process installs exactly
    // such a handler for SIGCHLD as soon as any `tokio::process::Child` is
    // spawned — so a reader can be woken with `errno == EINTR` and no data.
    // Reporting `Ready` there sends it straight into the UNINTERRUPTIBLE
    // `read` this whole mechanism exists to avoid, and it then lives as long as
    // the pipe rather than as long as the call: the exact leak this module was
    // written to close. Report `TimedOut` instead — the caller re-checks the
    // abandoned flag and polls again, which is both correct and bounded.
    //
    // Any OTHER error (EBADF, EINVAL, ENOMEM, a bad fd handed to us) is a wait
    // that will never work. `Ready` is the right answer for those: the `read`
    // that follows fails too, and the reader breaks out of its loop and exits.
    // Spinning on `TimedOut` there would burn a core until abandonment.
    match std::io::Error::last_os_error().raw_os_error() {
        Some(e) if e == libc::EINTR => PipeReady::TimedOut,
        _ => PipeReady::Ready,
    }
}

#[cfg(not(windows))]
impl<T: std::io::Read + std::os::fd::AsRawFd + Send + 'static> WaitablePipe for T {
    fn wait_readable(&self, timeout: std::time::Duration) -> PipeReady {
        wait_readable_raw(self.as_raw_fd(), timeout)
    }
}

// Declared here rather than pulled from `windows-sys` because `PeekNamedPipe`
// lives behind the `Win32_System_Pipes` feature, which this crate does not
// enable — and a Cargo.toml edit is a far wider blast radius than one stable
// kernel32 export whose signature has not changed since NT 3.1.
#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn PeekNamedPipe(
        hNamedPipe: windows_sys::Win32::Foundation::HANDLE,
        lpBuffer: *mut core::ffi::c_void,
        nBufferSize: u32,
        lpBytesRead: *mut u32,
        lpTotalBytesAvail: *mut u32,
        lpBytesLeftThisMessage: *mut u32,
    ) -> i32;
}

#[cfg(windows)]
fn wait_readable_raw(
    handle: windows_sys::Win32::Foundation::HANDLE,
    timeout: std::time::Duration,
) -> PipeReady {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + timeout;
    // Windows has no `poll` for an anonymous pipe, so readability is sampled.
    // Back the sampling off rather than running a flat 100 Hz for the life of
    // the call: a 30-minute build with a quiet stream was ~360k wakeups across
    // its two pipes. The backoff costs nothing on a CHATTY stream, because the
    // very first `PeekNamedPipe` already reports bytes and returns before any
    // sleep — and it resets on every call, i.e. after every read.
    let mut poll = Duration::from_millis(1);
    let max_poll = Duration::from_millis(50);
    loop {
        let mut avail: u32 = 0;
        // SAFETY: `handle` is the live read end this reader owns; every other
        // pointer is null, which `PeekNamedPipe` documents as "not wanted".
        let ok = unsafe {
            PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::addr_of_mut!(avail),
                std::ptr::null_mut(),
            )
        };
        // A FALSE return is ERROR_BROKEN_PIPE in practice (the write ends
        // closed) — report Ready and let the `read` turn it into the Ok(0) or
        // the error it really is, rather than guessing here.
        if ok == 0 || avail > 0 {
            return PipeReady::Ready;
        }
        let now = Instant::now();
        if now >= deadline {
            return PipeReady::TimedOut;
        }
        std::thread::sleep(poll.min(deadline - now));
        poll = (poll * 2).min(max_poll);
    }
}

#[cfg(windows)]
impl<T: std::io::Read + std::os::windows::io::AsRawHandle + Send + 'static> WaitablePipe for T {
    fn wait_readable(&self, timeout: std::time::Duration) -> PipeReady {
        wait_readable_raw(self.as_raw_handle() as _, timeout)
    }
}

/// One detached pipe reader that publishes into a shared buffer.
///
/// Publishing (rather than returning from a `JoinHandle`) is what makes a
/// BOUNDED wait possible: whatever the child managed to write is readable even
/// when the reader itself never gets EOF.
///
/// Three bounds, because "the caller returns promptly" is not on its own a
/// statement about what the reader keeps consuming afterwards:
///
/// - **Memory** — the buffer never exceeds what the caller wants kept,
///   [`MAX_CAPTURED_BYTES`] unless it named another limit; past that the reader
///   drains and discards, and sets [`Self::was_truncated`].
/// - **Thread** — dropping the handle sets `abandoned`, and the reader checks
///   it at least every [`READER_ABANDON_POLL`], so a reader outlives its call
///   by at most one poll no matter what still holds the write ends.
/// - **Honesty** — a buffer that is missing bytes says so, so the caller can
///   refuse to present a partial read as a complete one.
pub struct PipeDrain {
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    truncated: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set by [`Drop`], never by hand. The reader owns clones of the two Arcs
    /// above, so it cannot notice the handle going away on its own — and an
    /// abandonment that a future return path could FORGET to signal is the
    /// leak we are closing, so it is wired to scope exit rather than to a call.
    abandoned: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// `true` when the reader THREAD could not be created at all, so this
    /// stream was never read. Not shared: it is decided before the reader could
    /// exist. Surfaced as [`Truncation::ReaderUnavailable`] rather than folded
    /// into "empty output", which would read as *the child printed nothing*.
    reader_unavailable: bool,
}

impl PipeDrain {
    fn spawn<R: WaitablePipe>(pipe: Option<R>) -> Self {
        Self::keeping(pipe, MAX_CAPTURED_BYTES)
    }

    /// [`Self::spawn`] with `most` in place of [`MAX_CAPTURED_BYTES`].
    fn keeping<R: WaitablePipe>(pipe: Option<R>, most: usize) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let buf = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let truncated = Arc::new(AtomicBool::new(false));
        let abandoned = Arc::new(AtomicBool::new(false));
        let mut reader_unavailable = false;

        match pipe {
            None => {
                // Nothing to read: already at EOF by definition.
                done.store(true, Ordering::Release);
            }
            Some(mut pipe) => {
                let buf_t = Arc::clone(&buf);
                let done_t = Arc::clone(&done);
                let truncated_t = Arc::clone(&truncated);
                let abandoned_t = Arc::clone(&abandoned);
                LIVE_PIPE_READERS.fetch_add(1, Ordering::AcqRel);
                let spawned = std::thread::Builder::new()
                    .name("pipe-drain".to_string())
                    .spawn(move || {
                        use std::io::Read;
                        let mut chunk = [0u8; 8192];
                        let mut captured = 0usize;
                        loop {
                            if abandoned_t.load(Ordering::Acquire) {
                                // The call that wanted this output has returned.
                                // Whatever arrives now would be written into a
                                // buffer nobody will ever read.
                                break;
                            }
                            if matches!(
                                pipe.wait_readable(READER_ABANDON_POLL),
                                PipeReady::TimedOut
                            ) {
                                continue;
                            }
                            match pipe.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    let room = most.saturating_sub(captured);
                                    if room < n {
                                        truncated_t.store(true, Ordering::Release);
                                    }
                                    let take = n.min(room);
                                    if take > 0 {
                                        if let Ok(mut g) = buf_t.lock() {
                                            g.extend_from_slice(&chunk[..take]);
                                        }
                                        captured += take;
                                    }
                                    // Bytes past `take` are deliberately dropped on
                                    // the floor — see [`MAX_CAPTURED_BYTES`] for why
                                    // we keep reading them rather than stopping.
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(_) => break,
                            }
                        }
                        done_t.store(true, Ordering::Release);
                        LIVE_PIPE_READERS.fetch_sub(1, Ordering::AcqRel);
                    });
                // `std::thread::spawn` PANICS when the OS refuses a thread —
                // and `EAGAIN` under thread exhaustion is precisely the
                // condition this module exists to address, so the panic would
                // fire exactly when things are already bad, propagate out of a
                // `spawn_blocking` body, and leave the gauge above permanently
                // inflated. `Builder::spawn` hands back the error instead.
                if let Err(e) = spawned {
                    LIVE_PIPE_READERS.fetch_sub(1, Ordering::AcqRel);
                    // No reader ⇒ nothing will ever be read from this pipe. Say
                    // so: `done` unblocks `wait_for_drain` (there is nothing to
                    // wait for) and `reader_unavailable` makes the emptiness
                    // report as INCOMPLETE rather than as "the child was quiet".
                    done.store(true, Ordering::Release);
                    reader_unavailable = true;
                    tracing::warn!(
                        error = %e,
                        "could not start a pipe-reader thread; this child's stdout/stderr \
                         will NOT be captured. The pipe read end is closed immediately, so \
                         the child sees EPIPE rather than blocking on a full pipe."
                    );
                }
            }
        }

        Self {
            buf,
            done,
            truncated,
            abandoned,
            reader_unavailable,
        }
    }

    /// Start draining both of `child`'s captured streams — the stdout drain
    /// first, then the stderr one — exactly as [`run_with_timeout`] does, but
    /// keeping up to `most` bytes of each.
    pub fn for_child(child: &mut std::process::Child, most: usize) -> (Self, Self) {
        (
            Self::keeping(child.stdout.take(), most),
            Self::keeping(child.stderr.take(), most),
        )
    }

    fn is_done(&self) -> bool {
        self.done.load(std::sync::atomic::Ordering::Acquire)
    }

    fn was_truncated(&self) -> bool {
        self.truncated.load(std::sync::atomic::Ordering::Acquire)
    }

    fn reader_unavailable(&self) -> bool {
        self.reader_unavailable
    }

    pub fn snapshot(&self) -> Vec<u8> {
        self.buf.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for PipeDrain {
    fn drop(&mut self) {
        // The only abandonment signal, and it fires on EVERY exit from
        // `run_with_timeout` — including a `?` and a panic unwind — because it
        // is scope exit rather than a statement someone has to remember.
        self.abandoned
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Wait — on a HARD clock — for both readers to reach EOF. Returns whether
/// they did. Never a `join()`: see [`COMPLETED_DRAIN_GRACE`].
pub fn wait_for_drain(a: &PipeDrain, b: &PipeDrain, grace: std::time::Duration) -> bool {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + grace;
    let mut poll = Duration::from_millis(1);
    loop {
        if a.is_done() && b.is_done() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(poll.min(deadline - now));
        poll = (poll * 2).min(Duration::from_millis(25));
    }
}

/// Which [`Truncation`] (if any) two drained streams carry, ordered strongest
/// claim first because more than one can be true at once and the caller only
/// gets to hear one: "nobody read this stream at all" beats "we read it and
/// threw bytes away", which beats "we stopped waiting for the rest".
pub(crate) fn truncation_of(a: &PipeDrain, b: &PipeDrain, drained: bool) -> Option<Truncation> {
    if a.reader_unavailable() || b.reader_unavailable() {
        // The strongest claim of all: a stream nobody read.
        Some(Truncation::ReaderUnavailable)
    } else if a.was_truncated() || b.was_truncated() {
        Some(Truncation::ByteCap)
    } else if drained {
        None
    } else {
        Some(Truncation::DrainGraceExpired)
    }
}

/// Outcome of [`run_with_timeout`].
#[derive(Debug)]
pub enum TimedOutput {
    /// The child exited on its own inside the budget.
    ///
    /// **Says nothing about whether the captured output is COMPLETE** — that is
    /// [`TimedRun::truncation`], which this type cannot carry because
    /// [`std::process::Output`] has no field for it. A caller that turns this
    /// into a definite answer about the child's output (rather than about its
    /// exit status) must go through [`run_with_timeout_detailed`] or
    /// [`run_probe`], both of which surface truncation explicitly.
    Completed(std::process::Output),
    /// The child overran the budget; it was killed.
    TimedOut {
        /// The killed child's OS pid — for the caller's WARN line.
        pid: u32,
        /// Whether the kill was followed by a successful `wait()` (i.e. the
        /// child was reaped and left no zombie). Reported rather than assumed
        /// so a test can assert it.
        reaped: bool,
    },
}

/// Why a captured stream is INCOMPLETE.
///
/// Exists because "we read only part of it" is a THIRD answer, distinct from
/// both "here is the output" and "the probe failed". Folding it into the first
/// is how a `git status --porcelain` that was cut short reads as *clean* — a
/// definite verdict derived from bytes we never saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Truncation {
    /// The child exited, but a surviving descendant still holds the pipe write
    /// ends, so EOF never arrived inside [`COMPLETED_DRAIN_GRACE`]. What the
    /// child wrote before the grace expired is present; anything it wrote after
    /// is absent and will never arrive.
    DrainGraceExpired,
    /// The child wrote more on one stream than is kept of it:
    /// [`MAX_CAPTURED_BYTES`], or the limit the caller named. The first part is
    /// present; the rest was read and discarded.
    ByteCap,
    /// No reader THREAD could be created for one of the streams, so it was
    /// never read at all. The captured bytes for it are empty — which is a
    /// statement about US, not about what the child printed.
    ReaderUnavailable,
}

/// [`run_with_timeout`] plus the one fact [`TimedOutput`] cannot carry.
#[derive(Debug)]
pub struct TimedRun {
    /// What happened to the child.
    pub outcome: TimedOutput,
    /// `Some` iff the captured stdout/stderr is missing bytes the child (or a
    /// descendant holding its pipes) produced. Always `None` on the
    /// [`TimedOutput::TimedOut`] path, where the output is discarded anyway.
    pub truncation: Option<Truncation>,
}

// ── Children the caller has declared may OUTLIVE the call ───────────────────
//
// The capture door above is the WRONG one for a command whose purpose is to
// leave something running (`fleet`'s `start_command`: `npm run dev`). Two
// independent reasons, both measured, and neither fixable by softening the kill:
//
//  1. **Our own pipes kill the server.** The reader threads OWN the pipe read
//     ends, and the property that makes them safe — they exit when the CALL
//     returns, not when the pipe closes — is exactly what does it: returning
//     drops the read end, and the server holding the inherited write end takes
//     `EPIPE`/`SIGPIPE` on its next log line. `std::process::Command` resets
//     SIGPIPE to `SIG_DFL` in the child, so the default action is *terminate*.
//     This bites hardest on the SUCCESS path, which is the common shape:
//     `sh -c 'npm run dev &'` exits 0 at once, the call returns ~2s later, and
//     the server dies on its next write — after auto-fresh reported success.
//  2. **`/bin/sh` is bash on macOS and RHEL-family, and bash EXECs a simple
//     command.** `bash -c "npm run dev"` has no children at all; the "direct
//     child" is the server itself. "Kill only the child" is not a narrower
//     blast radius there — it is the entire blast radius.
//
// [`start_detached`] answers both by NOT BUILDING the machinery: stdout/stderr
// are `/dev/null`, so there is no pipe, no reader thread, nothing to abandon
// and nothing to SIGPIPE; and the budget bounds the CALLING THREAD only — the
// child is never signalled, exec'd-into or not.
//
// Nothing leaks. Zero reader threads, zero buffered bytes, and the caller's
// thread returns at the deadline. The `Child` handle is parked in
// [`DETACHED_CHILDREN`] and reaped opportunistically, so the eventual exit does
// not become a permanent zombie. Explicitly NOT `mem::forget` on a pipe:
// auto-fresh runs every 300s, which is thousands of leaked fds a week.

/// Children this module will not wait on, kept ONLY so their exit can be
/// reaped: those [`start_detached`] left running past their budget (never
/// signalled), and those [`crate::process_deadline`] killed but did not see
/// exit inside its grace, or that started after their caller had given up
/// (signalled once, by that module, before being parked). Never read from.
static DETACHED_CHILDREN: std::sync::Mutex<Vec<std::process::Child>> =
    std::sync::Mutex::new(Vec::new());

/// Reap every detached child that has since exited; returns how many are still
/// running. Cheap and non-blocking — `try_wait` per entry, and the list is
/// empty on every device that has never run a `start_command`.
///
/// Opportunistic rather than a background thread ON PURPOSE: a thread that
/// blocks in `waitpid` for a server's whole life is the per-call thread leak
/// this module exists to close, merely relocated. Every bounded run and every
/// [`start_detached`] sweeps first, and the runner issues those constantly, so
/// an exited detached child is reaped within one subprocess call of its exit.
/// The worst case is one zombie pid slot held until the next call — bounded by
/// the number of `start_command`s, not by time.
pub fn reap_detached_children() -> usize {
    let mut g = DETACHED_CHILDREN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // `Err` from `try_wait` means the child is unwaitable (already reaped
    // elsewhere, or a bad handle) — dropping it is the only thing left to do.
    g.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    g.len()
}

/// How many children [`start_detached`] left running that have not been reaped
/// yet. Exposed so a test can assert on the ledger rather than on timing.
pub fn pending_detached_children() -> usize {
    DETACHED_CHILDREN
        .lock()
        .map(|g| g.len())
        .unwrap_or_else(|poisoned| poisoned.into_inner().len())
}

/// Park a child this module will no longer wait on, so its eventual exit is
/// reaped by [`reap_detached_children`] instead of leaving a zombie. Used by
/// [`crate::process_deadline`] for a child it killed but did not see exit
/// inside its grace, and for a child whose spawn returned after its caller had
/// already given up on it.
pub fn park_detached(child: std::process::Child) {
    DETACHED_CHILDREN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(child);
}

/// What happened to a child started with [`start_detached`].
///
/// There is no `TimedOut` here on purpose: for a command declared as "may
/// outlive this call", still running at the deadline is the EXPECTED, SUCCESSFUL
/// outcome, not a failure. Reporting it as an `io::Error` is what made a
/// foreground `start_command` fail every auto-fresh cycle it actually worked.
#[derive(Debug)]
pub enum DetachedStart {
    /// The child exited on its own inside the budget — the `sh -c 'npm run dev &'`
    /// shape. Anything it backgrounded keeps running (it is not our child, so
    /// `init` reaps it).
    ///
    /// **Carries no output.** stdout/stderr went to `/dev/null`; see
    /// [`start_detached`] for why that is not negotiable here.
    Exited(std::process::ExitStatus),
    /// The child was still running when the budget expired — the foreground
    /// `npm run dev` shape. It was LEFT ALIVE, untouched, and its exit will be
    /// reaped by [`reap_detached_children`].
    StillRunning {
        /// The still-running child's OS pid, for the caller's log line.
        pid: u32,
    },
}

/// Start a child the caller has declared MAY OUTLIVE this call, and wait up to
/// `budget` to see whether it exits on its own.
///
/// This is the second of the module's two doors — see the block comment above
/// it for why a `start_command` must not go through the capture door.
///
/// What it guarantees:
///
/// - **It returns**, in at most `budget`. That is the only thing the budget
///   bounds; it is a bound on THIS THREAD, never on the child.
/// - **The child is never signalled.** Not at the deadline, not on drop, not by
///   a tree reaper — none is ever armed. A `/bin/sh` that `exec`ed into the
///   server (bash, ksh, zsh) is therefore just as safe as one that forked
///   (dash), which is the difference `TimeoutKill::ChildOnly` could not make.
/// - **stdout and stderr are `/dev/null`**, and stdin is too. No pipe exists,
///   so no reader thread exists, so nothing can be abandoned and nothing can
///   SIGPIPE the child. This is the fix, not a side effect: any capture at all
///   re-creates a read end whose closure kills a long-lived child.
/// - **No zombie.** A child still running at the deadline is parked in
///   [`DETACHED_CHILDREN`] and reaped by the next sweep after it exits.
///
/// The price is that the caller gets NO OUTPUT — not truncated output, none.
/// A caller that needs the server's log must arrange for the command itself to
/// write one (`npm run dev > dev.log 2>&1 &`); it cannot be handed back through
/// a pipe we are not allowed to hold open.
pub fn start_detached(
    mut cmd: std::process::Command,
    budget: std::time::Duration,
    label: &str,
) -> std::io::Result<DetachedStart> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    reap_detached_children();

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // A spawn that fails with EMFILE/ENFILE is positive evidence the process
    // is out of descriptors — the second authority the UI-death gate reads.
    // Any classified exhaustion (commit, no_system_resources, task_limit, fd)
    // also joins its episode — one structured record per episode, not a WARN
    // per failure (plan `2026-09-23-resource-guard-floors-are-constants-and-
    // the-runners-own-git-spawns-are-ungated` Phase 0).
    let mut child = cmd.spawn().inspect_err(|e| {
        qontinui_runner_lib::util::resource_exhaustion::note_fd_exhaustion(e);
        report_classified_exhaustion(e, label);
    })?;
    qontinui_runner_lib::util::resource_exhaustion::note_spawn_succeeded();
    let pid = child.id();

    let deadline = Instant::now() + budget;
    let mut poll = Duration::from_millis(2);
    let max_poll = Duration::from_millis(50);
    loop {
        match child.try_wait()? {
            Some(status) => {
                tracing::debug!(
                    child_pid = pid,
                    ?status,
                    "{label} exited inside its budget (output not captured)"
                );
                return Ok(DetachedStart::Exited(status));
            }
            None => {
                let now = Instant::now();
                if now >= deadline {
                    // INFO, not WARN: this is the success shape for a
                    // foreground server, and it happens on every cycle.
                    tracing::info!(
                        child_pid = pid,
                        budget_secs = budget.as_secs(),
                        "{label} is still running past its budget and was LEFT ALIVE — \
                         this call site declared the child may outlive it"
                    );
                    DETACHED_CHILDREN
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(child);
                    return Ok(DetachedStart::StillRunning { pid });
                }
                std::thread::sleep(poll.min(deadline - now));
                poll = (poll * 2).min(max_poll);
            }
        }
    }
}

/// Run `cmd` to completion, but never for longer than `timeout`, killing the
/// whole process TREE on expiry.
///
/// The right default for a probe. Use [`run_with_timeout_detailed`] to see
/// whether the captured output is complete, and [`start_detached`] — never this
/// — where the command may deliberately leave a long-lived process behind.
///
/// Returns `Err` only when the child could not be spawned or `try_wait` failed.
pub fn run_with_timeout(
    cmd: std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<TimedOutput> {
    run_with_timeout_detailed(cmd, timeout).map(|r| r.outcome)
}

/// Run `cmd` to completion, but never for longer than `timeout`.
///
/// Semantics — what this function actually guarantees:
///
/// - **It returns.** Every wait in here is on a hard clock: the child wait is
///   bounded by `timeout`, and BOTH pipe drains are bounded by
///   [`COMPLETED_DRAIN_GRACE`] / [`KILLED_DRAIN_GRACE`]. There is no `join()`
///   on any code path. Worst case is `timeout + COMPLETED_DRAIN_GRACE`.
/// - stdin is `/dev/null` so a child can never block waiting for input (this is
///   also what stops a credential prompt from hanging forever).
/// - stdout/stderr are piped and drained by two detached reader threads from
///   the moment the child exists, so a chatty child cannot deadlock on a full
///   pipe buffer.
/// - **On expiry the whole process TREE is killed and reaped.** A shim
///   (`cmd /c …`, a rustup/volta proxy, a git credential helper) runs the real
///   tool as a grandchild holding both pipe write ends, so killing the child
///   alone leaves it running AND holding our pipes. [`ChildTreeGuard`] is armed
///   before the spawn and fired here.
///
///   **This door is therefore only for a child whose life the call owns.** A
///   command meant to leave a server running goes through [`start_detached`],
///   which pipes nothing and kills nothing; softening the kill here would not
///   help, because our own abandoned readers SIGPIPE the survivor anyway.
/// - **On the success path the tree guard is DISARMED, not fired.** A command
///   that exited 0 may still have left something running, and killing it would
///   be a silent regression.
/// - Reader threads are never joined on ANY path — joining is what
///   re-introduces the hang we are escaping.
///
/// ## What this call can still be holding when it returns
///
/// The bound that matters is that NOTHING here is a function of how long a
/// surviving descendant lives. Concretely, per call:
///
/// | Resource | Worst case |
/// |---|---|
/// | The calling (blocking-pool) thread | `timeout + COMPLETED_DRAIN_GRACE` |
/// | Reader OS threads | 2, for at most one [`READER_ABANDON_POLL`] past the return |
/// | Buffered bytes | `2 * `[`MAX_CAPTURED_BYTES`] (8 MiB), freed at the return |
///
/// The reader threads are the subtle one. Dropping this function's
/// [`PipeDrain`] handles marks them abandoned, and each reader wakes from its
/// bounded wait at least every `READER_ABANDON_POLL` and exits — whether or not
/// EOF ever arrives. That is what lets the success path leave an accidental
/// descendant alive without also leaking two threads and an ever-growing `Vec`
/// per call: before, any child that exited 0 while a grandchild kept the write
/// ends open leaked exactly that, for the grandchild's lifetime, in a process
/// that runs for weeks.
///
/// **What it does NOT make safe is pointing this door at a child that is MEANT
/// to survive.** Abandonment drops the read end, and the survivor holding the
/// write end is then killed by SIGPIPE on its next write. That is
/// [`start_detached`]'s job, not a mode of this one.
///
/// The price of not waiting for EOF is that the captured output can be
/// INCOMPLETE. That is reported in [`TimedRun::truncation`] rather than
/// silently folded into a successful `Output` — see [`Truncation`].
pub fn run_with_timeout_detailed(
    cmd: std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<TimedRun> {
    run_bounded(cmd, timeout, None, Survivors::Release)
}

/// [`run_with_timeout_detailed`] for a child that reads a FIXED input on stdin
/// — `git cat-file --batch`, which takes its object list there and nowhere
/// else.
///
/// Every guarantee of [`run_with_timeout_detailed`] holds, with one change:
/// stdin is a pipe that a detached writer thread fills with `input` and then
/// CLOSES, so the child sees EOF exactly where a `/dev/null` stdin would have
/// given it one, and can no more block waiting for input than before.
///
/// That writer adds one row to the resource table of
/// [`run_with_timeout_detailed`]:
///
/// | Resource | Worst case |
/// |---|---|
/// | Stdin writer OS thread | 1, until the write completes or the pipe's READ end closes |
///
/// It is never joined. It ends when the write completes or fails, and the
/// write fails with `EPIPE` (Rust ignores `SIGPIPE`) once every holder of the
/// pipe's read end is gone — so its life is bounded by the read end's, not by
/// this call. The holders are the child and any descendant that inherited its
/// stdin. On the timeout path the tree reaper kills those; on the success path
/// the tree is disarmed, so a descendant of a child that exited 0 WITHOUT
/// consuming its input — and that neither reads nor closes the inherited
/// stdin — keeps the writer blocked for as long as it lives. A child that
/// reads its whole input (`git cat-file --batch` does) leaves no such case.
///
/// When the writer thread cannot be started at all (the process is at its
/// thread ceiling), the child is killed and reaped and the spawn error is
/// returned — it is never left waiting on input that will not come.
pub fn run_with_timeout_input(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    input: Vec<u8>,
) -> std::io::Result<TimedRun> {
    run_with_timeout_input_spawned_by(cmd, timeout, input, &std::process::Command::spawn)
}

/// How [`run_with_timeout_input_spawned_by`] turns the prepared command into a
/// child. It gets the command with its three pipes and its own process group
/// already set, and the child it returns must have both.
pub type Spawner<'a> =
    &'a dyn Fn(&mut std::process::Command) -> std::io::Result<std::process::Child>;

/// [`run_with_timeout_input`] with the spawn itself supplied by the caller —
/// for a child that must be started through a launcher, such as a headless
/// session in its own systemd scope. Every bound stays the same; the deadline
/// starts once `spawn` has returned.
pub fn run_with_timeout_input_spawned_by(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    input: Vec<u8>,
    spawn: Spawner<'_>,
) -> std::io::Result<TimedRun> {
    run_bounded_spawned_by(
        cmd,
        timeout,
        Some((input, spawn_stdin_writer)),
        Survivors::Release,
        spawn,
    )
}

/// Starts the detached thread that fills a child's stdin and then closes it.
/// A seam so a test can stand in for the thread ceiling.
type StdinWriter = fn(std::process::ChildStdin, Vec<u8>) -> std::io::Result<()>;

/// The production [`StdinWriter`]: a named, never-joined thread that writes
/// `input` and drops `stdin` — the drop is the EOF the child waits for. Built
/// with [`std::thread::Builder`] so a process at its thread ceiling gets an
/// `Err` back instead of a panic on the caller's thread.
fn spawn_stdin_writer(mut stdin: std::process::ChildStdin, input: Vec<u8>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("stdin-feed".to_string())
        .spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&input);
        })
        .map(drop)
}

/// What happens to the processes that a child leaves behind when it ends by
/// itself. On expiry they are always killed.
enum Survivors {
    Release,
    Kill,
}

fn run_bounded(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    input: Option<(Vec<u8>, StdinWriter)>,
    survivors: Survivors,
) -> std::io::Result<TimedRun> {
    run_bounded_spawned_by(
        cmd,
        timeout,
        input,
        survivors,
        &std::process::Command::spawn,
    )
}

fn run_bounded_spawned_by(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
    input: Option<(Vec<u8>, StdinWriter)>,
    survivors: Survivors,
    spawn: Spawner<'_>,
) -> std::io::Result<TimedRun> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    // Free any pid slot a previously detached child left behind — this is the
    // sweep that keeps [`start_detached`] thread-free.
    reap_detached_children();

    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    // Pre-spawn half of the tree reaper (Unix process group; no-op on Windows).
    ChildTreeGuard::arm(&mut cmd);

    // Three pipes plus the exec'd child: this is where descriptor exhaustion
    // surfaces first (`could not spawn: Too many open files`, 5,841 times from
    // `fleet::tree_publisher` alone on 2026-09-02). Stamp it for the UI-death
    // gate — see `util::resource_exhaustion`.
    //
    // The episode book hears the success too: a spawn that works after a
    // quiet interval is what closes an exhaustion episode. One relaxed load
    // when none is open. The FAILURE half of the episode is reported by the
    // labelled callers ([`run_probe`], [`output_with_timeout_labeled`]), which
    // know which subsystem failed; this function only knows the program.
    let mut child = spawn(&mut cmd).inspect_err(|e| {
        qontinui_runner_lib::util::resource_exhaustion::note_fd_exhaustion(e);
    })?;
    qontinui_runner_lib::util::resource_exhaustion::note_spawn_succeeded();
    let pid = child.id();
    let tree = ChildTreeGuard::attach_armed(&child);

    if let (Some((input, writer)), Some(stdin)) = (input, child.stdin.take()) {
        // Detached, never joined — see `run_with_timeout_input`. A writer that
        // cannot start leaves a child that would wait on stdin until the
        // deadline for input that never comes: kill and reap it (and fire the
        // tree reaper) now, and hand the spawn error to the caller. No reader
        // thread exists yet, so nothing else is left behind.
        if let Err(e) = writer(stdin, input) {
            let _ = child.kill();
            let _ = child.wait();
            drop(tree);
            tracing::warn!(
                child_pid = pid,
                program = %program_label(&cmd),
                error = %e,
                "could not start the stdin writer thread; the child was killed"
            );
            return Err(e);
        }
    }

    let stdout_reader = PipeDrain::spawn(child.stdout.take());
    let stderr_reader = PipeDrain::spawn(child.stderr.take());

    let deadline = Instant::now() + timeout;
    // Back off from a tight poll to a coarse one: a fast `git rev-parse` still
    // returns in ~2ms, while a long-running child costs at most 20 wakeups/s.
    let mut poll = Duration::from_millis(2);
    let max_poll = Duration::from_millis(50);

    loop {
        match child.try_wait()? {
            Some(status) => {
                let tree = match survivors {
                    Survivors::Release => Some(tree),
                    // Before the drain, which a survivor would hold up.
                    Survivors::Kill => {
                        drop(tree);
                        None
                    }
                };
                // Bounded drain, never a join — see the doc comment. If the
                // grace expires, something still holds the write ends; we take
                // the partial read and go, rather than parking this (usually
                // blocking-pool) thread indefinitely.
                let drained = wait_for_drain(&stdout_reader, &stderr_reader, COMPLETED_DRAIN_GRACE);
                let stdout = stdout_reader.snapshot();
                let stderr = stderr_reader.snapshot();
                let truncation = truncation_of(&stdout_reader, &stderr_reader, drained);
                if let Some(reason) = truncation {
                    // WARN, not debug: this is the difference between "here is
                    // the output" and "here is SOME of the output", and a
                    // caller that mistakes one for the other produces a
                    // confident wrong answer (see `Truncation`).
                    tracing::warn!(
                        child_pid = pid,
                        program = %program_label(&cmd),
                        ?reason,
                        stdout_bytes = stdout.len(),
                        stderr_bytes = stderr.len(),
                        "child exited but its output could not be read in full; \
                         the captured stdout/stderr is INCOMPLETE"
                    );
                }
                // Release the tree WITHOUT killing it: this command succeeded
                // on its own terms and may have left something running.
                if let Some(tree) = tree {
                    tree.disarm();
                }
                return Ok(TimedRun {
                    outcome: TimedOutput::Completed(std::process::Output {
                        status,
                        stdout,
                        stderr,
                    }),
                    truncation,
                });
            }
            None => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let reaped = child.wait().is_ok();
                    // Fire the reaper, killing any grandchild the child left
                    // behind — including one holding our pipe write ends.
                    drop(tree);
                    // Bounded, and not a join: the readers noticing the EOF we
                    // just caused. If something we could not reach still holds
                    // a write end, abandonment (`PipeDrain::drop`) releases
                    // them instead.
                    let _ = wait_for_drain(&stdout_reader, &stderr_reader, KILLED_DRAIN_GRACE);
                    return Ok(TimedRun {
                        outcome: TimedOutput::TimedOut { pid, reaped },
                        truncation: None,
                    });
                }
                std::thread::sleep(poll.min(deadline - now));
                poll = (poll * 2).min(max_poll);
            }
        }
    }
}

/// The ONLY thing this module will ever put in a log line or an error string
/// to identify a command: its program name. **Never the arguments.**
///
/// Argv is where credentials live. `setup_wizard::github_clone_repo` runs
/// `git clone https://x-access-token:<TOKEN>@github.com/o/r.git`, and
/// `new_project` runs `git remote set-url origin <same>`; both call sites go to
/// explicit lengths to redact the token out of *their* strings, and both were
/// defeated by a helper that formatted `{:?}` of the whole `Command` into a
/// WARN and into `io::Error` before the caller ever saw it — landing the token
/// in `qontinui-runner.log` (retained 14 days) and in the wizard's UI error.
///
/// Reducing the label to the program name makes that leak impossible **by
/// construction** rather than by convention: the argv is not merely redacted
/// here, it is never read at all, so no future caller can leak one by
/// forgetting to scrub. A caller that wants more context passes its OWN label
/// to [`output_with_timeout_labeled`] or [`run_probe`] — text it authored,
/// which therefore cannot contain a secret it did not choose to put there.
pub(crate) fn program_label(cmd: &std::process::Command) -> String {
    let program = cmd.get_program();
    std::path::Path::new(program)
        .file_name()
        .unwrap_or(program)
        .to_string_lossy()
        .into_owned()
}

/// Drop-in bounded replacement for `Command::output()`.
///
/// Returns exactly what [`std::process::Command::output`] returns, so a call
/// site converts by wrapping the built command and leaving every downstream
/// arm (`.ok()?`, `.and_then(|o| …)`, `match { Ok(o) if o.status.success() … }`)
/// untouched — EXCEPT that a child which overruns `timeout` is killed (with its
/// whole tree), reaped, and surfaced as `Err(ErrorKind::TimedOut)` instead of
/// parking the calling thread forever.
///
/// The timeout WARN and the returned error name the PROGRAM only, never the
/// argv — see [`program_label`]. Use [`output_with_timeout_labeled`] when the
/// program name alone is too vague to diagnose from.
///
/// Use this where the caller already has bespoke handling for `Output` and a
/// timeout is honestly just one more way to fail; use [`run_probe`] where the
/// caller only wants stdout-or-degrade. Use [`start_detached`] where the
/// command may deliberately leave a process running past its budget — it is a
/// different door, not a flag on this one.
pub fn output_with_timeout(
    cmd: std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    let label = program_label(&cmd);
    output_with_timeout_labeled(cmd, timeout, &label)
}

/// [`output_with_timeout`] with a caller-authored label instead of the bare
/// program name.
///
/// `label` is used verbatim in the WARN and in the error message, so it must be
/// text the caller wrote (e.g. `"wrappers: node --manifest-only"`) — never a
/// formatted command line, and never anything derived from a token, URL or
/// user-supplied argument.
/// Truncation note: a child whose output could not be read in full still comes
/// back as `Ok(Output)` here, with a WARN naming the reason — this shape's
/// callers use `Output` for an exit status and a message, and turning a
/// truncated build log into an `Err` would report a successful build as failed.
/// A caller that derives a VERDICT from the bytes must use [`run_probe`] (which
/// degrades on truncation) or [`run_with_timeout_detailed`] (which reports it).
pub fn output_with_timeout_labeled(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    label: &str,
) -> std::io::Result<std::process::Output> {
    labeled_output(run_with_timeout_detailed(cmd, timeout), timeout, label)
}

/// [`output_with_timeout_labeled`], except that what remains of the command's
/// tree is killed also when the command ends by itself, and not only when its
/// time is up. On Unix, a process that was started detached has left the tree.
pub fn output_with_timeout_whole_tree(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    label: &str,
) -> std::io::Result<std::process::Output> {
    let run = run_bounded(cmd, timeout, None, Survivors::Kill);
    labeled_output(run, timeout, label)
}

fn labeled_output(
    run: std::io::Result<TimedRun>,
    timeout: std::time::Duration,
    label: &str,
) -> std::io::Result<std::process::Output> {
    match run.map(|r| r.outcome) {
        Ok(TimedOutput::Completed(o)) => Ok(o),
        Ok(TimedOutput::TimedOut { pid, reaped }) => {
            tracing::warn!(
                child_pid = pid,
                reaped,
                timeout_secs = timeout.as_secs(),
                "subprocess timed out and was killed: {label}"
            );
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "{label} exceeded its {}s budget and was killed (pid={pid}, reaped={reaped})",
                    timeout.as_secs()
                ),
            ))
        }
        Err(e) => {
            report_classified_exhaustion(&e, label);
            Err(e)
        }
    }
}

/// Report `e` to its exhaustion episode when it is one; a no-op for every
/// ordinary error. Returns the classification so a caller that also logs can
/// skip its own per-failure line for a classified exhaustion.
fn report_classified_exhaustion(
    e: &std::io::Error,
    label: &str,
) -> qontinui_runner_lib::util::resource_exhaustion::SpawnFailure {
    use qontinui_runner_lib::util::resource_exhaustion::{
        report_exhaustion, Evidence, SpawnFailure,
    };
    let failure = SpawnFailure::classify(e);
    if let Some(kind) = failure.exhaustion {
        report_exhaustion(kind, Evidence::OsCode, failure.os_code, label);
    }
    failure
}

/// Why a [`run_probe`] call degraded — carried so a caller (or a test) can
/// tell a real timeout apart from an ordinary non-zero exit.
#[derive(Debug, PartialEq, Eq)]
pub enum DegradeReason {
    /// The child exited non-zero inside the budget — git's (or the tool's)
    /// own answer.
    Status,
    /// The child exited non-zero AND its stderr carries the text of a
    /// commit-exhaustion error: the child ran, but ITS child launch failed
    /// (`git.exe` → `error launching git: <paging file is too small>`).
    ///
    /// Distinct from [`Status`](Self::Status) on purpose (plan
    /// `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-
    /// git-spawns-are-ungated` Phase 0 item 2): this is NOT the tool's answer.
    /// A caller that reads `Status` as a definite negative ("the ref does not
    /// exist", "the file is untracked") must read this as evidence of nothing.
    /// Suspected, not asserted — the evidence is text, and `os_code` is the
    /// code whose OS rendering matched (see
    /// `resource_exhaustion::commit_exhaustion_in_stderr`).
    CommitExhaustionSuspected { os_code: i32 },
    /// The child could not be spawned at all. Carries the classified OS error,
    /// so `ERROR_COMMITMENT_LIMIT` (the machine is out of commit) is no longer
    /// indistinguishable from `ENOENT` (git is not on PATH).
    SpawnError(qontinui_runner_lib::util::resource_exhaustion::SpawnFailure),
    /// The child overran the budget and was killed. `reaped` says whether the
    /// follow-up `wait()` succeeded, so a leaked zombie is observable.
    TimedOut { pid: u32, reaped: bool },
    /// The child exited 0 inside the budget, but its stdout could NOT be read
    /// in full — see [`Truncation`].
    ///
    /// A degrade rather than a `Captured` with fewer bytes, because every
    /// caller of this shape derives a VERDICT from the bytes
    /// (`agent_worktree::dirty` reads `git status --porcelain` and calls an
    /// empty result *clean*, which then permits removal). A partial read that
    /// happens to contain no dirty lines is not evidence of a clean tree; it is
    /// evidence of nothing, which is exactly what `Degraded` means.
    Truncated(Truncation),
}

/// Outcome of one bounded external probe — see [`run_probe`].
#[derive(Debug)]
pub enum ProbeOutcome {
    /// The child exited 0 inside the budget; carries its raw stdout, IN FULL.
    ///
    /// "In full" is load-bearing: a stdout that was cut short by the drain
    /// grace or the byte cap is [`DegradeReason::Truncated`], never this.
    Captured(Vec<u8>),
    /// Anything else. Callers of this shape all degrade identically (empty
    /// result / `None` / `false`); the reason is for the log and for tests.
    Degraded(DegradeReason),
}

/// Run one external probe under a hard budget, mapping every failure mode onto
/// [`ProbeOutcome::Degraded`] and emitting a WARN naming `label`.
///
/// This is the ergonomic form of [`run_with_timeout`] for the overwhelmingly
/// common "shell out, read stdout, degrade on anything else" shape — the shape
/// that produced the 2026-08-23 and 2026-08-30 runner wedges when written as a
/// bare `Command::output()`. Prefer it over hand-rolling the four match arms:
/// a caller that forgets the `TimedOut` arm is exactly how the defect recurs.
///
/// `label` is used verbatim in the WARN, so pass something that identifies the
/// module and the operation (e.g. `"process_tree: PowerShell snapshot"`), and
/// nothing derived from a token or a URL.
///
/// Use [`run_probe_quiet`] where a non-zero exit is an EXPECTED, routine answer
/// (`lsof` on an unowned port, `netstat | findstr` on a closed one) — WARNing on
/// those buries the timeout WARN that actually matters.
pub fn run_probe(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    label: &str,
) -> ProbeOutcome {
    run_probe_inner(cmd, timeout, label, true)
}

/// [`run_probe`], but a non-zero exit or a spawn failure is logged at DEBUG
/// instead of WARN.
///
/// For probes whose negative answer is ordinary and frequent: `lsof -t -i:<port>`
/// exits 1 whenever nothing owns the port, `ss -ltnp` is simply absent on macOS
/// and on minimal images, and `netstat | findstr` exits 1 when not listening.
/// All three leave the caller's verdict unchanged, and all three fire on a per-process
/// timer — so WARNing on them is pure log volume that hides the one line this
/// PR exists to add.
///
/// A **timeout is still WARNed**, at full volume: that one is never expected,
/// and the killed pid plus the budget are what make the next incident
/// diagnosable from the log alone. So is a TRUNCATED read, for the same reason:
/// it means this probe's answer was withheld, which is exactly the fact a
/// silent degrade would hide.
pub fn run_probe_quiet(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    label: &str,
) -> ProbeOutcome {
    run_probe_inner(cmd, timeout, label, false)
}

fn run_probe_inner(
    cmd: std::process::Command,
    timeout: std::time::Duration,
    label: &str,
    warn_on_expected_failure: bool,
) -> ProbeOutcome {
    // Probes never intentionally start anything, so a surviving descendant on
    // this path is always an orphan holding our pipes — which is exactly what
    // this door's unconditional tree-kill is for.
    let run = run_with_timeout_detailed(cmd, timeout);
    match run {
        // Truncation is checked BEFORE success, on purpose: a zero exit status
        // says the child finished, not that we read what it wrote.
        Ok(TimedRun {
            outcome: TimedOutput::Completed(o),
            truncation: Some(reason),
        }) if o.status.success() => {
            tracing::warn!(
                ?reason,
                stdout_bytes = o.stdout.len(),
                "{label} exited 0 but its stdout is INCOMPLETE — degrading this pass \
                 rather than answering from a partial read"
            );
            ProbeOutcome::Degraded(DegradeReason::Truncated(reason))
        }
        Ok(TimedRun {
            outcome: TimedOutput::Completed(o),
            ..
        }) if o.status.success() => ProbeOutcome::Captured(o.stdout),
        Ok(TimedRun {
            outcome: TimedOutput::Completed(o),
            ..
        }) => {
            // The second exhaustion shape: the child ran and its OWN launch
            // failed. Checked in the quiet variant too — exhaustion is never an
            // expected negative answer — and reported through the episode
            // instead of the per-failure line below.
            if let Some(os_code) =
                qontinui_runner_lib::util::resource_exhaustion::commit_exhaustion_in_stderr(
                    &o.stderr,
                )
            {
                use qontinui_runner_lib::util::resource_exhaustion::{
                    report_exhaustion, Evidence, ExhaustionKind,
                };
                report_exhaustion(
                    ExhaustionKind::Commit,
                    Evidence::ChildStderr,
                    Some(os_code),
                    label,
                );
                return ProbeOutcome::Degraded(DegradeReason::CommitExhaustionSuspected {
                    os_code,
                });
            }
            if warn_on_expected_failure {
                tracing::warn!(
                    "{label} failed (status={:?}, stderr={})",
                    o.status,
                    String::from_utf8_lossy(&o.stderr)
                );
            } else {
                tracing::debug!(
                    "{label} returned a negative answer (status={:?}, stderr={})",
                    o.status,
                    String::from_utf8_lossy(&o.stderr)
                );
            }
            ProbeOutcome::Degraded(DegradeReason::Status)
        }
        Ok(TimedRun {
            outcome: TimedOutput::TimedOut { pid, reaped },
            ..
        }) => {
            // WARN, not debug: a silent timeout just relocates the mystery.
            // The killed pid + the budget are what make the next incident
            // diagnosable from the log alone. Loud even in the quiet variant.
            tracing::warn!(
                child_pid = pid,
                reaped,
                timeout_secs = timeout.as_secs(),
                "{label} timed out and was killed — degrading this pass"
            );
            ProbeOutcome::Degraded(DegradeReason::TimedOut { pid, reaped })
        }
        Err(e) => {
            // A classified exhaustion goes to its episode (one record, then a
            // count) instead of a WARN per failure — 29 identical
            // `os error 1455` lines in one rotation told the operator nothing
            // the first one had not. Everything else logs exactly as before.
            let failure = report_classified_exhaustion(&e, label);
            if failure.exhaustion.is_none() {
                if warn_on_expected_failure {
                    tracing::warn!("{label} spawn error: {e}");
                } else {
                    tracing::debug!("{label} is not available here: {e}");
                }
            }
            ProbeOutcome::Degraded(DegradeReason::SpawnError(failure))
        }
    }
}

/// Serialises the tests that read, or disturb, this module's process-global
/// gauges: [`live_pipe_readers`] and the detached-child ledger
/// ([`pending_detached_children`]).
///
/// `cargo test` runs tests on parallel threads. The completed-path test
/// DELIBERATELY leaves two readers alive for its grandchild's lifetime (that
/// is the documented trade-off), which would otherwise read as a leak in the
/// timeout-path test; and [`crate::process_deadline`]'s tests park and reap
/// children in the same ledger the detached-child tests count. Every test that
/// parks children, holds readers past its own return, or counts either, holds
/// this lock. (A bounded run's entry sweep, `reap_detached_children`, may still
/// reap from an unlocked test; that removes only children that have exited,
/// which a locked test never leaves in the ledger.)
#[cfg(test)]
pub(crate) static GAUGE_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod timeout_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// The input reaches the child's stdin in full and is followed by EOF.
    #[cfg(unix)]
    #[test]
    fn run_with_timeout_input_feeds_stdin_then_closes_it() {
        let input: Vec<u8> = (0..300_000u32).flat_map(|i| i.to_le_bytes()).collect();
        let run = run_with_timeout_input(
            std::process::Command::new("cat"),
            Duration::from_secs(10),
            input.clone(),
        )
        .expect("spawn cat");
        assert!(run.truncation.is_none());
        match run.outcome {
            TimedOutput::Completed(out) => {
                assert!(out.status.success());
                assert_eq!(out.stdout, input, "every byte, then EOF");
            }
            TimedOutput::TimedOut { .. } => panic!("cat must see EOF and exit"),
        }
    }

    /// A child that never reads its stdin neither blocks the call nor is
    /// blocked by it: the writer's pipe fills, the child exits, the write
    /// fails, and the call returns promptly.
    #[cfg(unix)]
    #[test]
    fn run_with_timeout_input_survives_a_child_that_ignores_stdin() {
        let started = Instant::now();
        let run = run_with_timeout_input(
            std::process::Command::new("true"),
            Duration::from_secs(10),
            vec![b'x'; 1024 * 1024],
        )
        .expect("spawn true");
        assert!(matches!(run.outcome, TimedOutput::Completed(ref o) if o.status.success()));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A stdin writer that cannot start — the thread ceiling — is an `Err`,
    /// not a panic, and the child it would have fed is killed at once rather
    /// than left waiting on stdin until the deadline.
    #[cfg(unix)]
    #[test]
    fn a_stdin_writer_that_cannot_start_kills_the_child_and_is_an_error() {
        fn at_the_ceiling(_: std::process::ChildStdin, _: Vec<u8>) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "no thread to spare",
            ))
        }
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("survived");
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg(format!("sleep 0.5; touch '{}'", marker.display()));
        let started = Instant::now();
        let err = run_bounded(
            cmd,
            Duration::from_secs(30),
            Some((vec![b'x'], at_the_ceiling)),
            Survivors::Release,
        )
        .expect_err("a writer that cannot start is an error");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "returned at once, not at the deadline"
        );
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!marker.exists(), "the child was killed, not left running");
    }

    /// A command that blocks for far longer than any budget we hand it.
    fn sleeper() -> std::process::Command {
        #[cfg(target_os = "windows")]
        {
            let mut c = no_window("cmd.exe");
            // `ping -n 60` ≈ 59s of blocking with no console window.
            c.args(["/C", "ping -n 60 127.0.0.1"]);
            c
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut c = no_window("sh");
            c.args(["-c", "sleep 60"]);
            c
        }
    }

    /// [`sleeper`] that first creates `marker`, so a test can tell WHEN the
    /// child actually started. The budget clock inside `run_with_timeout` and
    /// friends starts after the spawn, but a stopwatch taken before the call
    /// also counts `reap_detached_children()` and process creation — which on a
    /// loaded box took 12 s against a 400 ms budget. The marker lets a test
    /// time only what the budget governs.
    fn sleeper_marked(marker: &std::path::Path) -> std::process::Command {
        #[cfg(target_os = "windows")]
        {
            let mut c = no_window("cmd.exe");
            // `raw_arg`: Rust's own quoting would backslash-escape the quotes,
            // which cmd.exe does not understand.
            use std::os::windows::process::CommandExt;
            c.raw_arg(format!(
                "/C echo.>\"{}\" & ping -n 60 127.0.0.1",
                marker.display()
            ));
            c
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut c = no_window("sh");
            c.arg("-c")
                .arg(format!("touch '{}'; sleep 60", marker.display()));
            c
        }
    }

    /// Run `f` (which must run a child that creates `marker` as its first act)
    /// and return its result with the time from the moment the marker was
    /// first seen to the moment `f` returned. The marker appears after the
    /// spawn, so this excludes the spawn cost the budget does not cover; if
    /// `f` returns without the marker ever appearing, the whole span is
    /// reported (the strictest reading).
    fn timed_after_child_start<R: Send>(
        marker: &std::path::Path,
        f: impl FnOnce() -> R + Send,
    ) -> (R, Duration) {
        let whole = Instant::now();
        std::thread::scope(|scope| {
            let handle = scope.spawn(f);
            let mut seen: Option<Instant> = None;
            while !handle.is_finished() {
                if seen.is_none() && marker.exists() {
                    seen = Some(Instant::now());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let result = handle.join().expect("the timed call must not panic");
            // Seen on the last poll's blind spot: the child ran, then the call
            // returned inside one poll interval.
            let start = seen.or_else(|| marker.exists().then(Instant::now));
            let elapsed = match start {
                Some(t) => t.elapsed(),
                None => whole.elapsed(),
            };
            (result, elapsed)
        })
    }

    /// Item 1 core assertion: a child that never returns must NOT hold the
    /// calling thread. Without the timeout this test hangs for ~59s and the
    /// elapsed assertion fails.
    #[test]
    fn a_blocking_child_returns_within_the_budget_and_is_reaped() {
        let budget = Duration::from_millis(400);
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let (out, elapsed) = timed_after_child_start(&marker, || {
            run_with_timeout(sleeper_marked(&marker), budget).expect("spawn")
        });

        match out {
            TimedOutput::TimedOut { pid, reaped } => {
                assert!(pid > 0, "a killed child must report its pid");
                assert!(reaped, "the timed-out child must be waited on, not leaked");
            }
            TimedOutput::Completed(o) => {
                panic!("expected a timeout, got exit {:?}", o.status);
            }
        }
        assert!(
            elapsed < budget * 8 + KILLED_DRAIN_GRACE,
            "run_with_timeout blocked for {elapsed:?}, budget was {budget:?}"
        );
    }

    // ── Bounded-probe / blocking-pool regression tests (2026-08-30 Phase 2) ──
    //
    // `run_probe` is the seam every `#[cfg(windows)]`-gated WMI / netstat /
    // lsof call site now routes through, and it lives here — in the LIB — on
    // purpose: the leaking call sites are Windows-only, so without an
    // un-gated seam the bounded-execution behaviour could never be exercised
    // by CI on any other platform. Each of these fails if the routing is
    // reverted to a bare `Command::output()`.

    /// A hung probe must give its thread back inside the budget, kill the
    /// child, and reap it.
    #[test]
    fn run_probe_degrades_within_budget_and_reaps() {
        let budget = Duration::from_millis(300);
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let (outcome, elapsed) = timed_after_child_start(&marker, || {
            run_probe(sleeper_marked(&marker), budget, "test: hung probe")
        });

        match outcome {
            ProbeOutcome::Degraded(DegradeReason::TimedOut { pid, reaped }) => {
                assert!(pid > 0, "the killed child must report its pid");
                assert!(
                    reaped,
                    "a timed-out child must be reaped, not left a zombie"
                );
            }
            other => panic!("expected a TimedOut degrade, got {other:?}"),
        }
        assert!(
            elapsed < budget * 8 + KILLED_DRAIN_GRACE,
            "run_probe held its thread for {elapsed:?} against a {budget:?} budget"
        );
    }

    /// A non-zero exit is a `Status` degrade, NOT a timeout — the two must
    /// stay distinguishable or the WARN and this test both lose their meaning.
    #[test]
    fn run_probe_distinguishes_a_failing_child_from_a_hung_one() {
        #[cfg(target_os = "windows")]
        let cmd = {
            let mut c = no_window("cmd.exe");
            c.args(["/C", "exit 3"]);
            c
        };
        #[cfg(not(target_os = "windows"))]
        let cmd = {
            let mut c = no_window("sh");
            c.args(["-c", "exit 3"]);
            c
        };
        assert!(matches!(
            run_probe(cmd, Duration::from_secs(20), "test: failing probe"),
            ProbeOutcome::Degraded(DegradeReason::Status)
        ));
    }

    /// The quiet variant must degrade IDENTICALLY — only the log level differs.
    #[test]
    fn run_probe_quiet_degrades_the_same_way_on_a_negative_answer() {
        #[cfg(target_os = "windows")]
        let cmd = {
            let mut c = no_window("cmd.exe");
            c.args(["/C", "exit 1"]);
            c
        };
        #[cfg(not(target_os = "windows"))]
        let cmd = {
            let mut c = no_window("sh");
            c.args(["-c", "exit 1"]);
            c
        };
        assert!(matches!(
            run_probe_quiet(cmd, Duration::from_secs(20), "test: quiet failing probe"),
            ProbeOutcome::Degraded(DegradeReason::Status)
        ));

        // A binary that does not exist is a SpawnError, still a degrade — and
        // it is NOT classified as exhaustion: "git is not on PATH" must stay
        // distinguishable from "the machine is out of commit".
        let missing = no_window("qontinui-no-such-binary-9f2a1c");
        match run_probe_quiet(
            missing,
            Duration::from_secs(5),
            "test: quiet missing binary",
        ) {
            ProbeOutcome::Degraded(DegradeReason::SpawnError(failure)) => {
                assert_eq!(failure.exhaustion, None, "{failure:?}");
                // The code is whatever the OS supplied. On Unix the exec fails
                // with ENOENT and std carries it. On Windows std resolves the
                // program itself before CreateProcessW and, when the search
                // fails, returns `io::const_error!(NotFound, "program not
                // found")` — no raw OS code at all (rust-lang/rust 1.95.0,
                // library/std/src/sys/process/windows.rs, `resolve_exe`).
                #[cfg(unix)]
                assert_eq!(
                    failure.os_code,
                    Some(libc::ENOENT),
                    "ENOENT carries its code"
                );
                #[cfg(windows)]
                assert_eq!(
                    failure.os_code, None,
                    "std's Windows program search reports NotFound without an OS code"
                );
            }
            other => panic!("expected a SpawnError degrade, got {other:?}"),
        }
    }

    /// Plan `2026-09-23-resource-guard-floors-are-constants-and-the-runners-
    /// own-git-spawns-are-ungated` Phase 0 verification (b): a child that exits
    /// 1 with a commit-exhaustion error in its stderr is
    /// `CommitExhaustionSuspected`, NOT `Status` — so no consumer reads the
    /// machine running out of commit as "git said no". The stderr is the shape
    /// a Rust child prints (`… (os error N)`), which is locale-independent.
    #[test]
    fn a_failing_child_reporting_commit_exhaustion_is_suspected_not_status() {
        #[cfg(target_os = "windows")]
        let (cmd, code) = {
            let mut c = no_window("cmd.exe");
            c.args([
                "/C",
                "echo error launching git: spawn failed (os error 1455) 1>&2 & exit 1",
            ]);
            (c, 1455)
        };
        #[cfg(not(target_os = "windows"))]
        let (cmd, code) = {
            let mut c = no_window("sh");
            c.args([
                "-c",
                &format!(
                    "echo 'error launching git: spawn failed (os error {})' >&2; exit 1",
                    libc::ENOMEM
                ),
            ]);
            (c, libc::ENOMEM)
        };
        match run_probe_quiet(cmd, Duration::from_secs(20), "test: exhausted child") {
            ProbeOutcome::Degraded(DegradeReason::CommitExhaustionSuspected { os_code }) => {
                assert_eq!(os_code, code);
            }
            other => panic!("expected CommitExhaustionSuspected, got {other:?}"),
        }
    }

    /// `output_with_timeout` must surface a hang as `ErrorKind::TimedOut`, so
    /// every call site's existing `Err` arm covers it — and must NOT report it
    /// as a completed child with a non-zero status.
    #[test]
    fn output_with_timeout_reports_a_hang_as_an_io_timeout() {
        let budget = Duration::from_millis(300);
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let (err, elapsed) = timed_after_child_start(&marker, || {
            output_with_timeout(sleeper_marked(&marker), budget)
                .expect_err("a hung child must be Err, never Ok(Output)")
        });
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        let msg = err.to_string();
        assert!(
            msg.contains("pid=") && msg.contains("reaped=true"),
            "the error must name the killed pid and prove it was reaped; got {msg:?}"
        );
        assert!(elapsed < budget * 8 + KILLED_DRAIN_GRACE);
    }

    // ── Credential-leak regression (2026-08-30 review, CRITICAL 4) ───────────

    /// A pretend GitHub installation token, in exactly the shape
    /// `setup_wizard::github_clone_repo` puts on git's command line.
    const FAKE_TOKEN: &str = "ghs_TOTALLYNOTAREALTOKEN0123456789";

    /// The same command shape as a tokenised `git clone`: it hangs, and the
    /// secret is in its argv.
    fn secret_bearing_sleeper() -> std::process::Command {
        #[cfg(target_os = "windows")]
        {
            let mut c = no_window("cmd.exe");
            // `rem` never runs (ping blocks for ~59s) but the token IS in argv.
            c.args([
                "/C",
                &format!("ping -n 60 127.0.0.1 & rem x-access-token:{FAKE_TOKEN}"),
            ]);
            c
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut c = no_window("sh");
            // Extra arg lands in `$0`; the shell still just sleeps.
            c.args([
                "-c",
                "sleep 60",
                &format!("https://x-access-token:{FAKE_TOKEN}@github.com/o/r.git"),
            ]);
            c
        }
    }

    /// **The credential leak, in miniature.** Before the fix,
    /// `output_with_timeout` built its label as `format!("{:?}", cmd)` — the
    /// full argv — and put it in BOTH a `tracing::warn!` and the returned
    /// `io::Error`, so a `git clone` killed at its 900s budget wrote the
    /// installation token into `qontinui-runner.log` and into the wizard's
    /// user-facing error string.
    #[test]
    fn output_with_timeout_never_leaks_argv_into_its_error() {
        let cmd = secret_bearing_sleeper();

        // (a) The label is what goes into the WARN *and* the error, so
        //     asserting on it covers the log line too — there is exactly one
        //     string, and it is built from the program name alone.
        let label = program_label(&cmd);
        assert!(
            !label.contains(FAKE_TOKEN) && !label.contains("x-access-token"),
            "the log/error label must not carry argv; got {label:?}"
        );
        assert!(
            label.starts_with("sh") || label.starts_with("cmd"),
            "the label must still identify the program; got {label:?}"
        );

        // (b) End to end: force the timeout and read the error the caller sees.
        let err = output_with_timeout(cmd, Duration::from_millis(300))
            .expect_err("a hung child must be Err");
        let msg = err.to_string();
        assert!(
            !msg.contains(FAKE_TOKEN),
            "the token leaked into the error string: {msg:?}"
        );
        assert!(
            !msg.contains("x-access-token"),
            "the authenticated URL leaked into the error string: {msg:?}"
        );
        assert!(
            msg.contains("exceeded its"),
            "the error must still say what happened; got {msg:?}"
        );
    }

    /// A caller-authored label is passed through verbatim — that is the only
    /// way extra context can reach the log, and it can only contain what the
    /// caller chose to write.
    #[test]
    fn a_caller_supplied_label_is_used_verbatim() {
        let err = output_with_timeout_labeled(
            secret_bearing_sleeper(),
            Duration::from_millis(300),
            "wrappers: node --manifest-only",
        )
        .expect_err("a hung child must be Err");
        let msg = err.to_string();
        assert!(
            msg.contains("wrappers: node --manifest-only"),
            "got {msg:?}"
        );
        assert!(!msg.contains(FAKE_TOKEN), "got {msg:?}");
    }

    // ── Surviving-grandchild regression (2026-08-30 review, CRITICAL 3) ──────

    // `GAUGE_TESTS` (module level, just above `mod timeout_tests`) serialises
    // the tests that read or disturb the process-global gauges.

    /// Poll — bounded — for the module's live reader-thread gauge to fall back
    /// to `target`. Returns the final reading either way, so the assertion can
    /// report the real number rather than just "timed out".
    fn wait_for_readers(target: usize, budget: Duration) -> usize {
        let deadline = Instant::now() + budget;
        loop {
            let n = live_pipe_readers();
            if n <= target || Instant::now() >= deadline {
                return n;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A child that leaves a GRANDCHILD holding the inherited pipes, and then
    /// exits 0 itself.
    ///
    /// `sh -c 'sleep 8 & exit 0'`: the backgrounded `sleep` inherits stdout
    /// and stderr, so `read_to_end` on those pipes NEVER sees EOF even though
    /// the direct child is already gone. This is the `cmd /c` shim shape, and
    /// the shape a `git` that spawns a credential/askpass helper takes. Eight
    /// seconds is comfortably longer than `COMPLETED_DRAIN_GRACE`, which is all
    /// the assertion needs.
    ///
    /// The child creates `marker` as its first act, so a test can time the
    /// call from the moment the child started (see [`timed_after_child_start`])
    /// instead of from before the spawn, whose cost on a loaded box the drain
    /// grace does not cover.
    #[cfg(unix)]
    fn completed_with_surviving_grandchild(marker: &std::path::Path) -> std::process::Command {
        let mut c = no_window("sh");
        c.arg("-c")
            .arg(format!("touch '{}'; sleep 8 & exit 0", marker.display()));
        c
    }

    /// A child that hangs AND leaves a grandchild holding the pipes.
    ///
    /// `sh -c 'sleep 60 & exec sleep 60'` — `exec` makes the outer shell
    /// *become* the second sleep, so killing "the child" is one `SIGKILL` on a
    /// process whose sibling still owns both write ends.
    #[cfg(unix)]
    fn hung_with_surviving_grandchild(marker: &std::path::Path) -> std::process::Command {
        let mut c = no_window("sh");
        c.arg("-c").arg(format!(
            "touch '{}'; sleep 60 & exec sleep 60",
            marker.display()
        ));
        c
    }

    /// **CRITICAL 3, completed path.** Against the pre-fix code this test does
    /// not merely fail — it HANGS for the grandchild's full 30s, because
    /// `stdout_reader.join()` is unbounded and the pipes never EOF. That hang
    /// happened inside a `spawn_blocking_tracked` body in production, i.e. on
    /// the path that reports SUCCESS.
    ///
    /// Evidence asserted, not timing alone:
    /// - the call returns inside the documented `COMPLETED_DRAIN_GRACE` bound;
    /// - the exit status is the real one (we degrade the *output*, not the
    ///   verdict);
    /// - the two reader threads are accounted for via the module's own live
    ///   gauge rather than a sleep.
    #[cfg(unix)]
    #[test]
    fn a_completed_child_with_a_surviving_grandchild_does_not_block_forever() {
        let _serial = GAUGE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let before = live_pipe_readers();
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let (out, elapsed) = timed_after_child_start(&marker, || {
            run_with_timeout(
                completed_with_surviving_grandchild(&marker),
                Duration::from_secs(20),
            )
            .expect("spawn")
        });

        match out {
            TimedOutput::Completed(o) => {
                assert!(
                    o.status.success(),
                    "the direct child exited 0; the grandchild must not change that"
                );
            }
            TimedOutput::TimedOut { .. } => {
                panic!("the direct child exits immediately — this must not be a timeout")
            }
        }

        // The whole point: bounded by the drain grace, NOT by the grandchild's
        // 8s lifetime and NOT forever.
        assert!(
            elapsed < COMPLETED_DRAIN_GRACE + Duration::from_secs(3),
            "the completed path blocked for {elapsed:?} waiting on a grandchild-held pipe"
        );

        // The success path deliberately does NOT kill the surviving
        // descendant (see `run_with_timeout`'s doc), so its readers stay up
        // until it exits — but they must be exactly the two this call made,
        // and they must go away on their own. 20s covers the 8s sleep. Held
        // under `GAUGE_TESTS` so the timeout-path test does not see them.
        let after = wait_for_readers(before, Duration::from_secs(20));
        assert!(
            after <= before,
            "reader threads leaked: {before} before, {after} after"
        );
    }

    /// The same shape through the door that leaves nothing running. The
    /// grandchild holds our pipes, so the output can be complete only once it
    /// is dead.
    #[cfg(unix)]
    #[test]
    fn a_surviving_grandchild_is_killed_when_the_caller_asks_for_it() {
        let _serial = GAUGE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let cmd = completed_with_surviving_grandchild(&dir.path().join("started"));
        let run = run_bounded(cmd, Duration::from_secs(20), None, Survivors::Kill).expect("spawn");
        assert!(matches!(run.outcome, TimedOutput::Completed(o) if o.status.success()));
        assert!(run.truncation.is_none(), "{:?}", run.truncation);
    }

    /// **CRITICAL 3, timeout path.** Before the fix, `child.kill()` killed one
    /// process while the sibling `sleep` kept both pipe write ends open, so the
    /// two detached reader threads never saw EOF and were leaked PERMANENTLY —
    /// two OS threads and one orphaned process per timeout, on the path that is
    /// supposed to be the recovery.
    ///
    /// Evidence asserted: the reader-thread gauge returns to its pre-call
    /// value, which can only happen if the whole tree was reaped.
    #[cfg(unix)]
    #[test]
    fn a_timed_out_child_reaps_its_whole_tree_and_leaks_no_reader_threads() {
        let _serial = GAUGE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let before = live_pipe_readers();
        let budget = Duration::from_millis(300);
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let (out, elapsed) = timed_after_child_start(&marker, || {
            run_with_timeout(hung_with_surviving_grandchild(&marker), budget).expect("spawn")
        });

        match out {
            TimedOutput::TimedOut { pid, reaped } => {
                assert!(pid > 0);
                assert!(reaped, "the timed-out child must be reaped");
            }
            TimedOutput::Completed(o) => panic!("expected a timeout, got {:?}", o.status),
        }
        assert!(
            elapsed < budget * 8 + KILLED_DRAIN_GRACE,
            "the timeout path took {elapsed:?} against a {budget:?} budget"
        );

        // The load-bearing assertion. The backgrounded `sleep 60` is the only
        // thing that could still hold the pipes; if the tree reaper did not
        // fire, these two readers stay blocked in `read` for a full minute and
        // this gauge never comes back down inside the window below.
        let after = wait_for_readers(before, Duration::from_secs(10));
        assert!(
            after <= before,
            "the surviving grandchild kept {} reader thread(s) alive after the timeout \
             ({before} before, {after} after) — the child tree was not reaped",
            after.saturating_sub(before)
        );
    }

    /// **The wedge itself, in miniature.**
    ///
    /// Before the fix, a degraded WMI provider meant every periodic caller's
    /// probe permanently consumed one blocking-pool thread; because the
    /// callers re-fire on independent timers the stuck threads accumulated
    /// until tokio's 512-thread default was exhausted and `spawn_blocking`
    /// stopped scheduling anything at all.
    ///
    /// Here: a pool capped at `K`, `N > K` concurrent probes that ALL hang.
    /// The assertions are (a) every probe returns rather than parking forever,
    /// and (b) — the one that actually separates fixed from broken — a
    /// SUBSEQUENT `spawn_blocking` is still scheduled promptly, i.e. the
    /// threads went back to the pool. With an unbounded `.output()` the
    /// follow-up never runs and the outer `timeout` FAILS the test instead of
    /// hanging CI for the sleeper's full minute.
    #[test]
    fn hung_probes_do_not_permanently_consume_the_blocking_pool() {
        const K: usize = 4; // blocking-pool cap
        const N: usize = 16; // concurrent hanging probes, comfortably > K
        let budget = Duration::from_millis(300);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(K)
            .enable_all()
            .build()
            .expect("build runtime");

        rt.block_on(async move {
            let timed_out = tokio::time::timeout(Duration::from_secs(30), async move {
                let mut handles = Vec::with_capacity(N);
                for _ in 0..N {
                    handles.push(spawn_blocking_tracked(move || {
                        run_probe(sleeper(), budget, "test: pool-pressure probe")
                    }));
                }
                let mut n = 0usize;
                for h in handles {
                    match h.await.expect("blocking task must not panic") {
                        ProbeOutcome::Degraded(DegradeReason::TimedOut { reaped, .. }) => {
                            assert!(reaped, "every timed-out child must be reaped");
                            n += 1;
                        }
                        other => panic!("expected every probe to time out, got {other:?}"),
                    }
                }
                n
            })
            .await
            .expect("the hanging probes never returned — the blocking pool is wedged");

            assert_eq!(timed_out, N, "every probe must report a bounded timeout");

            // The load-bearing half: the pool must be usable again. Had the
            // threads leaked, this never gets a slot.
            let reused =
                tokio::time::timeout(Duration::from_secs(10), spawn_blocking_tracked(|| 7u32))
                    .await
                    .expect("the blocking pool was still saturated after the probes returned")
                    .expect("blocking task must not panic");
            assert_eq!(reused, 7);
        });
    }

    // ── Drain-leak regression (2026-08-30 re-review, CRITICAL 1) ────────────

    /// Is `pid` still a live process? `kill(pid, 0)` performs the permission
    /// and existence checks and delivers nothing.
    #[cfg(unix)]
    fn pid_alive(pid: i32) -> bool {
        // SAFETY: signal 0 is the documented "existence check" no-op.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// **CRITICAL 1, thread half.** The success path used to leak TWO OS
    /// threads per call whose child left a descendant on the pipes: the readers
    /// looped until EOF, and EOF cannot arrive while a descendant holds the
    /// write ends. A `git` that spawned a credential/askpass helper, or any
    /// `cmd /c` shim whose grandchild outlives it, is exactly that shape — so
    /// the leak was two threads per such call, in a process that runs for weeks.
    ///
    /// (The auto-fresh `start_command` that first exposed this no longer comes
    /// through here at all: it goes through [`start_detached`], because
    /// abandoning a reader is *fatal* to a child that is meant to survive. This
    /// test covers the ACCIDENTAL survivor, which nothing can declare away.)
    ///
    /// Evidence, not timing: the module's own live-reader gauge must come back
    /// to its pre-call value on a schedule set by the CALL
    /// (`COMPLETED_DRAIN_GRACE + READER_ABANDON_POLL`), not by the descendant's
    /// 20s lifetime. Against the pre-fix code the gauge stays up for the full
    /// 20s and the window below expires with the readers still counted.
    #[cfg(unix)]
    #[test]
    fn a_completed_child_abandons_its_readers_instead_of_outliving_the_call() {
        let _serial = GAUGE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let before = live_pipe_readers();

        let mut c = no_window("sh");
        // The backgrounded sleep inherits both pipe write ends and holds them
        // for 20s — far beyond any bound this call is allowed to have.
        c.args(["-c", "sleep 20 & exit 0"]);
        let out = run_with_timeout(c, Duration::from_secs(20)).expect("spawn");
        assert!(
            matches!(out, TimedOutput::Completed(ref o) if o.status.success()),
            "the direct child exits 0 immediately; got {out:?}"
        );

        // The load-bearing bound: one drain grace plus one abandonment poll,
        // plus slack for a loaded CI box — and nothing that scales with the
        // descendant.
        let window = COMPLETED_DRAIN_GRACE + READER_ABANDON_POLL + Duration::from_secs(3);
        assert!(
            window < Duration::from_secs(20),
            "this assertion is only meaningful while the window is well under \
             the descendant's lifetime"
        );
        let after = wait_for_readers(before, window);
        assert!(
            after <= before,
            "reader threads outlived their call: {before} before, {after} after {window:?}. \
             They are waiting for an EOF a surviving descendant will never send."
        );
    }

    /// **CRITICAL 1, memory half.** `g.extend_from_slice(&chunk[..n])` had no
    /// cap, so the same surviving descendant also grew an unbounded `Vec` that
    /// nobody would ever read.
    ///
    /// Asserts the bound directly (buffer size), and that the shortfall is
    /// REPORTED rather than passed off as the child's complete output.
    #[cfg(unix)]
    #[test]
    fn a_flood_of_stdout_is_capped_and_reported_as_truncated() {
        let mut c = no_window("sh");
        // 5 MiB — comfortably over the 4 MiB cap, and instant.
        c.args(["-c", "dd if=/dev/zero bs=65536 count=80 2>/dev/null"]);
        let run = run_with_timeout_detailed(c, Duration::from_secs(60)).expect("spawn");

        match run.outcome {
            TimedOutput::Completed(ref o) => {
                assert!(o.status.success(), "dd must succeed");
                assert_eq!(
                    o.stdout.len(),
                    MAX_CAPTURED_BYTES,
                    "the drain buffer must stop at the cap, not grow with the child"
                );
            }
            ref other => panic!("dd must not time out; got {other:?}"),
        }
        assert_eq!(
            run.truncation,
            Some(Truncation::ByteCap),
            "a capped read must SAY it is incomplete"
        );

        // The child must still have been allowed to finish: a reader that
        // stopped draining at the cap would leave it blocked on a full pipe,
        // turning "produced a lot of output" into "timed out and was killed".
        let mut c2 = no_window("sh");
        c2.args(["-c", "dd if=/dev/zero bs=65536 count=80 2>/dev/null"]);
        assert!(
            matches!(
                run_probe(c2, Duration::from_secs(60), "test: flood"),
                ProbeOutcome::Degraded(DegradeReason::Truncated(Truncation::ByteCap))
            ),
            "run_probe must degrade on a capped read rather than hand back a partial stdout"
        );
    }

    /// **HIGH 3.** A truncated-but-successful read used to be indistinguishable
    /// from a complete one: `drained == false` was logged at DEBUG, discarded,
    /// and the caller got `Completed` with `status.success() == true` and a
    /// PARTIAL stdout. `run_probe` mapped that to `Captured`, and
    /// `agent_worktree::dirty` maps a `Captured` payload with no dirty lines to
    /// `DirtyVerdict::Clean` — a definite verdict derived from bytes never read.
    #[cfg(unix)]
    #[test]
    fn a_partial_read_degrades_the_probe_instead_of_answering_from_it() {
        let _serial = GAUGE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = no_window("sh");
        // Writes something, exits 0, and leaves a descendant on the pipes so
        // EOF never arrives inside COMPLETED_DRAIN_GRACE.
        c.args(["-c", "echo hello; sleep 20 & exit 0"]);

        match run_probe(c, Duration::from_secs(30), "test: partial read") {
            ProbeOutcome::Degraded(DegradeReason::Truncated(Truncation::DrainGraceExpired)) => {}
            ProbeOutcome::Captured(bytes) => panic!(
                "a partial read was presented as the child's complete stdout: {:?}",
                String::from_utf8_lossy(&bytes)
            ),
            other => panic!("expected a Truncated degrade, got {other:?}"),
        }
    }

    // ── The detached door (2026-08-30 round-3 review, CRITICAL) ─────────────

    /// A "server" that actually WRITES to stdout, forever, and leaves a
    /// witness of every write in `$TICKFILE`.
    ///
    /// Writing to stdout is the property the round-2 stand-in (`sleep 30`) did
    /// not have, and the reason the round-2 test could not see the defect:
    /// SIGPIPE is only delivered on a WRITE, so a server that never writes
    /// survives having its pipe read end closed underneath it. Every real
    /// `start_command` — `npm run dev`, `uvicorn`, `cargo run` — logs on a loop.
    ///
    /// The `$TICKFILE` witness is what makes the ASSERTION honest. `kill(pid, 0)`
    /// succeeds for a ZOMBIE too, and a detached child that we killed is exactly
    /// that until the next reap sweep — so pid existence alone cannot tell
    /// "still serving" from "killed and not yet reaped". A tick count that keeps
    /// RISING can only come from a process that is still running and still able
    /// to write. stdout is written FIRST, so a SIGPIPE lands before the witness.
    ///
    /// Passed by environment rather than interpolated, so it survives the nested
    /// quoting of the `exec` case below.
    #[cfg(unix)]
    const TICKER: &str = r#"while :; do echo tick; echo tick >> "$TICKFILE"; sleep 0.2; done"#;

    /// Long enough for the ticker to have written many lines after the call
    /// returned — i.e. long enough for a SIGPIPE to have landed.
    #[cfg(unix)]
    const SIGPIPE_WINDOW: Duration = Duration::from_secs(3);

    /// How many ticks the witness file has recorded so far. Absent file == 0:
    /// the server may not have reached its first write yet.
    #[cfg(unix)]
    fn tick_count(tickfile: &std::path::Path) -> usize {
        std::fs::read_to_string(tickfile)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    /// The ticks a live server writes in [`SIGPIPE_WINDOW`] is ~15 (one per
    /// 200ms). Requiring a good fraction of that keeps the assertion about
    /// "still serving" rather than about one straggling buffered line.
    #[cfg(unix)]
    const MIN_TICKS_IN_WINDOW: usize = 5;

    /// The pid the start command recorded in `pidfile`.
    ///
    /// The shell's `> pidfile` redirect CREATES the file before `echo` writes
    /// the pid into it, so "the file exists" (what the callers wait on) does
    /// not mean "the pid is in it". Re-read until it parses rather than
    /// panicking on the empty window (seen on CI: runner#1922, ubuntu).
    #[cfg(unix)]
    fn read_pid(pidfile: &std::path::Path) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let contents = std::fs::read_to_string(pidfile)
                .expect("the start command must have recorded its server pid");
            match contents.trim().parse() {
                Ok(pid) => return pid,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("pidfile must hold a pid, got {contents:?}: {e}"),
            }
        }
    }

    /// A command whose whole purpose is to leave a server running, in the shape
    /// a FOREGROUND `start_command` takes: it records the server's pid and then
    /// never exits itself, so it always reaches the timeout path.
    #[cfg(unix)]
    fn foreground_start_command(pidfile: &std::path::Path) -> std::process::Command {
        let mut c = no_window("sh");
        c.args([
            "-c",
            &format!(
                "sleep 30 & echo $! > '{}'; exec sleep 30",
                pidfile.display()
            ),
        ]);
        c
    }

    /// **CRITICAL, success path — the one that bites in production.**
    ///
    /// `sh -c 'npm run dev &'` exits 0 immediately, so this never reaches any
    /// timeout logic at all: the call burns `COMPLETED_DRAIN_GRACE`, returns,
    /// and the pipe readers are abandoned. Abandonment DROPS the read ends, and
    /// the backgrounded server holding the inherited write end then dies of
    /// SIGPIPE on its next log line — `std::process::Command` resets SIGPIPE to
    /// `SIG_DFL` in the child, so the default action is terminate. Measured at
    /// ~2.25s after auto-fresh had already reported "started successfully".
    ///
    /// `start_detached` closes it by never creating the pipe. Evidence asserted:
    /// the server's own pid is still live a full `SIGPIPE_WINDOW` after the call
    /// returned, during which it wrote ~15 lines; and the module's live-reader
    /// gauge shows no reader thread was ever created for it.
    #[cfg(unix)]
    #[test]
    fn a_backgrounding_start_command_leaves_its_ticking_server_alive() {
        let _serial = GAUGE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let before_readers = live_pipe_readers();
        let dir = tempfile::tempdir().expect("tempdir");
        let pidfile = dir.path().join("server.pid");

        let tickfile = dir.path().join("ticks");
        let mut c = no_window("sh");
        c.env("TICKFILE", &tickfile);
        c.env("PIDFILE", &pidfile);
        c.args(["-c", &format!(r#"{TICKER} & echo $! > "$PIDFILE""#)]);

        match start_detached(c, Duration::from_secs(20), "test: backgrounding start")
            .expect("spawn")
        {
            DetachedStart::Exited(status) => assert!(
                status.success(),
                "`<server> &` exits 0 at once; got {status:?}"
            ),
            other => panic!("the backgrounding shape must exit, not run on: {other:?}"),
        }

        // The mechanism, asserted directly: no pipe ⇒ no reader thread ⇒
        // nothing that could be abandoned ⇒ nothing that could SIGPIPE.
        let after_readers = wait_for_readers(before_readers, Duration::from_secs(5));
        assert!(
            after_readers <= before_readers,
            "start_detached created reader thread(s) ({before_readers} -> {after_readers}); \
             their read ends are what SIGPIPE the server"
        );

        let server = read_pid(&pidfile);
        let ticks_at_return = tick_count(&tickfile);
        std::thread::sleep(SIGPIPE_WINDOW);
        let alive = pid_alive(server);
        let ticks_later = tick_count(&tickfile);
        // SAFETY: our own descendant. Killed before the assertions so a failure
        // does not leave a ticker behind.
        unsafe { libc::kill(server, libc::SIGKILL) };
        assert!(
            alive,
            "the server this command exists to start (pid {server}) died within \
             {SIGPIPE_WINDOW:?} of the call returning — our abandoned pipe readers \
             closed the read end and SIGPIPE killed it"
        );
        assert!(
            ticks_later >= ticks_at_return + MIN_TICKS_IN_WINDOW,
            "the server (pid {server}) stopped writing after the call returned \
             ({ticks_at_return} -> {ticks_later} ticks in {SIGPIPE_WINDOW:?}): its stdout \
             is a pipe whose read end we closed, so the next `echo` took SIGPIPE"
        );
    }

    /// **CRITICAL, timeout path — and the `/bin/sh`-is-bash exec case.**
    ///
    /// `bash -c "npm run dev"` EXECs: the shell becomes the server, so there is
    /// no separate "just the shell" left to kill at the deadline. `sh` is bash
    /// on macOS and the RHEL family, and dash (which forks) on Debian/Ubuntu —
    /// so the previous test's multi-command script could not represent the case
    /// at all. Spelling `exec` makes this test the exec case on EVERY shell:
    /// the pid `start_detached` reports IS the ticker.
    ///
    /// Evidence: that pid is still live a `SIGPIPE_WINDOW` after the call
    /// returned, which requires both halves of the fix — nothing killed it, and
    /// nothing SIGPIPEd it.
    #[cfg(unix)]
    #[test]
    fn a_foreground_start_command_that_exec_ed_into_the_server_is_left_alive() {
        let _serial = GAUGE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let before_pending = pending_detached_children();

        let dir = tempfile::tempdir().expect("tempdir");
        let tickfile = dir.path().join("ticks");
        let mut c = no_window("sh");
        c.env("TICKFILE", &tickfile);
        // `exec` makes the shell BECOME the ticker; the env survives the exec.
        c.args(["-c", &format!("exec sh -c '{TICKER}'")]);

        let pid = match start_detached(c, Duration::from_millis(600), "test: foreground start")
            .expect("spawn")
        {
            DetachedStart::StillRunning { pid } => pid,
            other => panic!("a foreground server must still be running: {other:?}"),
        };
        let pid = i32::try_from(pid).expect("pid fits an i32");

        // The child is parked for reaping rather than forgotten — that is what
        // keeps "never kill it" from meaning "leak a zombie pid slot".
        assert!(
            pending_detached_children() > before_pending,
            "a still-running detached child must be recorded for reaping"
        );

        let ticks_at_return = tick_count(&tickfile);
        std::thread::sleep(SIGPIPE_WINDOW);
        let alive = pid_alive(pid);
        let ticks_later = tick_count(&tickfile);
        // SAFETY: our own child, killed so the test leaves nothing behind.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert!(
            alive,
            "the exec'd server (pid {pid}) did not survive its own start_command: it was \
             either killed at the deadline or SIGPIPEd by our abandoned pipe readers"
        );
        // The load-bearing half. A child we killed is a ZOMBIE until the next
        // reap sweep, and `kill(pid, 0)` cannot tell that from a live server —
        // only the witness file can.
        assert!(
            ticks_later >= ticks_at_return + MIN_TICKS_IN_WINDOW,
            "the exec'd server (pid {pid}) stopped serving after the call returned \
             ({ticks_at_return} -> {ticks_later} ticks in {SIGPIPE_WINDOW:?}) — it was \
             signalled at the deadline, or SIGPIPEd by our own pipe readers"
        );

        // And the ledger drains once it is gone — no permanent zombie.
        let deadline = Instant::now() + Duration::from_secs(5);
        while pending_detached_children() > before_pending && Instant::now() < deadline {
            reap_detached_children();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            pending_detached_children() <= before_pending,
            "an exited detached child was never reaped: {} still pending",
            pending_detached_children()
        );
    }

    /// The other half: the CAPTURE door must STILL reap everything. Without
    /// this, "stop killing the server" could quietly become "never tree-kill",
    /// which reinstates the orphan-plus-held-pipes defect the tree guard exists
    /// for.
    #[cfg(unix)]
    #[test]
    fn a_tree_timeout_still_reaps_the_whole_group() {
        let _serial = GAUGE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().expect("tempdir");
        let pidfile = dir.path().join("server.pid");

        let run = run_with_timeout_detailed(
            foreground_start_command(&pidfile),
            Duration::from_millis(500),
        )
        .expect("spawn");
        assert!(matches!(run.outcome, TimedOutput::TimedOut { .. }));

        let server = read_pid(&pidfile);
        let deadline = Instant::now() + Duration::from_secs(5);
        while pid_alive(server) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !pid_alive(server),
            "the process group was not reaped: pid {server} survived a bounded run"
        );
    }

    /// The tokio twins are what the scheduler's RemoteAgent timeout uses
    /// (`scheduler_remote_agent`), and they are a separate code path from the
    /// std pair above: `arm_tokio` on a `tokio::process::Command`,
    /// `attach_armed_tokio` off a `tokio::process::Child`. A grandchild that
    /// survives the guard's drop is exactly the orphaned `bash`/`git` the
    /// round-1 review of that plan named.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_tokio_tree_guard_reaps_the_grandchild() {
        let _serial = GAUGE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().expect("tempdir");
        let pidfile = dir.path().join("server.pid");

        let mut cmd = tokio_no_window("sh");
        cmd.args([
            "-c",
            &format!(
                "sleep 30 & echo $! > '{}'; exec sleep 30",
                pidfile.display()
            ),
        ]);
        ChildTreeGuard::arm_tokio(&mut cmd);
        let mut child = cmd.spawn().expect("spawn");
        let tree = ChildTreeGuard::attach_armed_tokio(&child);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !pidfile.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let grandchild = read_pid(&pidfile);
        assert!(
            pid_alive(grandchild),
            "fixture: the grandchild must be running before the kill"
        );

        drop(tree);
        let _ = child.kill().await;
        let _ = child.wait().await;

        let deadline = Instant::now() + Duration::from_secs(5);
        while pid_alive(grandchild) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !pid_alive(grandchild),
            "the process group was not reaped: grandchild pid {grandchild} survived the guard's drop"
        );
    }

    /// And the control: `disarm` releases the group, so a clean end kills
    /// nothing the child left behind.
    #[cfg(unix)]
    #[tokio::test]
    async fn disarming_the_tokio_tree_guard_leaves_the_grandchild_alone() {
        let _serial = GAUGE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().expect("tempdir");
        let pidfile = dir.path().join("server.pid");

        let mut cmd = tokio_no_window("sh");
        cmd.args([
            "-c",
            &format!("sleep 30 & echo $! > '{}'", pidfile.display()),
        ]);
        ChildTreeGuard::arm_tokio(&mut cmd);
        let mut child = cmd.spawn().expect("spawn");
        let tree = ChildTreeGuard::attach_armed_tokio(&child);
        let _ = child.wait().await;
        let grandchild = read_pid(&pidfile);
        tree.disarm();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            pid_alive(grandchild),
            "disarm must release, not reap: pid {grandchild} died"
        );
        // Clean up the fixture's survivor ourselves.
        unsafe { libc::kill(grandchild, libc::SIGKILL) };
    }

    // ── EINTR regression (2026-08-30 round-3 review, HIGH) ──────────────────

    /// Does nothing. Installed only so a signal is DELIVERED rather than
    /// terminating the test process.
    #[cfg(unix)]
    extern "C" fn noop_signal_handler(_sig: libc::c_int) {}

    /// **HIGH.** `poll(2)` is explicitly NOT restarted by `SA_RESTART`
    /// (signal(7)), and this crate installs exactly such a handler for SIGCHLD
    /// the moment any `tokio::process::Child` is spawned. `wait_readable_raw`
    /// mapped every `rc != 0` — EINTR included — to `Ready`, which sends the
    /// reader straight into the UNINTERRUPTIBLE `read` the mechanism exists to
    /// avoid. The reader's lifetime then reverts to the PIPE's rather than the
    /// CALL's: precisely the leak this module was written to close.
    ///
    /// Evidence, not timing alone: the wait returns `TimedOut` (so the reader
    /// re-checks its abandoned flag and loops) AND it returns early, which
    /// proves the interruption actually happened rather than the 5s budget
    /// simply expiring.
    #[cfg(unix)]
    #[test]
    fn an_interrupted_wait_reports_timed_out_instead_of_ready() {
        use std::sync::mpsc;

        // An SA_RESTART handler, installed the way signal_hook_registry/tokio
        // install the SIGCHLD one. SIGUSR1 is used so nothing else in the test
        // binary is disturbed.
        // SAFETY: a zeroed sigaction filled in per sigaction(2); the handler is
        // an `extern "C"` fn that touches nothing.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = noop_signal_handler as *const () as libc::sighandler_t;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(std::ptr::addr_of_mut!(sa.sa_mask));
            assert_eq!(
                libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()),
                0,
                "could not install the test signal handler"
            );
        }

        // An EMPTY pipe: without a signal, `poll` blocks for the whole budget.
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: a two-element array, exactly what pipe(2) writes into.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe(2) failed");
        let (rd, wr) = (fds[0], fds[1]);

        let (tid_tx, tid_rx) = mpsc::channel::<usize>();
        let (res_tx, res_rx) = mpsc::channel::<(bool, Duration)>();
        let waiter = std::thread::spawn(move || {
            // SAFETY: reads this thread's own pthread id.
            let _ = tid_tx.send(unsafe { libc::pthread_self() } as usize);
            let started = Instant::now();
            let ready = matches!(
                wait_readable_raw(rd, Duration::from_secs(5)),
                PipeReady::Ready
            );
            let _ = res_tx.send((ready, started.elapsed()));
        });
        let tid = tid_rx.recv().expect("waiter must report its thread id") as libc::pthread_t;

        // Signal repeatedly until the waiter answers, so the test does not
        // depend on winning a race with the thread entering `poll`.
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut answer = None;
        while Instant::now() < deadline {
            // SAFETY: a live thread of this process, and a handled signal.
            unsafe { libc::pthread_kill(tid, libc::SIGUSR1) };
            if let Ok(v) = res_rx.recv_timeout(Duration::from_millis(50)) {
                answer = Some(v);
                break;
            }
        }
        let (reported_ready, elapsed) = answer.expect("the interrupted wait never returned");
        waiter.join().expect("waiter thread must not panic");
        // SAFETY: our own fds, and the handler is restored to the default.
        unsafe {
            libc::close(rd);
            libc::close(wr);
            libc::signal(libc::SIGUSR1, libc::SIG_DFL);
        }

        assert!(
            elapsed < Duration::from_secs(4),
            "the wait ran its full budget ({elapsed:?}) — it was never interrupted, so this \
             test proves nothing"
        );
        assert!(
            !reported_ready,
            "an EINTR was reported as READY on a pipe with no data: the reader would now \
             block in an uninterruptible `read` for the pipe's lifetime, not the call's"
        );
    }

    /// The fast path must still deliver the child's real output.
    #[test]
    fn a_fast_child_completes_normally_with_its_stdout() {
        #[cfg(target_os = "windows")]
        let cmd = {
            let mut c = no_window("cmd.exe");
            c.args(["/C", "echo hello-from-child"]);
            c
        };
        #[cfg(not(target_os = "windows"))]
        let cmd = {
            let mut c = no_window("sh");
            c.args(["-c", "echo hello-from-child"]);
            c
        };

        match run_with_timeout(cmd, Duration::from_secs(20)).expect("spawn") {
            TimedOutput::Completed(o) => {
                assert!(o.status.success());
                let s = String::from_utf8_lossy(&o.stdout);
                assert!(s.contains("hello-from-child"), "got stdout {s:?}");
            }
            TimedOutput::TimedOut { .. } => panic!("a trivial echo must not time out"),
        }
    }

    /// A chatty child must still have ALL of its output captured — the shared
    /// buffer replaced a `read_to_end` that returned the whole thing, so this
    /// guards against the bounded drain silently truncating normal output.
    #[test]
    fn a_chatty_child_has_all_of_its_output_captured() {
        #[cfg(target_os = "windows")]
        let cmd = {
            let mut c = no_window("cmd.exe");
            c.args(["/C", "for /L %i in (1,1,2000) do @echo line-%i"]);
            c
        };
        #[cfg(not(target_os = "windows"))]
        let cmd = {
            let mut c = no_window("sh");
            c.args([
                "-c",
                "i=1; while [ $i -le 2000 ]; do echo line-$i; i=$((i+1)); done",
            ]);
            c
        };

        match run_with_timeout(cmd, Duration::from_secs(60)).expect("spawn") {
            TimedOutput::Completed(o) => {
                assert!(o.status.success());
                let s = String::from_utf8_lossy(&o.stdout);
                assert_eq!(
                    s.lines().filter(|l| l.trim().starts_with("line-")).count(),
                    2000,
                    "the bounded drain must not truncate a normal child's output"
                );
            }
            TimedOutput::TimedOut { .. } => panic!("a bounded loop must not time out"),
        }
    }
}

// ── Regression guard: no un-suppressed console spawns ─────────────────────────
//
// The runner is a GUI-subsystem process in release builds
// (`main.rs`: `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`),
// so it owns no console. On Windows every console-subsystem child spawned
// WITHOUT `CREATE_NO_WINDOW` therefore allocates a fresh console of its own —
// a window that flashes open and shut for the life of the command.
//
// Commit 2318026ae fixed 89 such sites at once. It could not stop the NEXT one:
// `session_pr_reconciler` (written a week later) re-introduced the highest-rate
// spawn site in the runner and shipped in v1.0.10, and `fleet.rs`'s auto-fresh
// engine did the same. Nobody caught either, because a DEBUG build is
// console-subsystem — its children inherit the runner's own console and nothing
// flashes. The people who would notice run debug builds; the people who run
// release builds are users.
//
// So the rule needs a test rather than a reviewer.
//
// Two scans, because there are two ways to ship a console. `creation_flags`
// REPLACES the flags, which both scans turn on:
// 1. a `Command::new(` whose flags never carry `CREATE_NO_WINDOW` — none
//    set, or a `creation_flags(..)` that sets others (a process group alone);
// 2. `CREATE_NEW_CONSOLE` handed to a command, wherever the command came
//    from. A command built through `no_window(..)` and then given
//    `CREATE_NEW_CONSOLE` opens a window, and scan 1 never looks at it: no
//    `Command::new(` is written there. `mcp/shared.rs`'s
//    `spawn_python_with_console` was exactly that shape until 2026-10-28.
//    Scan 2 reports every production line that NAMES the flag, and every
//    `creation_flags(..)` whose argument carries its bit as a literal.
//
// Known limits, each a way to stay SILENT, so each is named here:
// - Scan 1 credits any `no_window(` in code (not in a comment) or any
//   `CREATE_NO_WINDOW`-carrying `creation_flags` within `FLAG_WINDOW` lines
//   below a `Command::new(`, even one that belongs to a different command
//   in the same stretch.
// - One `console-ok:` marker covers every site in the `MARKER_WINDOW` lines
//   below it, not only the site it was written for.
// - Both scans read each production line's code on its own
//   (`code_lexer::code_only`), which misreads a string literal or block
//   comment that spans lines in both directions. Its inside is read as
//   code, which can credit a `no_window(` written there as a suppression.
//   And the code after its closing quote is read as a string and blanked:
//   `second line").creation_flags(CREATE_NEW_CONSOLE);` reads as
//   `second line"`, which can hide a site. A reviewer counted 0 of the
//   second shape today.
// - A console bit that travels as a bare LITERAL through another module, a
//   computed value (`1 << 4`) or a multi-line binding is not followed. The
//   flag's NAME is caught on any production line, so only a literal can
//   travel unseen.
// - A `console-ok:` marker on an alias definition
//   (`const VISIBLE: u32 = CREATE_NEW_CONSOLE;`) covers every use of that
//   alias in the file: the uses never name the flag, so nothing reports them.
// - Only `src-tauri/src` is walked; `crates/` is not.
// - The test-code skipper is a layout heuristic, not a lexer
//   (`source_scan::end_of_test_item`). It is biased to end a skip early,
//   which only reads test code as production (loud). It still ends LATE,
//   hiding the production item after the test item, on a layout rustfmt
//   does not write, and on a test item whose multi-line string or block
//   comment holds a column-0 `{` line with no column-0 `}` after it.

/// The ONE code-only line lexer: comments removed, and string, raw-string and
/// char literals emptied. Read by this file's source guards (through
/// `source_scan`) and by the runner binary's own source-scan tests
/// (`ci_node::executor`, `commands::project_logs`, `file_tail`), which is why it is
/// gated like `ambient::test_support`: `cargo test` builds this rlib for the binary's
/// tests WITH `debug_assertions` but without `cfg(test)`. A release build has
/// neither and compiles none of this.
#[cfg(any(test, debug_assertions))]
pub mod code_lexer {
    /// Where a line starts, lexically, for [`code_only_from`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Lex {
        /// In code.
        Code,
        /// Inside this many nested `/* … */` comments (Rust nests them).
        Comment(usize),
        /// Inside a `"…"` string, `b"…"` or `c"…"` (escapes apply).
        Str,
        /// Inside a raw string closed by `"` and this many `#`s.
        RawStr(usize),
    }

    /// `line`'s code, read on its own: [`code_only_from`] starting in code,
    /// so a literal or block comment still open at the end of the line is
    /// taken to end there.
    pub fn code_only(line: &str) -> String {
        code_only_from(line, &mut Lex::Code)
    }

    /// `line` with every string, raw-string and char literal emptied and its
    /// comments removed, so the braces, brackets and `;` left are CODE.
    /// `lex` is where the line starts (in code, a block comment or a string)
    /// and is left where it ends, so a caller can carry a multi-line
    /// `/* … */` or string literal from one line into the next. Raw strings
    /// (`r"…"`, `r#"…"#`, `br"…"`, `cr"…"`) take no escapes, so `r"C:\"`
    /// ends at its second quote.
    pub fn code_only_from(line: &str, lex: &mut Lex) -> String {
        let chars: Vec<char> = line.chars().collect();
        let ident = |k: usize| {
            chars
                .get(k)
                .is_some_and(|c| c.is_alphanumeric() || *c == '_')
        };
        let mut out = String::new();
        let mut i = 0;
        while let Some(&c) = chars.get(i) {
            let next = chars.get(i + 1).copied();
            match *lex {
                Lex::Comment(depth) => {
                    if c == '/' && next == Some('*') {
                        *lex = Lex::Comment(depth + 1);
                        i += 2;
                    } else if c == '*' && next == Some('/') {
                        *lex = if depth > 1 {
                            Lex::Comment(depth - 1)
                        } else {
                            out.push(' ');
                            Lex::Code
                        };
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                Lex::Str => {
                    match c {
                        '\\' => i += 2,
                        '"' => {
                            *lex = Lex::Code;
                            out.push('"');
                            i += 1;
                        }
                        _ => i += 1,
                    }
                    continue;
                }
                Lex::RawStr(hashes) => {
                    if c == '"' && (1..=hashes).all(|k| chars.get(i + k) == Some(&'#')) {
                        *lex = Lex::Code;
                        out.push('"');
                        i += 1 + hashes;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                Lex::Code => {}
            }
            if c == '/' && next == Some('/') {
                break;
            }
            if c == '/' && next == Some('*') {
                *lex = Lex::Comment(1);
                i += 2;
                continue;
            }
            // A raw string: an `r` (or `br` / `cr`) that does not end an
            // identifier, then any `#`s, then `"`.
            let raw_start = c == 'r'
                && (i == 0
                    || !ident(i - 1)
                    || (matches!(chars[i - 1], 'b' | 'c') && (i == 1 || !ident(i - 2))));
            if raw_start {
                let hashes = chars[i + 1..].iter().take_while(|&&h| h == '#').count();
                if chars.get(i + 1 + hashes) == Some(&'"') {
                    *lex = Lex::RawStr(hashes);
                    out.push('"');
                    i += 2 + hashes;
                    continue;
                }
            }
            if c == '"' {
                *lex = Lex::Str;
                out.push('"');
                i += 1;
                continue;
            }
            if c == '\'' {
                // A char literal (`'{'`, `'\''`, `'\u{7b}'`), or else a
                // lifetime, which is code.
                let close = if next == Some('\\') {
                    (i + 3..chars.len()).find(|&j| chars[j] == '\'')
                } else if chars.get(i + 2) == Some(&'\'') {
                    Some(i + 2)
                } else {
                    None
                };
                if let Some(j) = close {
                    i = j + 1;
                    out.push_str("''");
                    continue;
                }
            }
            out.push(c);
            i += 1;
        }
        out
    }
}

/// Source-scanning helpers shared by the guards below: the `.rs` walk and
/// the ONE test-code skipper. Every guard in this file reads production text
/// through [`source_scan::production_lines`]; a guard with a skipper of its
/// own is how the console guard came to stop reading a file at its first
/// `#[cfg(test)]` while the git guard read on.
#[cfg(test)]
mod source_scan {
    pub(super) use super::code_lexer::{code_only, code_only_from, Lex};
    use std::path::{Path, PathBuf};

    pub(super) fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                rs_files(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// Is `line` a column-0 attribute that compiles the next item ONLY under
    /// test? `#[cfg(test)]`, or an `all(..)` with a top-level `test` term
    /// (`all(test, unix)`, `all(feature = "e2e", test)`). The whole line must
    /// be the attribute. `any(test, ..)` and `not(test)` are not test-only,
    /// and an indented attribute is not column 0: those are scanned as
    /// production, which can only fail loudly, never hide a site.
    pub(super) fn is_test_only_cfg(line: &str) -> bool {
        if !line.starts_with("#[cfg(") {
            return false;
        }
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        let Some(pred) = compact
            .strip_prefix("#[cfg(")
            .and_then(|rest| rest.strip_suffix(")]"))
        else {
            return false;
        };
        if pred == "test" {
            return true;
        }
        let Some(terms) = pred
            .strip_prefix("all(")
            .and_then(|rest| rest.strip_suffix(')'))
        else {
            return false;
        };
        let mut depth = 0_i32;
        let mut term = String::new();
        let mut has_test = false;
        for c in terms.chars().chain(std::iter::once(',')) {
            if c == ',' && depth == 0 {
                has_test |= term == "test";
                term.clear();
                continue;
            }
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            term.push(c);
        }
        has_test
    }

    /// The production lines of `src`, as `(1-based line number, line)`.
    ///
    /// Skips exactly the item each column-0 test-only cfg
    /// ([`is_test_only_cfg`]) applies to — a `mod` of any visibility, a
    /// helper fn, a `use`, a `static` — then keeps scanning, so a test item in
    /// the middle of a file hides neither the production code before it nor
    /// after it. Where the item ends is [`end_of_test_item`]'s call.
    pub(super) fn production_lines(src: &str) -> Vec<(usize, &str)> {
        let lines: Vec<&str> = src.lines().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            if is_test_only_cfg(lines[i]) {
                i = end_of_test_item(&lines, i + 1);
                continue;
            }
            out.push((i + 1, lines[i]));
            i += 1;
        }
        out
    }

    /// The index just past the item that starts at or after `start` (the
    /// line after a test-only cfg).
    ///
    /// Biased to end EARLY: that only scans test code as production, which
    /// can fail loudly, while running LONG hides shipped code silently. The
    /// rules work by layout, with brackets, braces and `;` counted on CODE
    /// only ([`code_only`]: string, raw-string and char literals emptied,
    /// comments removed):
    /// - Attributes between the cfg and the item are skipped by bracket
    ///   depth (`#[should_panic(expected = "index [")]` opens nothing,
    ///   `#[doc = r"C:\"]` closes), and comment lines like blank ones. This
    ///   phase carries lexical state from line to line ([`code_only_from`]),
    ///   so a `/* … */` (nested or not) or an attribute string that spans
    ///   lines is read whole.
    /// - A head line ending in `;`, or opening and closing its braces on that
    ///   line, is the whole item (`const OPEN: char = '{';` is one line).
    /// - A head that opens a brace ends at the first column-0 line starting
    ///   with `}` (`}`, `};`, `});`, `} // mod tests`).
    /// - A head with no brace (a multi-line `static`, `const` array or
    ///   signature) ends at its first indented line ending in `;`, or at a
    ///   column-0 line starting with `]` or `)` (`];`, `);`). It becomes
    ///   braced only on a line ending in `{`, and then ends at the first line
    ///   starting with `}` indented no deeper than that line — so a wrapped
    ///   `LazyLock::new(|| {` closes at its own `});`. A column-0 line that
    ///   opens nothing it can be part of starts the NEXT item and is kept.
    ///
    /// After the head line, each line is read on its own, so this is not a
    /// lexer. Ending early reads some test code as production: a column-0
    /// line inside a multi-line string literal ends a skip. That happens in
    /// many files today; a reviewer's port counted 21, among them
    /// `fleet.rs`, `check_executor/analyzers/*` and
    /// `env_write_lock_guard.rs`, and the rules above newly made it
    /// happen in `pair.rs` and `playwright/executor.rs`. Nothing in those
    /// spans trips a guard. Two shapes still end LATE and hide the
    /// production item after the test item:
    /// - a layout rustfmt does not write, such as a head-opened brace closed
    ///   by an indented `}`;
    /// - a multi-line string or block comment in the item whose content
    ///   holds a column-0 `{` line (read as a brace that opens) and no
    ///   column-0 `}` after it. Carrying lexical state through the item body
    ///   would close this, but a lexer slip there would run every later skip
    ///   long, silently, which is the failure this function is biased
    ///   against.
    ///
    /// Before the head, a `/* … */`, string or attribute that never closes —
    /// or a run of more than [`PRE_ITEM_LINES`] lines with no head — ends
    /// the skip at `start`, so it reads the rest of the file as production
    /// instead of hiding it.
    fn end_of_test_item(lines: &[&str], start: usize) -> usize {
        let mut i = start;
        let mut attr_depth = 0_i64;
        // Carried from line to line until the head: a `/* … */` or an
        // attribute string may span lines.
        let mut lex = Lex::Code;
        let code = loop {
            let Some(line) = lines.get(i) else {
                // The end of the file before any item: an unclosed comment,
                // string or attribute must not hide what follows the cfg.
                return if lex == Lex::Code && attr_depth == 0 {
                    i
                } else {
                    start
                };
            };
            if i >= start + PRE_ITEM_LINES {
                return start;
            }
            let code = code_only_from(line, &mut lex);
            let t = code.trim();
            if attr_depth > 0 || t.starts_with("#[") {
                attr_depth += t.matches('[').count() as i64 - t.matches(']').count() as i64;
                i += 1;
                continue;
            }
            // Blank, a comment, or the inside of a block comment.
            if t.is_empty() {
                i += 1;
                continue;
            }
            break code;
        };
        let head = lines[i];
        let t = code.trim();
        let opens = t.matches('{').count();
        let closes = t.matches('}').count();
        if (opens == 0 && t.ends_with(';')) || (opens > 0 && opens == closes) {
            return i + 1;
        }
        // `Some(n)`: braced, ending at a `}` line indented at most `n`.
        let mut close_indent = (opens > closes).then(|| indent_of(head));
        i += 1;
        while let Some(line) = lines.get(i) {
            let t = line.trim();
            let indent = indent_of(line);
            match close_indent {
                Some(limit) => {
                    if t.starts_with('}') && indent <= limit {
                        return i + 1;
                    }
                    // Braced from an indented line, a column-0 line that is
                    // not its closer means the item already ended.
                    if limit > 0 && indent == 0 && !t.is_empty() {
                        return i;
                    }
                }
                None if indent == 0 && !t.is_empty() => {
                    if t.starts_with(')') || t.starts_with(']') {
                        if !t.ends_with('{') {
                            return i + 1;
                        }
                        close_indent = Some(0);
                    } else if t == "{" {
                        close_indent = Some(0);
                    } else if !t.starts_with("where") {
                        return i;
                    }
                }
                None => {
                    if t.ends_with('{') {
                        close_indent = Some(indent);
                    } else if t.ends_with(';') {
                        return i + 1;
                    }
                }
            }
            i += 1;
        }
        i
    }

    /// How many lines of attributes and comments may stand between a
    /// test-only cfg and its item before the skip gives up and ends at the
    /// cfg ([`end_of_test_item`]). Far above any real attribute stack, so it
    /// only ever bounds an unclosed one.
    const PRE_ITEM_LINES: usize = 200;

    /// The width of `line`'s leading whitespace.
    fn indent_of(line: &str) -> usize {
        line.len() - line.trim_start().len()
    }

    /// The skip triggers on exactly the test-only cfgs. A cfg that can be
    /// production must not start a skip, or it would hide a shipped site.
    #[test]
    fn only_a_test_only_cfg_starts_a_skip() {
        for test_only in [
            "#[cfg(test)]",
            "#[cfg(all(test, unix))]",
            "#[cfg(all(test, windows))]",
            "#[cfg(all(feature = \"e2e\", test))]",
            "#[cfg(all(test, not(windows)))]",
        ] {
            assert!(is_test_only_cfg(test_only), "{test_only} is test-only");
        }
        for production in [
            "#[cfg(not(test))]",
            "#[cfg(any(test, debug_assertions))]",
            "#[cfg(any(windows, test))]",
            "#[cfg(all(not(test), unix))]",
            "#[cfg(all(testing, unix))]",
            "#[cfg(target_os = \"windows\")]",
            "    #[cfg(test)]",
            "#[cfg(test)] mod tests;",
        ] {
            assert!(
                !is_test_only_cfg(production),
                "{production} can be production"
            );
        }
        // The production code after an `all(test, ..)` module is scanned,
        // and the module itself is not.
        let src = "fn a() {}\n#[cfg(all(test, unix))]\nmod t {\n    fn g() {}\n}\nfn b() {}\n";
        assert_eq!(
            production_lines(src),
            vec![(1, "fn a() {}"), (6, "fn b() {}")]
        );
    }

    /// Each of these test-only items once made the skip run PAST its end and
    /// swallow the production fn after it. Each source is the cfg, the item,
    /// then `fn prod() {}`; the production text must be exactly that last
    /// line. Every failing shape is named in one red run.
    #[test]
    fn a_test_item_never_hides_the_production_item_after_it() {
        let cases = [
            (
                "H1 LazyLock static closed by a column-0 `});`",
                "#[cfg(test)]\nstatic X: LazyLock<Vec<u8>> = LazyLock::new(|| {\n    vec![1]\n});\nfn prod() {}\n",
                5,
            ),
            (
                "H1 wrapped: the closer is indented under a wrapped head",
                "#[cfg(test)]\nstatic X: LazyLock<u8> =\n    LazyLock::new(|| {\n        1\n    });\nfn prod() {}\n",
                6,
            ),
            (
                "H2 const array whose elements carry braces",
                "#[cfg(test)]\nconst CASES: &[Case] = &[\n    Case { a: 1 },\n    Case { a: 2 },\n];\nfn prod() {}\n",
                6,
            ),
            (
                "H3 module closed by `} // mod tests`",
                "#[cfg(test)]\nmod tests {\n    fn t() {}\n} // mod tests\nfn prod() {}\n",
                5,
            ),
            (
                "H4 thread_local!( .. = { .. });",
                "#[cfg(test)]\nthread_local!(static X: Cell<u8> = {\n    Cell::new(0)\n});\nfn prod() {}\n",
                5,
            ),
            (
                "N5 a `[` inside an attribute's string literal",
                "#[cfg(test)]\n#[should_panic(expected = \"index [\")]\nfn t() {}\nfn prod() {}\n",
                4,
            ),
            (
                "L1 a `{` in a char literal on the head line",
                "#[cfg(test)]\nconst OPEN: char = '{';\nfn prod() {}\n",
                3,
            ),
            (
                "L2 a `{` in a string literal on the head line",
                "#[cfg(test)]\nconst OPEN: &str = \"{\";\nfn prod() {}\n",
                3,
            ),
            (
                "L8 a balanced head whose string holds a `{`",
                "#[cfg(test)]\nfn helper() -> &'static str { \"{\" }\nfn prod() {}\n",
                3,
            ),
            (
                "L3 a `{` in a trailing comment on the head line",
                "#[cfg(test)]\nconst X: u8 = 1; // {\nfn prod() {}\n",
                3,
            ),
            (
                "L3b a `{` in a block comment on the head line",
                "#[cfg(test)]\nconst X: u8 = 1; /* { */\nfn prod() {}\n",
                3,
            ),
            (
                "L4 a comment line holding `{` between the cfg and the item",
                "#[cfg(test)]\n// fixture {\nconst X: u8 = 1;\nfn prod() {}\n",
                4,
            ),
            (
                "L5 a multi-line raw string opened with `{`, closed indented",
                "#[cfg(test)]\nconst FIXTURE: &str = r#\"{\n    \"a\": 1\n    }\"#;\nfn prod() {}\n",
                5,
            ),
            (
                "L7 a raw-string attribute ending in a backslash",
                "#[cfg(test)]\n#[doc = r\"C:\\\"]\nfn t() {}\nfn prod() {}\n",
                4,
            ),
            (
                "L6 an attribute string literal that spans lines",
                "#[cfg(test)]\n#[doc = \"line one [\nline two\"]\nfn t() {}\nfn prod() {}\n",
                5,
            ),
            (
                "N2a a nested block comment holding `{` on the head line",
                "#[cfg(test)]\nconst X: u8 = 1; /* a /* { */ still a comment { */\nfn prod() {}\n",
                3,
            ),
            (
                "N2b raw and plain C strings, `cr\"\\\"` then `c\"{\"`",
                "#[cfg(test)]\nconst C: [&CStr; 2] = [cr\"\\\", c\"{\"];\nfn prod() {}\n",
                3,
            ),
            (
                "N2c a multi-line block comment holding `{` before the item",
                "#[cfg(test)]\n/* a {\n   b {\n*/\nconst X: u8 = 1;\nfn prod() {}\n",
                6,
            ),
            (
                "N4 a multi-line block comment before a module",
                "#[cfg(test)]\n/* note\n*/\nmod tests {\n    fn t() {}\n}\nfn prod() {}\n",
                7,
            ),
        ];
        let failures: Vec<String> = cases
            .iter()
            .filter_map(|(case, src, prod_line)| {
                let got = production_lines(src);
                (got != vec![(*prod_line, "fn prod() {}")]).then(|| format!("{case}: got {got:?}"))
            })
            .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A `/* … */`, string or attribute that opens before the item and
    /// never closes must not hide the rest of the file: the skip ends at
    /// the cfg, and every following line is production.
    #[test]
    fn an_unclosed_comment_string_or_attribute_hides_nothing() {
        let cases = [
            (
                "U1 a block comment never closed",
                "#[cfg(test)]\n/* never closed\nfn prod() {}\n",
                "/* never closed",
            ),
            (
                "U2 an attribute string never closed",
                "#[cfg(test)]\n#[doc = \"never closed\nfn prod() {}\n",
                "#[doc = \"never closed",
            ),
            (
                "U3 an attribute raw string never closed",
                "#[cfg(test)]\n#[doc = r#\"never closed\nfn prod() {}\n",
                "#[doc = r#\"never closed",
            ),
        ];
        let failures: Vec<String> = cases
            .iter()
            .filter_map(|(case, src, opener)| {
                let got = production_lines(src);
                (got != vec![(2, *opener), (3, "fn prod() {}")])
                    .then(|| format!("{case}: got {got:?}"))
            })
            .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}

#[cfg(test)]
mod console_window_guard {
    use super::source_scan::{code_only, production_lines, rs_files};
    use std::collections::HashSet;
    use std::path::PathBuf;

    /// How far below a `Command::new(` line a suppression (a
    /// `creation_flags(..)` carrying `CREATE_NO_WINDOW`, or a
    /// `no_window(&mut cmd)`-style call) still counts as covering that spawn.
    /// Generous on purpose: the builders in this crate set the flag after a
    /// run of `.arg()` calls.
    const FLAG_WINDOW: usize = 25;

    /// How far above a site a `console-ok:` marker still covers it.
    const MARKER_WINDOW: usize = 3;

    /// How many lines below a `creation_flags(` line its argument may run.
    const ARG_WINDOW: usize = 10;

    /// `CREATE_NEW_CONSOLE`: its name, and its bit.
    const CREATE_NEW_CONSOLE: &str = "CREATE_NEW_CONSOLE";
    const CREATE_NEW_CONSOLE_BIT: u64 = 0x0000_0010;

    /// `CREATE_NO_WINDOW`: its name, and its bit.
    const CREATE_NO_WINDOW: &str = "CREATE_NO_WINDOW";
    const CREATE_NO_WINDOW_BIT: u64 = 0x0800_0000;

    /// `DETACHED_PROCESS`: the child has no console at all.
    const DETACHED_PROCESS: &str = "DETACHED_PROCESS";
    const DETACHED_PROCESS_BIT: u64 = 0x0000_0008;

    /// The process-creation flag names scan 3 can judge without resolving a
    /// binding. The no-console ones are here too, so a mixed argument is plain.
    const PLAIN_FLAG_NAMES: &[&str] = &[
        "CREATE_NO_WINDOW",
        "DETACHED_PROCESS",
        "CREATE_NEW_CONSOLE",
        "CREATE_NEW_PROCESS_GROUP",
        "CREATE_SUSPENDED",
        "CREATE_UNICODE_ENVIRONMENT",
        "CREATE_BREAKAWAY_FROM_JOB",
        "CREATE_DEFAULT_ERROR_MODE",
        "BELOW_NORMAL_PRIORITY_CLASS",
        "ABOVE_NORMAL_PRIORITY_CLASS",
        "HIGH_PRIORITY_CLASS",
        "IDLE_PRIORITY_CLASS",
    ];

    /// Files scan 1 (`Command::new(`) does not apply to.
    ///
    /// `src/bin/` holds standalone CONSOLE-subsystem binaries (`qontinui_cli`,
    /// `qontinui_shim`). They already own a console, their children inherit it,
    /// and nothing flashes — the defect is specific to the GUI binary.
    /// `process_helpers.rs` is where `no_window` itself calls `Command::new`.
    ///
    /// Scan 2 (`CREATE_NEW_CONSOLE`) applies to every file: that flag opens a
    /// new window for a console binary's child as surely as for the GUI's.
    fn exempt_from_command_new_scan(rel: &str) -> bool {
        rel.starts_with("bin/") || rel == "process_helpers.rs"
    }

    /// A `console-ok:` marker on line `idx` or up to [`MARKER_WINDOW`] lines
    /// above it.
    fn marked(lines: &[(usize, &str)], idx: usize) -> bool {
        let start = idx.saturating_sub(MARKER_WINDOW);
        lines[start..=idx]
            .iter()
            .any(|(_, l)| l.contains("console-ok:"))
    }

    /// The identifier and literal tokens of `code`.
    fn tokens(code: &str) -> impl Iterator<Item = &str> {
        code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|tok| !tok.is_empty())
    }

    /// The value of an integer literal token (`0x10`, `0x0000_0010`, `16u32`,
    /// `0b1_0000`, `0o20`), or `None` when `tok` is not one.
    fn integer_literal(tok: &str) -> Option<u64> {
        if !tok.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let tok = tok.replace('_', "");
        let (digits, radix) = [
            ("0x", 16),
            ("0X", 16),
            ("0b", 2),
            ("0B", 2),
            ("0o", 8),
            ("0O", 8),
        ]
        .iter()
        .find_map(|(prefix, radix)| tok.strip_prefix(prefix).map(|rest| (rest, *radix)))
        .unwrap_or((tok.as_str(), 10));
        // Drop a type suffix (`u32`): the digits are the leading run.
        let run: String = digits.chars().take_while(|c| c.is_digit(radix)).collect();
        u64::from_str_radix(&run, radix).ok()
    }

    /// Does `expr` carry the flag `bit` — an identifier in `names`, or an
    /// integer literal with the bit set?
    fn carries(expr: &str, names: &HashSet<String>, bit: u64) -> bool {
        tokens(expr)
            .any(|tok| names.contains(tok) || integer_literal(tok).is_some_and(|v| v & bit != 0))
    }

    /// A one-line binding in `code` — `const NAME: T = EXPR;`,
    /// `let [mut] NAME = EXPR;`, or `NAME |= EXPR;` — as `(NAME, EXPR)`.
    fn binding(code: &str) -> Option<(&str, &str)> {
        let body = code.trim().strip_suffix(';')?;
        if let Some((name, expr)) = body.split_once("|=") {
            return Some((name.trim(), expr));
        }
        let decl = [
            "pub(crate) const ",
            "pub(super) const ",
            "pub const ",
            "const ",
            "static ",
            "let mut ",
            "let ",
        ]
        .iter()
        .find_map(|prefix| body.strip_prefix(prefix))?;
        let (lhs, expr) = decl.split_once('=')?;
        Some((lhs.split(':').next()?.trim(), expr))
    }

    /// `seed` (the flag's own name, when given) plus every file-local
    /// one-line binding whose value carries `bit`, followed through aliases
    /// of aliases. File-local and scope-blind.
    fn flag_names(codes: &[String], seed: Option<&str>, bit: u64) -> HashSet<String> {
        let bindings: Vec<(&str, &str)> = codes.iter().filter_map(|c| binding(c)).collect();
        let mut names: HashSet<String> = seed.map(str::to_string).into_iter().collect();
        loop {
            let before = names.len();
            for (name, expr) in &bindings {
                if !names.contains(*name) && carries(expr, &names, bit) {
                    names.insert((*name).to_string());
                }
            }
            if names.len() == before {
                return names;
            }
        }
    }

    /// The argument text of each `creation_flags(` call that starts on line
    /// `idx`, read across the following lines' code until its parentheses
    /// balance.
    fn creation_flags_args(codes: &[String], idx: usize) -> Vec<String> {
        const NEEDLE: &str = "creation_flags(";
        let line = codes[idx].as_str();
        let mut args = Vec::new();
        for (pos, _) in line.match_indices(NEEDLE) {
            let first = line.get(pos + NEEDLE.len()..).unwrap_or("");
            let rest = codes
                .iter()
                .skip(idx + 1)
                .take(ARG_WINDOW)
                .map(String::as_str);
            let mut arg = String::new();
            let mut depth = 1_usize;
            'call: for text in std::iter::once(first).chain(rest) {
                for c in text.chars() {
                    match c {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                break 'call;
                            }
                        }
                        _ => {}
                    }
                    arg.push(c);
                }
                arg.push('\n');
            }
            args.push(arg);
        }
        args
    }

    /// Scan 1: the indices of unmarked `Command::new(` lines with no
    /// suppression in the next [`FLAG_WINDOW`] lines. A suppression is a
    /// `no_window(` helper call in CODE (not a comment or a string), or a
    /// `creation_flags(..)` whose argument carries `CREATE_NO_WINDOW` — by
    /// name, by a file-local alias, or as a literal with its bit set. Any
    /// other `creation_flags` (a process group alone) REPLACES the flags
    /// without hiding the window.
    fn unsuppressed_command_new(lines: &[(usize, &str)], codes: &[String]) -> Vec<usize> {
        let no_window = flag_names(codes, Some(CREATE_NO_WINDOW), CREATE_NO_WINDOW_BIT);
        (0..codes.len())
            .filter(|&i| {
                if !codes[i].contains("Command::new(") {
                    return false;
                }
                let end = (i + FLAG_WINDOW).min(codes.len());
                let suppressed = (i..end).any(|j| {
                    codes[j].contains("no_window(")
                        || creation_flags_args(codes, j)
                            .iter()
                            .any(|arg| carries(arg, &no_window, CREATE_NO_WINDOW_BIT))
                });
                !suppressed && !marked(lines, i)
            })
            .collect()
    }

    /// Scan 3: the indices of unmarked `creation_flags(..)` lines whose
    /// argument carries neither `CREATE_NO_WINDOW` nor `DETACHED_PROCESS`
    /// (by name, by a file-local alias, or as a literal with the bit set).
    /// `creation_flags` REPLACES the command's flags, so a command built
    /// through `no_window(..)` and then handed `CREATE_NEW_PROCESS_GROUP`
    /// alone opens a window without ever naming `CREATE_NEW_CONSOLE`.
    ///
    /// Only an argument made wholly of integer literals and the process-creation
    /// flag names in [`PLAIN_FLAG_NAMES`] is judged. One naming anything else
    /// (a `flags` variable, a parameter, a call) is opaque to a line scan, so
    /// it is left alone rather than reported on a guess.
    fn flags_dropping_no_window(lines: &[(usize, &str)], codes: &[String]) -> Vec<usize> {
        let no_window = flag_names(codes, Some(CREATE_NO_WINDOW), CREATE_NO_WINDOW_BIT);
        let detached = flag_names(codes, Some(DETACHED_PROCESS), DETACHED_PROCESS_BIT);
        let plain = |arg: &str| {
            let mut toks = tokens(arg).peekable();
            toks.peek().is_some()
                && toks.all(|t| integer_literal(t).is_some() || PLAIN_FLAG_NAMES.contains(&t))
        };
        (0..codes.len())
            .filter(|&i| {
                creation_flags_args(codes, i).iter().any(|arg| {
                    plain(arg)
                        && !carries(arg, &no_window, CREATE_NO_WINDOW_BIT)
                        && !carries(arg, &detached, DETACHED_PROCESS_BIT)
                }) && !marked(lines, i)
            })
            .collect()
    }

    /// Scan 2: the indices of unmarked production lines that hand a command
    /// `CREATE_NEW_CONSOLE`, whatever built it:
    /// - any line whose code NAMES `CREATE_NEW_CONSOLE` (a call, a multi-line
    ///   `if` or `const`, a re-assignment, a renaming `use`), and
    /// - any `creation_flags(..)` whose argument carries the bit as a
    ///   literal (`0x10`, `0b1_0000`), directly or through a file-local
    ///   one-line alias.
    fn new_console_sites(lines: &[(usize, &str)], codes: &[String]) -> Vec<usize> {
        let literal_aliases = flag_names(codes, None, CREATE_NEW_CONSOLE_BIT);
        (0..codes.len())
            .filter(|&idx| {
                let named = tokens(&codes[idx]).any(|t| t == CREATE_NEW_CONSOLE);
                let by_value = creation_flags_args(codes, idx)
                    .iter()
                    .any(|arg| carries(arg, &literal_aliases, CREATE_NEW_CONSOLE_BIT));
                (named || by_value) && !marked(lines, idx)
            })
            .collect()
    }

    /// The unsuppressed, unmarked console spawn sites in one file's
    /// PRODUCTION text, as `rel:line: code`. Production text only: a spawn
    /// written inside a test item is not shipped, so it cannot flash anything
    /// on a user's machine. Both scans read each line's CODE
    /// ([`code_only`]), so a string or a comment never triggers or
    /// suppresses a site; the `console-ok:` marker is read from the raw line,
    /// because it is a comment.
    fn file_violations(rel: &str, src: &str) -> Vec<String> {
        let lines = production_lines(src);
        let codes: Vec<String> = lines.iter().map(|(_, l)| code_only(l)).collect();
        let mut hits = new_console_sites(&lines, &codes);
        hits.extend(flags_dropping_no_window(&lines, &codes));
        if !exempt_from_command_new_scan(rel) {
            hits.extend(unsuppressed_command_new(&lines, &codes));
        }
        hits.sort_unstable();
        hits.dedup();
        hits.into_iter()
            .map(|idx| {
                let (n, line) = lines[idx];
                format!("{rel}:{n}: {}", line.trim_start())
            })
            .collect()
    }

    /// Runs each `(case, rel, src, expected)` through [`file_violations`] and
    /// returns one line per case whose report differs, so a red run names
    /// every failing case at once instead of stopping at the first.
    fn mismatched(cases: &[(&str, &str, &str, &[&str])]) -> Vec<String> {
        cases
            .iter()
            .filter_map(|(case, rel, src, expected)| {
                let got = file_violations(rel, src);
                (got != *expected).then(|| format!("{case}: expected {expected:?}, got {got:?}"))
            })
            .collect()
    }

    /// The `spawn_python_with_console` shape (`mcp/shared.rs`; the override was
    /// deleted in the change that added this test, and the function renamed
    /// `spawn_python_script`): a command built through
    /// `no_window(..)` and then handed `CREATE_NEW_CONSOLE`, which REPLACES
    /// the `CREATE_NO_WINDOW` the helper set. The `Command::new(` scan never
    /// looked at it, so the override shipped a visible console window.
    #[test]
    fn a_new_console_override_is_a_violation_unless_marked() {
        let overridden = "fn spawn() -> std::io::Result<std::process::Child> {\n\
                          \x20   let mut cmd = crate::process_helpers::no_window(\"python\");\n\
                          \x20   #[cfg(target_os = \"windows\")]\n\
                          \x20   {\n\
                          \x20       cmd.creation_flags(CREATE_NEW_CONSOLE);\n\
                          \x20   }\n\
                          \x20   cmd.spawn()\n\
                          }\n";
        // A raw `Command::new(` whose flags open the console: both the spawn
        // (no `CREATE_NO_WINDOW`) and the flag line are reported.
        let raw = "fn f() {\n    let mut c = std::process::Command::new(\"x\");\n    \
                   c.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NEW_CONSOLE);\n}\n";
        // An argument that spans lines is reported where the flag is named.
        let multi_line = "fn f(c: &mut C) {\n    c.creation_flags(\n        CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP\n            \
                          | CREATE_NEW_CONSOLE,\n    );\n}\n";
        let alias =
            "const VISIBLE: u32 = 0x0000_0010;\nfn f(c: &mut C) { c.creation_flags(VISIBLE); }\n";
        let hits = [
            (
                "no_window then override",
                "mcp/shared.rs",
                overridden,
                &["mcp/shared.rs:5: cmd.creation_flags(CREATE_NEW_CONSOLE);"][..],
            ),
            (
                "raw Command::new given the console",
                "a.rs",
                raw,
                &[
                    "a.rs:2: let mut c = std::process::Command::new(\"x\");",
                    "a.rs:3: c.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NEW_CONSOLE);",
                ][..],
            ),
            (
                "hex 0x10",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0x10); }\n",
                &["a.rs:1: fn f(c: &mut C) { c.creation_flags(0x10); }"][..],
            ),
            (
                "hex 0x00000010",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0x00000010); }\n",
                &["a.rs:1: fn f(c: &mut C) { c.creation_flags(0x00000010); }"][..],
            ),
            (
                "underscored 0x0000_0010",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0x0000_0010); }\n",
                &["a.rs:1: fn f(c: &mut C) { c.creation_flags(0x0000_0010); }"][..],
            ),
            (
                "masked 0x0800_0010",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0x0800_0010); }\n",
                &["a.rs:1: fn f(c: &mut C) { c.creation_flags(0x0800_0010); }"][..],
            ),
            (
                "decimal 16",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(16u32); }\n",
                &["a.rs:1: fn f(c: &mut C) { c.creation_flags(16u32); }"][..],
            ),
            (
                "binary 0b1_0000",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0b1_0000); }\n",
                &["a.rs:1: fn f(c: &mut C) { c.creation_flags(0b1_0000); }"][..],
            ),
            (
                "octal 0o20",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0o20); }\n",
                &["a.rs:1: fn f(c: &mut C) { c.creation_flags(0o20); }"][..],
            ),
            (
                "path-qualified const",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(Threading::CREATE_NEW_CONSOLE.0); }\n",
                &["a.rs:1: fn f(c: &mut C) { c.creation_flags(Threading::CREATE_NEW_CONSOLE.0); }"][..],
            ),
            (
                "file-local literal alias",
                "a.rs",
                alias,
                &["a.rs:2: fn f(c: &mut C) { c.creation_flags(VISIBLE); }"][..],
            ),
            (
                "multi-line argument",
                "a.rs",
                multi_line,
                &["a.rs:4: | CREATE_NEW_CONSOLE,"][..],
            ),
        ];
        let failures = mismatched(&hits);
        assert!(failures.is_empty(), "{}", failures.join("\n"));

        // Not the console flag: CREATE_NO_WINDOW, a process group, wider
        // literals that merely START with `0x10`, a const named like it but
        // distinct as a token, and the name in a trailing comment. Then a
        // marked console, prose, and test code.
        let none: &[&str] = &[];
        let misses = [
            (
                "CREATE_NO_WINDOW",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0x0800_0000); }\n",
                none,
            ),
            (
                "process group",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0x0000_0200 | CREATE_NO_WINDOW); }\n",
                none,
            ),
            (
                "0x100",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0x0800_0100); }\n",
                none,
            ),
            (
                "0x1000",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0x0800_1000); }\n",
                none,
            ),
            (
                "decimal 512",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(512 | CREATE_NO_WINDOW); }\n",
                none,
            ),
            (
                "binary 0b10_0000_0000",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0b10_0000_0000 | CREATE_NO_WINDOW); }\n",
                none,
            ),
            (
                "trailing comment",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(0x0800_0000); } // not CREATE_NEW_CONSOLE\n",
                none,
            ),
            (
                "longer identifier",
                "a.rs",
                "fn f(c: &mut C) { c.creation_flags(NOT_CREATE_NEW_CONSOLE_X | CREATE_NO_WINDOW); }\n",
                none,
            ),
            (
                "marked",
                "a.rs",
                "fn f(c: &mut C) {\n    // console-ok: the operator asked for this window.\n    \
                 c.creation_flags(CREATE_NEW_CONSOLE);\n}\n",
                none,
            ),
            (
                "prose",
                "a.rs",
                "fn f() {\n    // was: c.creation_flags(CREATE_NEW_CONSOLE);\n}\n",
                none,
            ),
            (
                "test code",
                "a.rs",
                "fn f() {}\n#[cfg(test)]\nmod t {\n    fn g(c: &mut C) {\n        \
                 c.creation_flags(CREATE_NEW_CONSOLE);\n    }\n}\n",
                none,
            ),
        ];
        let failures = mismatched(&misses);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A production line that NAMES `CREATE_NEW_CONSOLE` is a site, however
    /// the value then reaches `creation_flags`: the multi-line `if` and
    /// `const` rustfmt writes, a bare re-assignment, and a renaming `use` all
    /// slip past a one-line binding follower.
    #[test]
    fn a_console_flag_named_anywhere_in_production_is_a_violation() {
        let none: &[&str] = &[];
        let cases = [
            (
                "multi-line if",
                "a.rs",
                "fn f(c: &mut C, v: bool) {\n    let flags = if v {\n        CREATE_NEW_CONSOLE\n    \
                 } else {\n        CREATE_NO_WINDOW\n    };\n    c.creation_flags(flags);\n}\n",
                &["a.rs:3: CREATE_NEW_CONSOLE"][..],
            ),
            (
                "multi-line const",
                "a.rs",
                "const FLAGS: u32 =\n    CREATE_NEW_PROCESS_GROUP | CREATE_NEW_CONSOLE;\n\
                 fn f(c: &mut C) { c.creation_flags(FLAGS); }\n",
                &["a.rs:2: CREATE_NEW_PROCESS_GROUP | CREATE_NEW_CONSOLE;"][..],
            ),
            (
                "bare assignment",
                "a.rs",
                "fn f(c: &mut C) {\n    let mut flags = 0;\n    flags = CREATE_NEW_CONSOLE;\n    \
                 c.creation_flags(flags);\n}\n",
                &["a.rs:3: flags = CREATE_NEW_CONSOLE;"][..],
            ),
            (
                "renaming use",
                "a.rs",
                "use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE as VISIBLE;\n\
                 fn f(c: &mut C) { c.creation_flags(VISIBLE); }\n",
                &["a.rs:1: use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE as VISIBLE;"]
                    [..],
            ),
            (
                "marked renaming use",
                "a.rs",
                "// console-ok: the operator's visible terminal.\n\
                 use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE as VISIBLE;\n\
                 fn f(c: &mut C) { c.creation_flags(VISIBLE); }\n",
                none,
            ),
        ];
        let failures = mismatched(&cases);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// `creation_flags` REPLACES the flags, so only one that carries
    /// `CREATE_NO_WINDOW` suppresses a `Command::new(` spawn. A process group
    /// alone still opens a console from the GUI runner.
    #[test]
    fn a_spawn_whose_flags_lack_create_no_window_is_a_violation() {
        let none: &[&str] = &[];
        let spawn = |flags: &str| {
            format!("fn f() {{\n    let mut c = std::process::Command::new(\"python\");\n    {flags}\n}}\n")
        };
        let group_only = spawn("c.creation_flags(0x0000_0200);");
        let by_name = spawn("c.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);");
        let by_literal = spawn("c.creation_flags(0x0800_0000 | 0x0000_0200);");
        let by_binary = spawn("c.creation_flags(0b1000_0000_0000_0000_0000_0000_0000);");
        let by_alias = format!(
            "const NW: u32 = 0x0800_0000;\n{}",
            spawn("c.creation_flags(NW | GROUP);")
        );
        let by_helper = spawn("pm_detect::no_window(&mut c);");
        // A `no_window(` that appears only in a comment suppresses nothing.
        let commented = spawn(
            "// TODO: build this with process_helpers::no_window(..) instead\n    c.spawn();",
        );
        // Nor does one inside a block comment or a string.
        let block_commented = spawn("/* TODO: no_window(&mut c) */ c.spawn();");
        let in_string = spawn("let _note = \"use no_window(..)\"; c.spawn();");
        let cases = [
            (
                "process group only",
                "a.rs",
                group_only.as_str(),
                &[
                    "a.rs:2: let mut c = std::process::Command::new(\"python\");",
                    "a.rs:3: c.creation_flags(0x0000_0200);",
                ][..],
            ),
            ("CREATE_NO_WINDOW by name", "a.rs", by_name.as_str(), none),
            (
                "CREATE_NO_WINDOW as a literal",
                "a.rs",
                by_literal.as_str(),
                none,
            ),
            (
                "CREATE_NO_WINDOW in binary",
                "a.rs",
                by_binary.as_str(),
                none,
            ),
            (
                "CREATE_NO_WINDOW through an alias",
                "a.rs",
                by_alias.as_str(),
                none,
            ),
            (
                "C1 no_window( only in a comment",
                "a.rs",
                commented.as_str(),
                &["a.rs:2: let mut c = std::process::Command::new(\"python\");"][..],
            ),
            (
                "C2 no_window( only in a block comment",
                "a.rs",
                block_commented.as_str(),
                &["a.rs:2: let mut c = std::process::Command::new(\"python\");"][..],
            ),
            (
                "C3 no_window( only in a string",
                "a.rs",
                in_string.as_str(),
                &["a.rs:2: let mut c = std::process::Command::new(\"python\");"][..],
            ),
            (
                "a no_window(&mut cmd) helper",
                "a.rs",
                by_helper.as_str(),
                none,
            ),
        ];
        let failures = mismatched(&cases);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// The `Command::new(` scan exempts `bin/` and this file; the console
    /// scan does not, because `CREATE_NEW_CONSOLE` opens a window from a
    /// console binary too.
    #[test]
    fn the_new_console_scan_applies_to_binaries_and_this_file() {
        let none: &[&str] = &[];
        let flag = "fn f(c: &mut C) { c.creation_flags(CREATE_NEW_CONSOLE); }\n";
        let raw = "fn f() { let _ = std::process::Command::new(\"x\"); }\n";
        let cases = [
            (
                "bin/ console flag",
                "bin/tool.rs",
                flag,
                &["bin/tool.rs:1: fn f(c: &mut C) { c.creation_flags(CREATE_NEW_CONSOLE); }"][..],
            ),
            (
                "process_helpers.rs console flag",
                "process_helpers.rs",
                flag,
                &["process_helpers.rs:1: fn f(c: &mut C) { c.creation_flags(CREATE_NEW_CONSOLE); }"]
                    [..],
            ),
            ("bin/ raw Command::new", "bin/tool.rs", raw, none),
        ];
        let failures = mismatched(&cases);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A test item in the middle of a file must hide neither the production
    /// code before it nor the code after it. The `split_once` skipper this
    /// guard used until this test was added threw away everything after the
    /// FIRST column-0 `#[cfg(test)]`, so a `#[cfg(test)]` helper fn halfway
    /// down `ai_provider/oauth_refresh.rs` hid the raw spawn below it.
    #[test]
    fn a_spawn_after_a_mid_file_test_item_is_still_scanned() {
        let src = "fn a() {}\n\
                   #[cfg(test)]\n\
                   fn helper() { let _ = std::process::Command::new(\"t\"); }\n\
                   fn prod() { let _ = std::process::Command::new(\"x\"); }\n\
                   #[cfg(all(test, unix))]\n\
                   mod unix_tests {\n\
                   \x20   fn g() { let _ = std::process::Command::new(\"u\"); }\n\
                   }\n\
                   fn prod_after() { let _ = std::process::Command::new(\"y\"); }\n";
        assert_eq!(
            file_violations("a.rs", src),
            vec![
                "a.rs:4: fn prod() { let _ = std::process::Command::new(\"x\"); }".to_string(),
                "a.rs:9: fn prod_after() { let _ = std::process::Command::new(\"y\"); }"
                    .to_string(),
            ],
            "only the two production spawns are sites; the test helper and the \
             all(test, unix) module are not"
        );
    }

    /// A `creation_flags(..)` that replaces `CREATE_NO_WINDOW` without naming
    /// `CREATE_NEW_CONSOLE` is a site (scan 3); one keeping either no-console
    /// bit, by name, alias or literal, is not. The fixtures are built with
    /// `format!` so this module's own text holds no literal call to scan.
    #[test]
    fn a_creation_flags_that_drops_no_window_is_a_site() {
        let call = |arg: &str| format!("c.{}({arg});", "creation_flags");
        let bad = format!(
            "fn f(c: &mut C) {{\n    {}\n}}\n",
            call("CREATE_NEW_PROCESS_GROUP")
        );
        assert_eq!(
            file_violations("a.rs", &bad),
            vec![format!("a.rs:2: {}", call("CREATE_NEW_PROCESS_GROUP"))]
        );
        for arg in [
            "CREATE_NO_WINDOW",
            "CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW",
            "0x0800_0000",
            "DETACHED_PROCESS",
        ] {
            let ok = format!("fn f(c: &mut C) {{ {} }}\n", call(arg));
            assert!(file_violations("a.rs", &ok).is_empty(), "{arg}");
        }
        let marked = format!(
            "fn f(c: &mut C) {{\n    // console-ok: fixture\n    {}\n}}\n",
            call("CREATE_NEW_PROCESS_GROUP")
        );
        assert!(file_violations("a.rs", &marked).is_empty());
    }

    /// Every `Command::new(` in production code must either be suppressed
    /// (`process_helpers::{no_window, tokio_no_window, …}`, or an inline
    /// `creation_flags`) or carry a `console-ok:` marker saying why a console
    /// there is fine — a non-Windows-only arm, a deliberately visible terminal,
    /// or a builder that is never spawned. And no production
    /// `creation_flags(..)` may hand a command `CREATE_NEW_CONSOLE` without
    /// the same marker, however the command was built.
    #[test]
    fn every_spawn_site_is_suppressed_or_marked_console_ok() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rs_files(&root, &mut files);
        assert!(
            files.len() > 100,
            "walked only {} files under {} — the guard scanned nothing",
            files.len(),
            root.display()
        );

        let mut violations: Vec<String> = Vec::new();

        for file in files {
            let Ok(src) = std::fs::read_to_string(&file) else {
                continue;
            };
            let rel = file
                .strip_prefix(&root)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            violations.extend(file_violations(&rel, &src));
        }

        assert!(
            violations.is_empty(),
            "un-suppressed console spawn site(s) — on Windows each of these pops a \
             console window on every call in a release build.\n\n{}\n\nFix: build the \
             command with `crate::process_helpers::no_window(..)` / `tokio_no_window(..)` \
             instead of `Command::new(..)`, and do not override its flags with \
             `CREATE_NEW_CONSOLE`. If a console there is CORRECT (a non-Windows-only \
             arm, a deliberately visible terminal, a builder that is never spawned), say \
             so with a `// console-ok: <reason>` comment on the line or just above it.",
            violations.join("\n")
        );
    }
}

/// Every production git spawn goes through [`no_window`] / [`tokio_no_window`],
/// because that is where BOTH git postures are applied: the prompt-closing env
/// and the repository-local scrub. A raw `Command::new("git")` skips both — it
/// can hang on a credential prompt, and under a `GIT_DIR` inherited from the
/// runner's launcher it reads and WRITES the launcher's repo instead of the one
/// `-C` names (`git reset --hard`, `worktree remove`, `git config --local`).
///
/// A deliberate exception carries a `git-env-ok: <reason>` marker on the line
/// or just above it. Under `src/` there is exactly one: `bin/qontinui_cli.rs`,
/// a console tool that acts on the user's OWN shell repo, where the inherited
/// environment is what the user means.
///
/// The build script is its own crate and cannot reach `no_window`, yet its git
/// spawns stamp the sha `/health` serves, and a cargo build started from a git
/// hook inherits that hook's `GIT_DIR`. So `build.rs` is read BY NAME and must
/// hold exactly one marked spawn: `build_script_git`, which scrubs the same
/// `git_posture` list.
#[cfg(test)]
mod raw_git_guard {
    use super::source_scan::{production_lines, rs_files};
    use std::path::PathBuf;

    /// How far above a raw spawn a `git-env-ok:` marker still covers it — a
    /// marker comment may run to several lines.
    const MARKER_WINDOW: usize = 6;

    /// Is this line a raw git spawn? Whitespace is removed first, so
    /// `Command::new( "git" )`, `Command::new(r"git")`, `"git.exe"` and
    /// `"git".to_string()` all count.
    fn is_raw_git_spawn(line: &str) -> bool {
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        [
            "Command::new(\"git",
            "Command::new(r\"git",
            "Command::new(r#\"git",
        ]
        .iter()
        .any(|needle| {
            compact.match_indices(needle).any(|(i, _)| {
                let rest = compact.get(i + needle.len()..).unwrap_or("");
                rest.starts_with('"')
                    || rest.starts_with(".exe\"")
                    || rest.starts_with("\"#")
                    || rest.starts_with(".exe\"#")
            })
        })
    }

    /// Returns `(unmarked, marked)`: the 1-based lines of raw git spawns in
    /// `src`'s production text without a `git-env-ok:` marker, and the count
    /// of those that carry one.
    pub(super) fn raw_git_spawns(src: &str) -> (Vec<usize>, usize) {
        let lines = production_lines(src);
        let mut unmarked = Vec::new();
        let mut marked = 0;
        for (idx, (n, line)) in lines.iter().enumerate() {
            if line.trim_start().starts_with("//") || !is_raw_git_spawn(line) {
                continue;
            }
            let start = idx.saturating_sub(MARKER_WINDOW);
            if lines[start..=idx]
                .iter()
                .any(|(_, l)| l.contains("git-env-ok:"))
            {
                marked += 1;
            } else {
                unmarked.push(*n);
            }
        }
        (unmarked, marked)
    }

    #[test]
    fn no_production_git_spawn_bypasses_the_chokepoint() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rs_files(&root, &mut files);
        assert!(
            files.len() > 100,
            "walked only {} files under {} — the guard scanned nothing",
            files.len(),
            root.display()
        );
        let mut violations = Vec::new();
        let mut marked_cli = 0;
        for file in files {
            let rel = file
                .strip_prefix(&root)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            let Ok(src) = std::fs::read_to_string(&file) else {
                continue;
            };
            let (unmarked, marked) = raw_git_spawns(&src);
            if rel == "bin/qontinui_cli.rs" {
                marked_cli = marked;
            } else if marked > 0 {
                violations.push(format!(
                    "{rel}: {marked} git-env-ok exception(s) outside the one allowlisted file"
                ));
            }
            for n in unmarked {
                violations.push(format!("{rel}:{n}"));
            }
        }
        assert_eq!(
            marked_cli, 1,
            "bin/qontinui_cli.rs must carry exactly one marked raw git spawn (git_stdout) — \
             if it moved, went away or gained a sibling, update this guard's allowlist note"
        );
        assert!(
            violations.is_empty(),
            "raw git spawn(s) that bypass process_helpers::no_window / tokio_no_window \
             (the prompt posture AND the repository-local scrub):\n{}\n\nBuild them with \
             `crate::process_helpers::no_window(\"git\")` instead. A deliberate exception \
             carries a `// git-env-ok: <reason>` comment on the line or just above it.",
            violations.join("\n")
        );
    }

    /// Production code in `build.rs` spawns git only through its one marked
    /// `build_script_git`; its `#[cfg(test)]` fixtures are not scanned.
    /// Read by name, so a build script this guard cannot read fails it rather
    /// than being skipped.
    #[test]
    fn the_build_script_spawns_git_only_through_its_scrubbing_constructor() {
        let build_rs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("build.rs");
        let src = std::fs::read_to_string(&build_rs)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", build_rs.display()));
        let (unmarked, marked) = raw_git_spawns(&src);
        assert!(
            unmarked.is_empty(),
            "raw git spawn(s) in build.rs at line(s) {unmarked:?} inherit a git hook's \
             GIT_DIR and stamp the hook repository's sha. Build them with \
             `build_script_git()`."
        );
        assert_eq!(
            marked, 1,
            "build.rs must carry exactly one marked raw git spawn (build_script_git)"
        );
    }

    /// The detector itself: a raw spawn is caught, a marked one and a test-only
    /// one are not. Without this the guard could pass by matching nothing.
    #[test]
    fn the_detector_catches_a_raw_spawn_and_honours_the_marker() {
        let raw = "fn f() {\n    let c = std::process::Command::new(\"git\");\n}\n";
        assert_eq!(raw_git_spawns(raw), (vec![2], 0));
        let marked = "fn f() {\n    // git-env-ok: user's own repo,\n    // a second line,\n    \
                      // and a third.\n    let c = Command::new(\"git\");\n}\n";
        assert_eq!(raw_git_spawns(marked), (vec![], 1));
        let test_mod = "fn f() {}\n#[cfg(test)]\nmod t { fn g() { Command::new(\"git\"); } }\n";
        assert_eq!(raw_git_spawns(test_mod), (vec![], 0));
        // A test-only helper ITEM does not hide the production code after it.
        let after_helper = "#[cfg(test)]\nfn helper() {}\nfn prod() { Command::new(\"git\"); }\n";
        assert_eq!(raw_git_spawns(after_helper), (vec![3], 0));
        // Neither does a test module in the middle of a file, of any
        // visibility — while its own raw spawns stay out of the scan.
        let mid_file = "#[cfg(test)]\npub(crate) mod support {\n    fn g() {\n        \
                        Command::new(\"git\");\n    }\n}\nfn prod() { Command::new(\"git\"); }\n";
        assert_eq!(raw_git_spawns(mid_file), (vec![7], 0));
        // A test-only `use` ends at its `;`, and an attribute between the
        // cfg and the item does not end the skip.
        let use_then_prod =
            "#[cfg(test)]\n#[allow(unused)]\nuse std::fmt;\nfn prod() { Command::new(\"git\"); }\n";
        assert_eq!(raw_git_spawns(use_then_prod), (vec![4], 0));
        // A multi-line test-only `static` ends at its `;` — the production
        // code after it is scanned.
        let static_then_prod = "#[cfg(test)]\nstatic S: Vec<u8> =\n    Vec::new();\nfn prod() { Command::new(\"git\"); }\n";
        assert_eq!(raw_git_spawns(static_then_prod), (vec![4], 0));
        // A multi-line attribute is not mistaken for the item's head.
        let multi_attr = "#[cfg(test)]\n#[expect(\n    clippy::x,\n    reason = \"r\"\n)]\nstatic S: u8 =\n    0;\nfn prod() { Command::new(\"git\"); }\n";
        assert_eq!(raw_git_spawns(multi_attr), (vec![8], 0));
        // A test-only fn whose signature spans lines ends at its closing
        // `}`, not at the first `;` in its body.
        let multi_sig = "#[cfg(test)]\nfn f(\n    a: u8,\n) {\n    let x = 1;\n    Command::new(\"git\");\n}\nfn prod() { Command::new(\"git\"); }\n";
        assert_eq!(raw_git_spawns(multi_sig), (vec![8], 0));
        // A braceless head whose initializer line carries balanced braces
        // and ends in `;` ends there.
        let struct_init = "#[cfg(test)]\nstatic S: Foo =\n    Foo { a: 1 };\nfn prod() { Command::new(\"git\"); }\n";
        assert_eq!(raw_git_spawns(struct_init), (vec![4], 0));
        for spelling in [
            "tokio::process::Command::new(\"git\")",
            "Command::new( \"git\" )",
            "Command::new(\"git.exe\")",
            "Command::new(r\"git\")",
            "Command::new(\"git\".to_string())",
        ] {
            assert_eq!(
                raw_git_spawns(&format!("fn f() {{ {spelling}; }}\n")),
                (vec![1], 0),
                "{spelling} must be caught"
            );
        }
        for not_git in ["Command::new(\"gitk\")", "Command::new(\"git-lfs\")"] {
            assert_eq!(
                raw_git_spawns(&format!("fn f() {{ {not_git}; }}\n")),
                (vec![], 0),
                "{not_git} is not git"
            );
        }
    }
}

#[cfg(test)]
mod prompt_proof_tests {
    use super::*;

    fn env_of(cmd: &std::process::Command) -> Vec<(String, Option<String>)> {
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string()),
                )
            })
            .collect()
    }

    /// The chokepoint contract: EVERY git subprocess the runner starts is
    /// prompt-proof, without any of its ~100 call sites having to remember.
    /// This is what closes `commands/new_project.rs`'s real
    /// `git push -u origin main`, whose own timeout message conceded "git may
    /// be waiting on credentials".
    #[test]
    fn no_window_git_is_prompt_proof() {
        // Both separators and the `.exe` suffix, decided identically on every
        // platform — a Linux CI run must pin the WINDOWS resolution, which is
        // where the nine recorded hangs happened.
        for program in [
            "git",
            "/usr/bin/git",
            r"C:\Program Files\Git\cmd\git.exe",
            "GIT.EXE",
        ] {
            let cmd = no_window(program);
            let envs = env_of(&cmd);
            for (k, v) in qontinui_runner_lib::git_posture::prompt_proof_git_env() {
                assert_eq!(
                    envs.iter()
                        .find(|(key, _)| *key == k)
                        .and_then(|(_, val)| val.clone())
                        .as_deref(),
                    Some(v.as_str()),
                    "{program}: {k} missing — this git child can still block on a prompt"
                );
            }
        }
    }

    /// The tokio twin, so the two constructors cannot drift.
    #[test]
    fn tokio_no_window_git_is_prompt_proof() {
        let cmd = tokio_no_window("git");
        let envs = env_of(cmd.as_std());
        for (k, v) in qontinui_runner_lib::git_posture::prompt_proof_git_env() {
            assert_eq!(
                envs.iter()
                    .find(|(key, _)| *key == k)
                    .and_then(|(_, val)| val.clone())
                    .as_deref(),
                Some(v.as_str()),
                "{k} missing on the tokio git constructor"
            );
        }
    }

    /// Scoped: a non-git program is untouched, and `git-lfs`/`gitk` are not
    /// git. Without this the constructor would stamp git config env onto every
    /// child the runner spawns.
    #[test]
    fn no_window_leaves_non_git_programs_alone() {
        for program in [
            "cmd.exe",
            "claude",
            "git-lfs",
            "gitk",
            "node",
            "/usr/bin/git-lfs",
            r"C:\Program Files\Git\cmd\gitk.exe",
            // Would have panicked under an arithmetic `len() - 4` slice: the
            // last four BYTES of this name land mid-character.
            "näh",
            "/opt/工具/gitx",
        ] {
            let cmd = no_window(program);
            assert!(
                !env_of(&cmd)
                    .iter()
                    .any(|(k, _)| k == "GIT_ASKPASS" || k == "GIT_TERMINAL_PROMPT"),
                "{program} must not receive the git posture"
            );
        }
    }

    /// The same chokepoint scrubs the REPOSITORY-LOCAL git environment: every
    /// `REPO_LOCAL_GIT_ENV` name is REMOVED on the command (`get_envs` reports a
    /// removal as `None`), so a `GIT_DIR` inherited from whoever launched the
    /// runner never reaches a git child — while command-scope config
    /// (`GIT_CONFIG_PARAMETERS` / `GIT_CONFIG_COUNT`) is left alone, because an
    /// env-injected `safe.directory` or credential helper rides on it.
    fn assert_repo_local_scrubbed(envs: &[(String, Option<String>)], what: &str) {
        for var in qontinui_runner_lib::git_posture::REPO_LOCAL_GIT_ENV {
            assert!(
                envs.iter().any(|(k, v)| k == var && v.is_none()),
                "{what}: {var} must be removed so an inherited value never reaches git; envs: {envs:?}"
            );
        }
        for var in qontinui_runner_lib::git_posture::COMMAND_SCOPE_GIT_CONFIG_ENV {
            assert!(
                !envs.iter().any(|(k, _)| k == var),
                "{what}: {var} is command-scope config and must not be touched; envs: {envs:?}"
            );
        }
    }

    #[test]
    fn no_window_git_scrubs_the_repo_local_env() {
        for program in [
            "git",
            "/usr/bin/git",
            r"C:\Program Files\Git\cmd\git.exe",
            "GIT.EXE",
        ] {
            assert_repo_local_scrubbed(&env_of(&no_window(program)), program);
        }
    }

    #[test]
    fn tokio_no_window_git_scrubs_the_repo_local_env() {
        let cmd = tokio_no_window("git");
        assert_repo_local_scrubbed(&env_of(cmd.as_std()), "tokio_no_window(git)");
    }

    /// Scoped like the prompt posture: a non-git child keeps whatever
    /// repository env it inherited (a `claude` session the runner launches is
    /// a different question, out of this chokepoint's scope).
    #[test]
    fn no_window_does_not_scrub_non_git_programs() {
        for program in ["cmd.exe", "claude", "git-lfs", "node"] {
            assert!(
                !env_of(&no_window(program))
                    .iter()
                    .any(|(k, _)| k == "GIT_DIR"),
                "{program} must not have GIT_DIR touched"
            );
        }
    }

    /// A caller that DELIBERATELY points git elsewhere still can: an explicit
    /// `.env` after construction wins over the construction-time removal.
    #[test]
    fn an_explicit_env_after_construction_wins_over_the_scrub() {
        let mut cmd = no_window("git");
        cmd.env("GIT_INDEX_FILE", "/tmp/alt-index");
        assert!(
            env_of(&cmd)
                .iter()
                .any(|(k, v)| k == "GIT_INDEX_FILE" && v.as_deref() == Some("/tmp/alt-index")),
            "a later explicit GIT_INDEX_FILE must survive"
        );
    }

    /// The prompt-proof subset is DERIVED from the one posture, never restated:
    /// it is exactly the non-`GIT_CONFIG_*` entries, so a new prompt switch
    /// added to `non_interactive_git_env` reaches this chokepoint for free.
    #[test]
    fn prompt_proof_subset_is_derived_from_the_one_posture() {
        let full = qontinui_runner_lib::git_posture::non_interactive_git_env();
        let subset = qontinui_runner_lib::git_posture::prompt_proof_git_env();
        let expected: Vec<_> = full
            .into_iter()
            .filter(|(k, _)| !k.starts_with("GIT_CONFIG_"))
            .collect();
        assert_eq!(subset, expected);
        assert!(
            subset.iter().any(|(k, _)| k == "GIT_ASKPASS")
                && subset.iter().any(|(k, _)| k == "GIT_TERMINAL_PROMPT")
                && subset.iter().any(|(k, _)| k == "GCM_INTERACTIVE"),
            "all three prompt layers must survive the filter"
        );
    }
}
