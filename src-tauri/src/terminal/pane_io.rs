//! `PaneIo` — the byte-source seam beneath a terminal pane.
//!
//! Everything downstream of `TerminalSession::spawn`'s reader thread consumes
//! `&[u8]` only — grid, scrollback ring, visibility tiering, the emission gate,
//! auto-response, the transcript watcher. The one place the runner assumed
//! those bytes come from a *local PTY* was the spawn function itself, which
//! held the `portable_pty` triple (reader / writer / master) plus the child it
//! waits on and kills. This module names that assumption once, behind a trait,
//! so a pane whose bytes arrive from another machine can slot in later without
//! the session layer learning a second byte source.
//!
//! [`LocalPty`] is the only implementation. Phase 1 of plan
//! `2026-08-31-remote-session-tabs-in-runner-terminal` is deliberately a
//! zero-behaviour-change refactor: the existing Rust suite is the regression
//! gate, and every error string a caller could observe is the one the inline
//! code produced before.
//!
//! # What the trait carries on purpose
//!
//! Two members are not obvious from the local case. The plan's vet added them
//! because a later `Remote` impl cannot add them without widening the interface
//! every intervening phase was built on:
//!
//! - [`PaneIo::set_paused`] — the backpressure affordance. The runner's flow
//!   control gates *emission* and never pauses reads (`EmissionGate` in
//!   `session.rs`, plan `2026-07-22-runner-pty-flow-control-emission-gating`);
//!   a local PTY needs nothing more, so [`LocalPty`] treats it as a no-op. A
//!   remote pane adds a second hop with a buffer the local gate cannot see, and
//!   this is the member that lets the gate reach across it. It is NOT a licence
//!   to import tmux-style source pausing — one regime, one invariant.
//! - [`PaneIo::credential_scrub`] — the credential-scrub obligation, made
//!   explicit. See below.
//!
//! # The credential-scrub obligation
//!
//! The PTY seam strips [`super::CREDENTIAL_VALUE_ENV_VARS`] out of the child
//! environment via [`super::scrub_credential_env_pty`], which is bound to
//! `portable_pty::CommandBuilder`. A remote pane builds no `CommandBuilder`, so
//! it inherits no scrub by construction — and the environment it would need to
//! scrub lives on another machine. The trait therefore carries the obligation in
//! two forms:
//!
//! 1. **By type, for the local impl.** [`LocalPty`] can only be spawned from a
//!    [`ScrubbedCommand`], and the ONLY constructor of that type runs the scrub.
//!    No spawn path can reach `spawn_command` with an unscrubbed builder — even
//!    one that skipped `TerminalSession::finalize_child_env`, which remains the
//!    production env tail and keeps its own (earlier) call to the same scrub.
//! 2. **By declaration, for every impl.** [`PaneIo::credential_scrub`] has no
//!    default, so an implementation must state how it discharged the
//!    obligation, and a reviewer can read the answer off the type.
//!
//! Both forms read the ONE name list in `terminal/mod.rs`; nothing here restates
//! it.

use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtyPair, PtySize};

/// How a [`PaneIo`] implementation discharged the credential-scrub obligation
/// described in the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CredentialScrub {
    /// The child's environment was assembled in THIS process and passed
    /// through [`super::scrub_credential_env_pty`] before the child was
    /// spawned — witnessed by [`ScrubbedCommand`].
    InProcessEnv,
    /// The implementation launches no child and hands no environment to
    /// anything. Only an in-memory double can honestly answer this.
    NoChildEnv,
    /// The child's environment was assembled in THIS process and passed
    /// through [`super::scrub_credential_env_pty`] — witnessed by
    /// [`ScrubbedCommand`] — and then shipped, complete, to an OUT-OF-PROCESS
    /// PTY holder that spawns the child with exactly that environment and
    /// nothing else (`qontinui-pty-holder` clears its own environment first).
    /// [`ScrubbedCommand::to_holder_spec`] is the only constructor of a holder
    /// spec from a runner command, so the proof travels in the type (plan
    /// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// D6 as resolved 2026-09-27). `DaemonPaneIo` answers this.
    ScrubbedOutOfProcess,
}

/// What a pane whose child lives in an out-of-process PTY holder can say about
/// that holder — the facts a HANDOFF close needs (plan
/// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
/// D2/D4). [`PaneIo::holder_handoff`] answers `None` for a pane whose process
/// lives in this runner (a `LocalPty`), which a handoff close therefore kills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderHandoff {
    /// The holder serving the pane now.
    pub holder_pid: u32,
    /// The pane's child, in the holder's pid namespace.
    pub child_pid: u32,
    /// Whether the holder TOOK this pane's `detach` frame within its budget.
    /// `false` before any release, and after a release whose frame the holder
    /// did not take (the connection was ended instead, which the holder also
    /// reads as a detach — but an unanswering holder cannot be confirmed to
    /// have kept its child).
    pub detach_confirmed: bool,
}

/// How a pane's PTY holder was lost ([`PaneIo::holder_loss`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolderLoss {
    /// The holder is gone: dead with its lock released, or ended (its child
    /// killed through it, or the verified holder terminated) after it stopped
    /// answering. Its `claude` has lost its terminal.
    Ended,
    /// The holder stopped answering and NEITHER its `kill` nor terminating it
    /// landed: it — and the `claude` it hosts — may still be alive, merely
    /// unreachable. Never relaunched automatically; the operator is told.
    Unreachable,
}

/// A byte source and sink for one terminal pane.
///
/// Constructed once, inside `TerminalSession::spawn`, and shared with the
/// reader and waiter threads. Every method takes `&self` because the
/// implementation owns whatever locking its handles need — the session layer
/// never sees a PTY master, a child handle, or a socket.
///
/// The `String` error type is the session layer's own, so the seam adds no
/// conversion at the call sites it replaced.
pub trait PaneIo: Send + Sync {
    /// A blocking reader over the pane's output. Called once per session;
    /// the reader thread owns the result for the session's life.
    fn reader(&self) -> Result<Box<dyn Read + Send>, String>;

    /// A writer into the pane's input. Called once per session.
    fn writer(&self) -> Result<Box<dyn Write + Send>, String>;

    /// Whether a write can wait for the program to read. Typed text then goes
    /// through a queue ([`super::typed_input`]); otherwise it is written at once,
    /// and its sender hears of a failure.
    fn writer_can_block(&self) -> bool {
        true
    }

    /// Name the producer ([`crate::terminal::session::PtyWriteCaller::tag`])
    /// of the write the session funnel is about to make through this pane's
    /// writer. Called by `TerminalSession::write` under the writer lock, just
    /// before the bytes, so the tag is the one of the write that follows. A
    /// pane that relays input off-box stamps it onto the frame as `writer`
    /// (plan `2026-10-28-one-session-lifecycle-authority`, Phase 16 (c) step
    /// 4) — diagnostic only, never authority. Local panes ignore it.
    fn note_writer(&self, _tag: &str) {}

    /// Tell the source its viewport is now `cols` × `rows`.
    fn resize(&self, cols: u16, rows: u16) -> Result<(), String>;

    /// Block until the pane's process ends and return its exit code.
    ///
    /// Called from the waiter thread, at most once. Returns
    /// `portable_pty::ExitStatus::exit_code()` verbatim, widened to `i32`
    /// (plan `2026-08-27-operator-touch-observation-runner-emitter` §2b). That
    /// recovers genuine non-zero shell exit codes — `127` command-not-found,
    /// `126` not-executable, `2` misuse, an explicit `exit N` — which a prior
    /// `success()`-only mapping flattened to a bare `0`/`1`.
    ///
    /// ⚠️ This does **not** distinguish a crash from a signal: `ExitStatus`
    /// offers no typed signal accessor (only `success()`/`exit_code()`; the
    /// signal name surfaces solely through its `Display` text), and on
    /// unix `From<std::process::ExitStatus>` maps a signalled process through
    /// `status.code().unwrap_or(1)` — SIGKILL and SIGTERM both arrive as
    /// `exit_code() == 1`, identically to an ordinary `exit 1`. A caller may
    /// read a non-zero code as "genuine non-zero exit, cause otherwise
    /// unknown" and no richer than that; no field derived from it may imply
    /// signal attribution.
    fn wait(&self) -> Result<i32, String>;

    /// Terminate the pane's process tree, spending at most `budget` on any
    /// blocking step. `Err` means the kill could not be confirmed inside the
    /// budget — the caller logs it and carries on with teardown.
    fn kill(&self, budget: Duration) -> Result<(), String>;

    /// Backpressure affordance: ask the source to hold (`true`) or resume
    /// (`false`) production. See the module docs for why a local PTY is a
    /// no-op here.
    fn set_paused(&self, paused: bool) -> Result<(), String>;

    /// The OS pid of the pane's process, when there is one in THIS process's
    /// pid namespace.
    fn pid(&self) -> Option<u32>;

    /// The pid the runner's own crash-safety reaping (the Windows
    /// `KILL_ON_JOB_CLOSE` Job Object, `TerminalSession::spawn_with_io`) may
    /// enroll — by default [`Self::pid`]. A pane whose child is owned by an
    /// out-of-process holder answers `None`: enrolling it would end the child
    /// exactly when the runner exits, the event the holder exists to survive,
    /// and reaping is the holder's job (plan
    /// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`, D8).
    fn job_enroll_pid(&self) -> Option<u32> {
        self.pid()
    }

    /// Whether `WireFlow` should pause this source while NO pane renders the
    /// terminal (the `Unwatched` tier). True by default — a remote pane's
    /// state is tracked on its target, so nothing here needs the bytes. A pane
    /// whose state tracking (grid, auto-response, needs-input) happens in THIS
    /// runner answers `false`: pausing it would starve those readers. Only
    /// the emission gate's backpressure is projected onto such a source.
    fn unwatched_pauses_source(&self) -> bool {
        true
    }

    /// Whether — and how — the pane ended because the process OWNING its PTY
    /// was lost: an out-of-process holder that died, or had to be ended,
    /// without reporting its child's exit. `None` for a child exit, a close
    /// that killed it, a detach, and an incompatible holder left running.
    /// Read by the waiter thread after [`Self::wait`] returns: a lost holder's
    /// session is relaunched with `--resume`, or — when its `claude` may still
    /// be alive — surfaced to the operator instead (plan
    /// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// Phase 6 — tier 2, for when tier 1 itself dies). `None` for every pane
    /// whose PTY lives in this process: when that owner dies, so does the
    /// runner reading this.
    fn holder_loss(&self) -> Option<HolderLoss> {
        None
    }

    /// How this implementation discharged the credential-scrub obligation.
    fn credential_scrub(&self) -> CredentialScrub;

    /// The out-of-process holder this pane's child lives in, while there is a
    /// live one to hand off — `None` for an in-process pane, and for a holder
    /// pane whose child has already exited or whose holder is gone. See
    /// [`HolderHandoff`].
    fn holder_handoff(&self) -> Option<HolderHandoff> {
        None
    }

    /// Close the underlying handles so a reader blocked in `read()` unblocks.
    /// Bounded by `budget`; `Err` means the handles could not be reached in
    /// time and will be released by process exit instead.
    fn release(&self, budget: Duration) -> Result<(), String>;
}

/// A `CommandBuilder` that has been through [`super::scrub_credential_env_pty`].
///
/// The only way to obtain one is [`ScrubbedCommand::seal`], which runs the
/// scrub — so [`LocalPty::spawn`], which takes only this type, cannot be handed
/// an unscrubbed environment. `env_remove` is idempotent, so a builder that
/// `finalize_child_env` already scrubbed is unchanged by sealing.
pub struct ScrubbedCommand(CommandBuilder);

impl ScrubbedCommand {
    /// Run the credential scrub and witness it in the type.
    pub fn seal(mut cmd: CommandBuilder) -> Self {
        super::scrub_credential_env_pty(&mut cmd);
        Self(cmd)
    }

    /// The sealed builder, for assertions.
    #[cfg(test)]
    pub(crate) fn as_command(&self) -> &CommandBuilder {
        &self.0
    }

    /// The child spec an out-of-process PTY holder runs this command from
    /// (plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// D6 as resolved 2026-09-27: "the holder's spawn path builds its child
    /// through `ScrubbedCommand::seal` — the proof travels in the type"). This
    /// is the ONLY constructor of a holder spec from a runner command, so a
    /// holder child's environment is always one that went through the scrub;
    /// the holder clears its own environment and sets exactly these pairs.
    ///
    /// argv and cwd are copied as OS strings. The environment is copied
    /// through `CommandBuilder::iter_full_env_as_str`, the builder's only
    /// whole-environment iterator, which SKIPS any variable whose name or
    /// value is not valid UTF-8 — such a variable does not reach a holder pane
    /// (it does reach a `LocalPty` one). Ring size and exit linger are left at
    /// the holder's defaults.
    pub(crate) fn to_holder_spec(
        &self,
        cols: u16,
        rows: u16,
    ) -> qontinui_pty_holder::spec::ChildSpec {
        let b = &self.0;
        let mut spec = qontinui_pty_holder::spec::ChildSpec::new(if b.is_default_prog() {
            Vec::new()
        } else {
            b.get_argv().clone()
        });
        spec.cwd = b.get_cwd().cloned();
        spec.env = b
            .iter_full_env_as_str()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        spec.cols = cols.max(1);
        spec.rows = rows.max(1);
        spec
    }
}

/// A PTY pair that has been opened but not yet given a child.
///
/// Two steps rather than one because `TerminalSession::spawn` opens the PTY
/// BEFORE it assembles the child environment (identity seam, install
/// intercept, account pin), so an `openpty` failure leaves none of that
/// side-effecting work behind. Keeping the order keeps the behaviour.
pub struct OpenedPty {
    label: String,
    pair: PtyPair,
}

impl OpenedPty {
    /// Spawn `cmd` on the slave side and hand back the live pane.
    pub fn spawn(self, cmd: ScrubbedCommand) -> Result<LocalPty, String> {
        let OpenedPty { label, pair } = self;
        let child = pair
            .slave
            .spawn_command(cmd.0)
            .map_err(|e| format!("Failed to spawn shell: {}", e))?;
        let pid = child.process_id();
        // Our own handle on the root, taken while the child is certainly
        // alive and ours: while it is open the pid cannot be reused, so the
        // tree kill below is about THIS process however late it runs. A
        // failed duplicate degrades to the child's own handle at kill time.
        #[cfg(windows)]
        let root = child.as_raw_handle().and_then(|raw| {
            // SAFETY: `child` is owned right here and alive for this call, so
            // its process handle is open for the duration of the borrow.
            let borrowed = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(raw) };
            qontinui_runner_win32::process_tree::OwnedProcess::duplicate(borrowed)
                .inspect_err(|e| {
                    tracing::warn!(
                        terminal_id = %label,
                        error = %e,
                        "could not duplicate the pane's process handle; the close-time \
                         tree kill will fall back to the child's own handle"
                    )
                })
                .ok()
        });
        // `pair.slave` drops here, after the child holds its own copy of the
        // slave side, so the master sees EOF once the child exits.
        Ok(LocalPty {
            label,
            pid,
            #[cfg(windows)]
            root,
            input_ended: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            open: Mutex::default(),
            master: Mutex::new(Some(pair.master)),
            child: Mutex::new(Some(child)),
        })
    }
}

/// Why a program cannot be exec'd, as the exec seam's own predicate reports it.
///
/// Typed rather than read back out of an error string: `portable-pty`'s
/// spawn failure is an `anyhow` message with no errno to downcast, so the
/// fault is taken from [`probe_launchable`] — the SAME predicate the seam
/// applies — and carried beside the text every caller already reads (plan
/// `2026-09-30-a-gate-continuation-is-claimed-before-the-resource-guard-and-the-claude-cli-check`, D2/D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecFault {
    /// `ENOENT` — the file (or a symlink's target) does not exist. On Windows,
    /// any resolved path that is not a file.
    NotFound,
    /// `EACCES` — the file exists and is not executable (an npm reinstall
    /// that has not yet set the mode bit), or it is a directory.
    PermissionDenied,
    /// Any other errno, kept verbatim.
    Errno(i32),
}

impl ExecFault {
    /// The fault behind an `io::Error` from an exec attempt or an `access(2)`
    /// probe. The raw errno wins on unix so `EPERM` is not relabelled `eacces`.
    pub(crate) fn from_io(e: &std::io::Error) -> Self {
        #[cfg(unix)]
        if let Some(errno) = e.raw_os_error() {
            return match errno {
                libc::ENOENT => ExecFault::NotFound,
                libc::EACCES => ExecFault::PermissionDenied,
                other => ExecFault::Errno(other),
            };
        }
        match e.kind() {
            std::io::ErrorKind::NotFound => ExecFault::NotFound,
            std::io::ErrorKind::PermissionDenied => ExecFault::PermissionDenied,
            _ => ExecFault::Errno(e.raw_os_error().unwrap_or(-1)),
        }
    }

    /// The stamp detail word: `enoent` | `eacces` | `errno_<n>`.
    pub(crate) fn wire(&self) -> String {
        match self {
            ExecFault::NotFound => "enoent".to_string(),
            ExecFault::PermissionDenied => "eacces".to_string(),
            ExecFault::Errno(n) => format!("errno_{n}"),
        }
    }
}

/// Can `program` be exec'd directly? The exec seam's own predicate, so a
/// pre-spawn check and the spawn cannot disagree about which file is launchable.
///
/// - **Unix:** `access(program, X_OK)` — the call `portable-pty`'s
///   `CommandBuilder::search_path` makes for an absolute program before it
///   bails with *"Unable to spawn … because it doesn't exist on the filesystem
///   or is not executable"*. It follows symlinks, so a dangling symlink reads
///   as [`ExecFault::NotFound`]. A directory passes `access(X_OK)` but
///   `execve` refuses it, so it is reported as [`ExecFault::PermissionDenied`]
///   (the exec's own EACCES).
/// - **Windows:** `Path::is_file()`. `CreateProcessW` is the seam there, and the
///   callers only hand it `.exe`/`.com` candidates (`resolve_claude_bin`).
///
/// A relative program is probed relative to the process cwd, which is almost
/// never what a caller means — callers probe ABSOLUTE paths only.
pub(crate) fn probe_launchable(program: &std::path::Path) -> Result<(), ExecFault> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c_path) = std::ffi::CString::new(program.as_os_str().as_bytes()) else {
            // An interior NUL cannot name a file at all.
            return Err(ExecFault::NotFound);
        };
        // SAFETY: `c_path` is a valid NUL-terminated C string that outlives
        // the call; `access` only reads it.
        if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } != 0 {
            return Err(ExecFault::from_io(&std::io::Error::last_os_error()));
        }
        // `access(X_OK)` passes a searchable DIRECTORY too, which `execve`
        // then refuses with EACCES.
        if program.is_dir() {
            return Err(ExecFault::PermissionDenied);
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        if program.is_file() {
            Ok(())
        } else {
            Err(ExecFault::NotFound)
        }
    }
}

/// The local `portable_pty` implementation of [`PaneIo`].
pub struct LocalPty {
    /// Terminal id, for tracing fields only.
    label: String,
    pid: Option<u32>,
    /// A handle on the pane's root process, held for the pane's life: the
    /// identity [`PaneIo::kill`]'s in-process tree termination is rooted at.
    #[cfg(windows)]
    root: Option<qontinui_runner_win32::process_tree::OwnedProcess>,
    /// Nobody reads the pane's input any more ([`end_input`]).
    input_ended: Arc<AtomicBool>,
    /// Kept while the pane is open: dropping them ends its [`PtyOutput`]s.
    #[cfg(target_os = "linux")]
    open: Mutex<Vec<UnixStream>>,
    /// `None` once [`PaneIo::release`] has dropped the OS handle.
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    /// `None` once the waiter thread has taken it via [`PaneIo::wait`].
    child: Mutex<Option<Box<dyn Child + Send + Sync>>>,
}

impl LocalPty {
    /// Open a PTY of the given size. `label` is the terminal id, used only to
    /// attribute log lines.
    pub fn open(label: &str, cols: u16, rows: u16) -> Result<OpenedPty, String> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("Failed to open PTY: {}", e))?;
        Ok(OpenedPty {
            label: label.to_string(),
            pair,
        })
    }
}

/// The most the pane's writer hands the OS at once. Less than an empty terminal
/// takes without anybody reading, so a write that [`end_input`] has set free is
/// not stuck again.
const INPUT_PIECE: usize = 4096;

/// The pane's input. A program that does not read blocks a write into it, and
/// neither its end nor a closed terminal ends that write by itself.
struct PtyInput {
    writer: Box<dyn Write + Send>,
    ended: Arc<AtomicBool>,
}

impl Write for PtyInput {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.ended.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "nobody reads this terminal's input any more",
            ));
        }
        self.writer.write(&data[..data.len().min(INPUT_PIECE)])
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

/// The pane's output. Its reader has a descriptor of its own for the terminal, and
/// a program in the background can keep the other side open without a word. On
/// Linux a read would then outlast the closed pane, so it also waits for the close.
#[cfg(target_os = "linux")]
struct PtyOutput {
    reader: Box<dyn Read + Send>,
    terminal: OwnedFd,
    /// Hangs up when the pane is closed.
    closed: UnixStream,
}

#[cfg(target_os = "linux")]
impl Read for PtyOutput {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut fds = [self.terminal.as_raw_fd(), self.closed.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        // SAFETY: both descriptors are open while `self` is borrowed, and `fds`
        // is as long as the call is told.
        while unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        // What the terminal still has comes before the close.
        if fds[0].revents == 0 {
            return Ok(0);
        }
        self.reader.read(buf)
    }
}

/// Nobody reads the input of the pane behind `master` any more: end a write that
/// is blocked on it, and refuse the next. Linux keeps such a write blocked even
/// when the program is gone, until the input is emptied from the program's side.
fn end_input(ended: &AtomicBool, master: Option<&(dyn MasterPty + Send)>) {
    ended.store(true, Ordering::SeqCst);
    #[cfg(target_os = "linux")]
    if let Some(fd) = master.and_then(|m| m.as_raw_fd()) {
        // SAFETY: `fd` stays open while `master` is borrowed; `peer` is a
        // descriptor of our own, closed right here.
        unsafe {
            let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
            let peer = libc::ioctl(fd, libc::TIOCGPTPEER, flags);
            if peer >= 0 {
                libc::tcflush(peer, libc::TCIFLUSH);
                libc::close(peer);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = master;
}

impl PaneIo for LocalPty {
    fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
        let master = self
            .master
            .lock()
            .map_err(|e| format!("Master lock poisoned: {}", e))?;
        let Some(m) = master.as_ref() else {
            return Err("PTY master already released".to_string());
        };
        let reader = m
            .try_clone_reader()
            .map_err(|e| format!("Failed to clone PTY reader: {}", e))?;
        #[cfg(target_os = "linux")]
        if let Some(fd) = m.as_raw_fd() {
            // SAFETY: `fd` stays open while `master` is locked.
            let terminal = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned();
            let (terminal, (open, closed)) = terminal
                .and_then(|t| Ok((t, UnixStream::pair()?)))
                .map_err(|e| format!("Failed to clone PTY reader: {}", e))?;
            self.open
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(open);
            return Ok(Box::new(PtyOutput {
                reader,
                terminal,
                closed,
            }));
        }
        Ok(reader)
    }

    fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
        let master = self
            .master
            .lock()
            .map_err(|e| format!("Master lock poisoned: {}", e))?;
        match master.as_ref() {
            Some(m) => Ok(Box::new(PtyInput {
                writer: m
                    .take_writer()
                    .map_err(|e| format!("Failed to take PTY writer: {}", e))?,
                ended: Arc::clone(&self.input_ended),
            })),
            None => Err("PTY master already released".to_string()),
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let master = self
            .master
            .lock()
            .map_err(|e| format!("Master lock poisoned: {}", e))?;
        // A released master resizes to nothing, successfully — the same
        // answer the old no-op placeholder gave after close.
        let Some(m) = master.as_ref() else {
            return Ok(());
        };
        m.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("Failed to resize PTY: {}", e))
    }

    fn wait(&self) -> Result<i32, String> {
        // Take the child OUT of the lock before blocking on it, so a
        // concurrent `pid()`/`kill()` never queues behind a wait that lasts
        // the session's whole life.
        let child = self
            .child
            .lock()
            .map_err(|e| format!("Child lock poisoned: {}", e))?
            .take();
        let Some(mut child) = child else {
            return Err("child already waited on".to_string());
        };
        let status = child.wait().map_err(|e| e.to_string())?;
        let master = self.master.lock().unwrap_or_else(|e| e.into_inner());
        end_input(&self.input_ended, master.as_deref());
        drop(master);
        // Recover the real code (plan
        // 2026-08-27-operator-touch-observation-runner-emitter §2b) instead of
        // flattening every non-zero exit to a bare `1` — see the trait doc for
        // what this can and cannot distinguish.
        Ok(status.exit_code() as i32)
    }

    fn kill(&self, budget: Duration) -> Result<(), String> {
        let Some(pid) = self.pid else {
            return Ok(());
        };
        // The WHOLE tree is correct here: this is the terminal's OWN shell
        // and whatever it spawned, and leaving that tree behind is precisely
        // the process leak this call exists to prevent. It is categorically
        // different from a tree kill of the runner's own PID.
        //
        // In-process (Toolhelp walk + TerminateProcess), never `taskkill`: a
        // close must not need a process creation, because on a box where
        // `CreateProcessW` is slow that one spawn made closing a terminal take
        // 62.7 s (plan
        // `2026-10-19-served-corpus-probe-budget-excludes-process-creation`,
        // Phase 3). `budget` caps the walk's passes.
        #[cfg(target_os = "windows")]
        {
            use qontinui_runner_win32::process_tree::{terminate_tree_of, OwnedProcess};
            let _span =
                tracing::debug_span!("terminal_close.kill", terminal_id = %self.label).entered();
            let fallback;
            let root = match &self.root {
                Some(r) => r,
                None => {
                    // The child's own handle, while the waiter has not taken
                    // it — duplicated UNDER the lock, so the `Child` (and its
                    // handle) cannot be dropped mid-call; else the bare pid,
                    // only reached when the duplicate at spawn failed.
                    let from_child = self.child.lock().ok().and_then(|c| {
                        let raw = c.as_ref()?.as_raw_handle()?;
                        // SAFETY: the guard `c` keeps the `Child`, and so its
                        // process handle, alive for this whole call.
                        let borrowed =
                            unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(raw) };
                        OwnedProcess::duplicate(borrowed).ok()
                    });
                    fallback = match from_child {
                        Some(p) => p,
                        None => OwnedProcess::open(pid).map_err(|e| {
                            format!("pid {pid}: cannot open the pane's process: {e}")
                        })?,
                    };
                    &fallback
                }
            };
            match terminate_tree_of(root, pid, budget) {
                Ok(report) if report.budget_spent => Err(format!(
                    "tree kill of pid {pid} exceeded its {budget:?} budget after {} pass(es); \
                     killed {:?}",
                    report.passes, report.killed
                )),
                Ok(report) => {
                    tracing::debug!(
                        terminal_id = %self.label,
                        pid,
                        killed = ?report.killed,
                        root_exited = report.root_exited,
                        passes = report.passes,
                        recheck_snapshot_failed = report.recheck_snapshot_failed,
                        "pane process tree terminated in-process"
                    );
                    Ok(())
                }
                Err(e) => Err(format!("tree kill of pid {pid} failed: {e}")),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = budget;
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
            Ok(())
        }
    }

    fn set_paused(&self, _paused: bool) -> Result<(), String> {
        // Local flow control gates emission and never pauses reads; there is
        // nothing upstream of a local PTY to hold.
        Ok(())
    }

    fn pid(&self) -> Option<u32> {
        self.pid
    }

    fn credential_scrub(&self) -> CredentialScrub {
        CredentialScrub::InProcessEnv
    }

    fn release(&self, budget: Duration) -> Result<(), String> {
        // On Windows, dropping the master closes the OS pipe and ends a blocked
        // `read()`. On Linux the reader has its own descriptor, and dropping
        // `open` ends it. Bounded: a lock held by a thread
        // blocked on a full PTY must not park a shutdown past its slice.
        match crate::safe_lock::lock_with_deadline(&self.master, "terminal master pty", budget) {
            Some(mut master) => {
                end_input(&self.input_ended, master.as_deref());
                drop(master.take());
                #[cfg(target_os = "linux")]
                self.open.lock().unwrap_or_else(|e| e.into_inner()).clear();
                Ok(())
            }
            None => Err(format!(
                "Could not acquire the master-PTY lock for {} within the shutdown budget",
                self.label
            )),
        }
    }
}

/// An inert [`PaneIo`] for session fixtures that never spawn threads: the
/// reader is empty, the writer is a sink, everything else succeeds.
#[cfg(test)]
pub(crate) struct InertPaneIo;

#[cfg(test)]
impl PaneIo for InertPaneIo {
    fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
        Ok(Box::new(std::io::empty()))
    }
    fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
        Ok(Box::new(std::io::sink()))
    }
    fn resize(&self, _cols: u16, _rows: u16) -> Result<(), String> {
        Ok(())
    }
    fn wait(&self) -> Result<i32, String> {
        Ok(0)
    }
    fn kill(&self, _budget: Duration) -> Result<(), String> {
        Ok(())
    }
    fn set_paused(&self, _paused: bool) -> Result<(), String> {
        Ok(())
    }
    fn pid(&self) -> Option<u32> {
        None
    }
    fn credential_scrub(&self) -> CredentialScrub {
        CredentialScrub::NoChildEnv
    }
    fn release(&self, _budget: Duration) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    #[cfg(target_os = "linux")]
    use std::sync::mpsc::RecvTimeoutError;

    /// A scripted, in-memory [`PaneIo`]: output is a fixed byte script, input
    /// lands in a shared buffer, and every control call is recorded. Proves
    /// the seam is complete — a consumer written against the trait needs no
    /// PTY to drive a full read → write → resize → pause → wait → release
    /// lifecycle.
    struct ScriptedPaneIo {
        script: Vec<u8>,
        input: Arc<Mutex<Vec<u8>>>,
        resizes: Mutex<Vec<(u16, u16)>>,
        paused: AtomicBool,
        pause_calls: AtomicUsize,
        exit_code: i32,
        killed: AtomicBool,
        released: AtomicBool,
    }

    impl ScriptedPaneIo {
        fn new(script: &[u8], exit_code: i32) -> Self {
            Self {
                script: script.to_vec(),
                input: Arc::new(Mutex::new(Vec::new())),
                resizes: Mutex::new(Vec::new()),
                paused: AtomicBool::new(false),
                pause_calls: AtomicUsize::new(0),
                exit_code,
                killed: AtomicBool::new(false),
                released: AtomicBool::new(false),
            }
        }
    }

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl PaneIo for ScriptedPaneIo {
        fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
            Ok(Box::new(std::io::Cursor::new(self.script.clone())))
        }
        fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
            Ok(Box::new(SharedWriter(self.input.clone())))
        }
        fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
            self.resizes.lock().unwrap().push((cols, rows));
            Ok(())
        }
        fn wait(&self) -> Result<i32, String> {
            Ok(self.exit_code)
        }
        fn kill(&self, _budget: Duration) -> Result<(), String> {
            self.killed.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn set_paused(&self, paused: bool) -> Result<(), String> {
            self.pause_calls.fetch_add(1, Ordering::SeqCst);
            self.paused.store(paused, Ordering::SeqCst);
            Ok(())
        }
        fn pid(&self) -> Option<u32> {
            None
        }
        fn credential_scrub(&self) -> CredentialScrub {
            CredentialScrub::NoChildEnv
        }
        fn release(&self, _budget: Duration) -> Result<(), String> {
            self.released.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    /// The whole lifecycle a session drives, through `dyn PaneIo` alone.
    #[test]
    fn scripted_pane_drives_the_full_lifecycle_without_a_pty() {
        let pane: Arc<dyn PaneIo> = Arc::new(ScriptedPaneIo::new(b"hello from the pane\r\n", 7));

        // Read: the reader thread's loop shape, to EOF.
        let mut reader = pane.reader().expect("reader");
        let mut out = Vec::new();
        let mut buf = [0u8; 8];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        assert_eq!(out, b"hello from the pane\r\n");

        // Write + flush: the input path.
        let mut writer = pane.writer().expect("writer");
        writer.write_all(b"ls\r").expect("write");
        writer.flush().expect("flush");

        pane.resize(120, 40).expect("resize");
        pane.set_paused(true).expect("pause");
        pane.set_paused(false).expect("resume");
        assert_eq!(pane.wait().expect("wait"), 7);
        pane.kill(Duration::from_millis(1)).expect("kill");
        pane.release(Duration::from_millis(1)).expect("release");
        assert_eq!(pane.pid(), None);
        assert_eq!(pane.credential_scrub(), CredentialScrub::NoChildEnv);
    }

    /// Same lifecycle, but asserting on the double's own record — the calls
    /// really reached the implementation rather than being absorbed by a
    /// default.
    #[test]
    fn scripted_pane_records_every_control_call() {
        let pane = ScriptedPaneIo::new(b"", 0);

        {
            let mut writer = pane.writer().expect("writer");
            writer.write_all(b"typed\r").expect("write");
        }
        pane.resize(80, 24).expect("resize");
        pane.resize(132, 50).expect("resize");
        pane.set_paused(true).expect("pause");
        assert!(pane.paused.load(Ordering::SeqCst));
        pane.set_paused(false).expect("resume");
        assert!(!pane.paused.load(Ordering::SeqCst));
        pane.kill(Duration::ZERO).expect("kill");
        pane.release(Duration::ZERO).expect("release");

        assert_eq!(pane.input.lock().unwrap().as_slice(), b"typed\r");
        assert_eq!(*pane.resizes.lock().unwrap(), vec![(80, 24), (132, 50)]);
        assert_eq!(pane.pause_calls.load(Ordering::SeqCst), 2);
        assert!(pane.killed.load(Ordering::SeqCst));
        assert!(pane.released.load(Ordering::SeqCst));
    }

    /// The credential scrub is discharged by the ONLY constructor of
    /// [`ScrubbedCommand`], against the one shared name list — seeded first so
    /// the assertion cannot pass vacuously (see `assert_credentials_scrubbed_pty`).
    #[test]
    fn sealing_a_command_scrubs_every_credential_value() {
        let mut cmd = CommandBuilder::new("dummy");
        for name in crate::terminal::CREDENTIAL_VALUE_ENV_VARS {
            cmd.env(name, "hunter2");
        }
        cmd.env("KEEP_ME", "yes");

        let sealed = ScrubbedCommand::seal(cmd);

        crate::terminal::assert_credentials_scrubbed_pty(
            sealed.as_command(),
            "pane_io::ScrubbedCommand::seal",
        );
        assert_eq!(
            sealed
                .as_command()
                .get_env("KEEP_ME")
                .and_then(|v| v.to_str()),
            Some("yes"),
            "the seal removes credentials and nothing else"
        );
    }

    /// Plan 2026-09-12 D6: a holder spec built from a sealed command carries
    /// the scrubbed environment — no credential value reaches an
    /// out-of-process pane — plus argv, cwd and the size.
    #[test]
    fn pty_holder_spec_from_a_sealed_command_is_scrubbed() {
        let mut cmd = CommandBuilder::new("claude");
        cmd.arg("--resume");
        cmd.cwd("/work/tree");
        for name in crate::terminal::CREDENTIAL_VALUE_ENV_VARS {
            cmd.env(name, "hunter2");
        }
        cmd.env("KEEP_ME", "yes");
        let spec = ScrubbedCommand::seal(cmd).to_holder_spec(120, 0);

        assert_eq!(
            spec.argv,
            vec![std::ffi::OsString::from("claude"), "--resume".into()]
        );
        assert_eq!(spec.cwd, Some("/work/tree".into()));
        assert_eq!((spec.cols, spec.rows), (120, 1), "a zero size is clamped");
        for (k, v) in &spec.env {
            assert!(
                !crate::terminal::CREDENTIAL_VALUE_ENV_VARS
                    .iter()
                    .any(|n| k == *n),
                "credential {k:?} reached the holder spec"
            );
            assert_ne!(v, "hunter2");
        }
        assert!(spec.env.iter().any(|(k, v)| k == "KEEP_ME" && v == "yes"));
    }

    /// The inert double answers the way the old `NoopMaster` placeholder did:
    /// a resize after release still succeeds, and there is nothing to read.
    #[test]
    fn inert_pane_is_a_faithful_noop() {
        let pane = InertPaneIo;
        pane.release(Duration::ZERO).expect("release");
        pane.resize(100, 40).expect("resize after release");
        let mut reader = pane.reader().expect("reader");
        let mut buf = [0u8; 4];
        assert_eq!(reader.read(&mut buf).expect("read"), 0);
        assert_eq!(pane.credential_scrub(), CredentialScrub::NoChildEnv);
    }

    /// A program that does not read its input blocks a write into its terminal.
    /// That write ends when the program does, and when the terminal is closed
    /// over a program that ignores the signal.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_blocked_write_ends_with_its_program_and_with_its_terminal() {
        for (ignores, by) in [("", "the program's end"), ("trap '' TERM; ", "the close")] {
            let mut cmd = CommandBuilder::new("sh");
            cmd.arg("-c");
            // `R` says that the terminal no longer reads lines or echoes. Before
            // that it drops what is too much for it.
            cmd.arg(format!(
                "{ignores}stty raw -echo; printf R; while :; do sleep 1; done"
            ));
            cmd.cwd(std::env::temp_dir());
            let pane = Arc::new(
                LocalPty::open("blocked-write", 80, 24)
                    .expect("openpty")
                    .spawn(ScrubbedCommand::seal(cmd))
                    .expect("spawn"),
            );
            let mut reader = pane.reader().expect("reader");
            let mut ready = [0u8; 1];
            reader.read_exact(&mut ready).expect("read");
            assert_eq!(&ready, b"R");

            let mut writer = pane.writer().expect("writer");
            let (done, ended) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = done.send(writer.write_all(&[b'x'; 300_000]));
            });
            assert!(
                ended.recv_timeout(Duration::from_millis(500)).is_err(),
                "{by}: the write does not block, so this shows nothing"
            );

            let waits = Arc::clone(&pane);
            let waiter = std::thread::spawn(move || waits.wait());
            pane.kill(Duration::from_secs(1)).expect("kill");
            if !ignores.is_empty() {
                std::thread::sleep(Duration::from_millis(100));
                pane.release(Duration::from_secs(1)).expect("release");
            }
            let written = ended.recv_timeout(Duration::from_secs(10));
            // Whatever came of it, leave no program behind.
            let pid = pane.pid().expect("pid") as i32;
            if !ignores.is_empty() {
                // SAFETY: the waiter has not reaped this child of ours.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            waiter.join().expect("join").expect("wait");
            assert!(
                written
                    .unwrap_or_else(|_| panic!("{by} does not end the write"))
                    .is_err(),
                "{by}: the rest was never read"
            );
        }
    }

    /// A program in the background keeps the terminal of a closed pane open and
    /// says nothing. The read of that pane ends all the same, behind what was
    /// written before the close.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_blocked_read_ends_with_its_terminal() {
        for blocked in [true, false] {
            let mut cmd = CommandBuilder::new("sh");
            cmd.arg("-c");
            // The background program ignores the hangup, as `nohup` makes it do.
            cmd.arg("trap '' HUP; sleep 30 & printf 'P%sE' $!");
            cmd.cwd(std::env::temp_dir());
            let pane = LocalPty::open("blocked-read", 80, 24)
                .expect("openpty")
                .spawn(ScrubbedCommand::seal(cmd))
                .expect("spawn");
            let mut reader = pane.reader().expect("reader");
            pane.wait().expect("wait");
            let (sent, parts) = std::sync::mpsc::channel();
            let read = move || {
                let mut buf = [0u8; 64];
                while let Ok(n @ 1..) = reader.read(&mut buf) {
                    let _ = sent.send(buf[..n].to_vec());
                }
            };
            let close = || pane.release(Duration::from_secs(1)).expect("release");
            if !blocked {
                close();
            }
            std::thread::spawn(read);
            let mut output = Vec::new();
            while !output.ends_with(b"E") {
                output.extend(parts.recv_timeout(Duration::from_secs(10)).expect("output"));
            }
            if blocked {
                let open = parts.recv_timeout(Duration::from_millis(300));
                assert_eq!(open, Err(RecvTimeoutError::Timeout), "nothing blocks");
                close();
            }
            let closed = parts.recv_timeout(Duration::from_secs(5));
            // Whatever came of it, leave no program behind.
            let pid = String::from_utf8_lossy(&output[1..output.len() - 1]).parse();
            // SAFETY: our own background program, alive for 30 s.
            unsafe { libc::kill(pid.expect("pid"), libc::SIGKILL) };
            assert_eq!(closed, Err(RecvTimeoutError::Disconnected), "{blocked}");
        }
    }

    /// A real local PTY through the seam: open, spawn a one-shot echo through
    /// a sealed command, read its output via `reader()`, wait for exit via
    /// `wait()`, release. The same shape as `drive_real_pty_into` in
    /// `session.rs`, but with nothing but `dyn PaneIo` in the caller's hands.
    #[test]
    fn local_pty_round_trips_through_the_trait() {
        let mut cmd = if cfg!(windows) {
            let mut c = CommandBuilder::new("cmd");
            c.arg("/C");
            c.arg("echo PANEIO_MARKER");
            c
        } else {
            let mut c = CommandBuilder::new("sh");
            c.arg("-c");
            c.arg("echo PANEIO_MARKER");
            c
        };
        cmd.env("TERM", "xterm-256color");
        // An explicit cwd (coord finding d61a9247): without one portable-pty
        // starts the child in the `USERPROFILE`/`$HOME` the builder captured,
        // which a concurrent `IsolatedAmbient` points at a temp dir it deletes
        // on drop, so the spawn fails or the shell refuses to run.
        cmd.cwd(std::env::temp_dir());
        // Seed a credential so the seal is exercised on the production path,
        // not only in the unit test above.
        for name in crate::terminal::CREDENTIAL_VALUE_ENV_VARS {
            cmd.env(name, "hunter2");
        }

        let pane: Arc<dyn PaneIo> = Arc::new(
            LocalPty::open("paneio-test", 80, 24)
                .expect("openpty")
                .spawn(ScrubbedCommand::seal(cmd))
                .expect("spawn"),
        );
        assert_eq!(pane.credential_scrub(), CredentialScrub::InProcessEnv);
        assert!(pane.pid().is_some(), "a spawned child has a pid");

        let mut reader = pane.reader().expect("reader");
        let collected = Arc::new(Mutex::new(Vec::new()));
        let sink = collected.clone();
        // Own thread, like production: on ConPTY `read()` keeps blocking after
        // the child exits until the MASTER is released.
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });

        let code = pane.wait().expect("wait");
        assert_eq!(code, 0, "echo exits cleanly");
        assert!(
            matches!(pane.wait(), Err(_)),
            "a second wait has no child to wait on"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if String::from_utf8_lossy(&collected.lock().unwrap()).contains("PANEIO_MARKER") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        pane.release(Duration::from_secs(2)).expect("release");
        let _ = reader_thread.join();

        let text = String::from_utf8_lossy(&collected.lock().unwrap()).to_string();
        assert!(
            text.contains("PANEIO_MARKER"),
            "read via the seam: {text:?}"
        );
        pane.resize(100, 40)
            .expect("resize after release is a successful no-op");
        assert!(
            matches!(pane.reader(), Err(_)),
            "no reader after the master is released"
        );
    }

    /// The §2b fix, pinned: a real non-zero shell exit code (127,
    /// command-not-found) survives through `PtyPaneIo::wait` instead of
    /// flattening to the old bare `1`. Plan
    /// `2026-08-27-operator-touch-observation-runner-emitter` §2b.
    #[test]
    fn local_pty_recovers_the_real_nonzero_exit_code() {
        let mut cmd = if cfg!(windows) {
            let mut c = CommandBuilder::new("cmd");
            c.arg("/C");
            c.arg("exit 127");
            c
        } else {
            let mut c = CommandBuilder::new("sh");
            c.arg("-c");
            c.arg("exit 127");
            c
        };
        cmd.env("TERM", "xterm-256color");
        // An explicit cwd (coord finding d61a9247): without one portable-pty
        // starts the child in the `USERPROFILE`/`$HOME` the builder captured,
        // which a concurrent `IsolatedAmbient` points at a temp dir it deletes
        // on drop, so the spawn fails or the shell refuses to run.
        cmd.cwd(std::env::temp_dir());

        let pane: Arc<dyn PaneIo> = Arc::new(
            LocalPty::open("paneio-exit-code-test", 80, 24)
                .expect("openpty")
                .spawn(ScrubbedCommand::seal(cmd))
                .expect("spawn"),
        );
        // Drain the reader so a full pipe can never wedge the wait — same
        // discipline as the round-trip test above.
        let mut reader = pane.reader().expect("reader");
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let code = pane.wait().expect("wait");
        assert_eq!(
            code, 127,
            "a real non-zero exit code must survive, not flatten to 1"
        );
        pane.release(Duration::from_secs(2)).expect("release");
        let _ = reader_thread.join();
    }
}

/// [`LocalPty::kill`] on a real ConPTY pane, in the states the held root
/// handle exists for.
#[cfg(all(test, windows))]
mod local_pty_kill_tests {
    use super::*;
    use qontinui_runner_win32::process_tree::{
        descendant_census_reaching, OwnedProcess, Win32Table,
    };
    use std::sync::Arc;
    use std::time::Instant;

    /// Spawn `args` in a ConPTY pane and return it with handles on the
    /// shell's descendants, by an identity-checked census over the pane's
    /// held root handle (a process listed under the shell's pid but older
    /// than the shell is a pid-reuse stranger, and is not returned). Each
    /// handle is the one the check was made through, so a reused pid cannot
    /// read as alive later.
    fn pane_with_children(args: &[&str]) -> (Arc<LocalPty>, Census) {
        let opened = LocalPty::open("local-pty-kill-test", 80, 24).expect("openpty");
        // `CommandBuilder::new` snapshots the whole process env, and that copy
        // decides where `cmd` and `ping` are found. Take it under the bin-wide
        // env lock, so a sibling test's temporary `PATH` / `USERPROFILE` (an
        // `IsolatedAmbient`, a PATH-resolution test) is never what it copies.
        let mut cmd = {
            let _env_lock = crate::test_env::env_lock();
            CommandBuilder::new(args[0])
        };
        cmd.args(&args[1..]);
        // An EXPLICIT cwd. Without one portable-pty starts the child in the
        // snapshotted `USERPROFILE` when it is a directory at spawn time, and
        // a concurrent `IsolatedAmbient` points `USERPROFILE` at a temp dir it
        // deletes on drop: the pane then failed to spawn, or cmd printed "The
        // current directory is invalid." and exited 1 without ever starting
        // `ping` (coord finding d61a9247). Nothing in the crate calls
        // `set_current_dir`, so the process cwd is stable.
        cmd.cwd(std::env::current_dir().expect("the test process cwd"));
        let pane = Arc::new(opened.spawn(ScrubbedCommand::seal(cmd)).expect("spawn"));
        assert!(
            pane.root.is_some(),
            "the spawn-time handle duplicate failed"
        );
        let root_pid = pane.pid.expect("the pane's pid");
        let root = pane.root.as_ref().expect("the pane's held root handle");
        let census = descendant_census_reaching(
            &Win32Table,
            root,
            root_pid,
            std::process::id(),
            1,
            Duration::from_secs(20),
        )
        .unwrap_or_else(|e| panic!("the pane's shell never started a child: {e}"));
        // Keep the census's printed form (members, refused with image names,
        // unopenable) so a survivor's failure message diagnoses itself.
        let printed = format!("{census:?}");
        let kids = census.members.into_iter().map(|(_, h)| h).collect();
        (pane, Census { kids, printed })
    }

    struct Census {
        kids: Vec<OwnedProcess>,
        printed: String,
    }

    fn wait_all_gone(census: &Census) {
        let end = Instant::now() + Duration::from_secs(5);
        for p in &census.kids {
            while !p.has_exited() {
                assert!(
                    Instant::now() < end,
                    "a pane descendant survived the kill; census {}",
                    census.printed
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// The waiter thread has taken the `Child` (it holds it for the pane's
    /// life), so the kill reaches the tree through the handle held since spawn.
    #[test]
    fn local_pty_kill_ends_the_pane_tree_after_the_waiter_took_the_child() {
        let (pane, below) = pane_with_children(&["cmd", "/c", "ping", "-n", "60", "127.0.0.1"]);
        let waiter = {
            let pane = Arc::clone(&pane);
            std::thread::spawn(move || pane.wait())
        };
        let end = Instant::now() + Duration::from_secs(5);
        while pane.child.lock().map(|c| c.is_some()).unwrap_or(false) {
            assert!(Instant::now() < end, "the waiter never took the child");
            std::thread::sleep(Duration::from_millis(10));
        }
        pane.kill(Duration::from_secs(2)).expect("kill");
        wait_all_gone(&below);
        waiter
            .join()
            .expect("the waiter thread")
            .expect("wait() returns once the pane's root is gone");
    }

    /// The pane's shell has EXITED and been reaped, leaving its child running
    /// with the dead shell's pid as its parent. Only the handle held since
    /// spawn still names that shell (the pid fallback cannot open an exited,
    /// unreferenced process), so this kill reaches the orphan only through it.
    #[test]
    fn local_pty_kill_reaches_an_exited_shells_children_through_the_held_handle() {
        let (pane, below) =
            pane_with_children(&["cmd", "/c", "start", "/b", "ping", "-n", "60", "127.0.0.1"]);
        pane.wait().expect("the shell exits at once");
        pane.kill(Duration::from_secs(2)).expect("kill");
        wait_all_gone(&below);
    }
}
