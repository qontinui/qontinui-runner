//! Port-based health checking for managed processes.

use std::cell::Cell;
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use qontinui_runner_win32::process_tree::{walk, ProcessTable, TreeKillError};

#[cfg(not(windows))]
use super::port_listeners::PortRead;
use super::process_table::ListenerOwner;
use super::process_tree::{PidWithSpawnedAt, ProcessSnapshot};

// ── What creates a process here, and the budgets for what still does ────────
//
// On Windows no helper here creates a process itself (plan
// `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`).
// `pid_alive` and `is_port_in_use` never did. Who listens on a port is
// `super::port_listeners::read_port`: the shared in-process listener table
// (`super::process_table::port_owner`), with a `Get-NetTCPConnection` fallback
// inside `process_table`, behind its circuit, taken only when that table is
// unreadable. `kill_descendant_tree` and `kill_port_process` end process trees
// in-process ([`kill_tree_if_same`], [`kill_port_owner`], over #2386's Toolhelp
// walk), and the port kill reads its owner without that fallback
// (`process_table::port_listener_in_process`), as does the reconcile loop's
// per-tick owner-change probe (`listener_pid_in_process`).
//
// What still shells out is the Unix side: the listener read (`ss`, `lsof`),
// also behind `kill_port_process`. It runs from the per-managed-process health
// loop, i.e. repeatedly and on a timer. Before the 2026-08-30 fix they
// were bare `Command::output()` calls: an `lsof` (or, then, a `powershell`)
// that never returned parked the calling thread forever, and since the loop
// re-fires per process per tick the parked threads accumulated until tokio's
// blocking pool was exhausted and the whole runner wedged. Every external call
// here is therefore bounded, and every degrade path is the one the caller
// already had (`None` / `false` / `0`).

/// Budget for the in-process tree kill. Killing is fast when it works at all; a
/// kill that has not returned in 10s is not going to, and the caller's fallback
/// path is better than a parked thread.
#[cfg(windows)]
const KILL_TIMEOUT: Duration = Duration::from_secs(10);

/// Pids a port kill never signals, whatever the listener table names: 0 is the
/// System Idle Process and 4 is System (which owns HTTP.sys listeners). This
/// runner's own pid is refused beside them.
const PROTECTED_PIDS: [u32; 2] = [0, 4];

/// Cheaply check whether a PID is still alive. Used by the port_health_loop
/// to detect inner service-worker death while the outer `cmd.exe` shim is
/// still running. Windows: `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`
/// + `GetExitCodeProcess`; Unix: `kill(pid, 0)`.
///
/// Returns `false` for PID 0, for permission-denied, and for any PID that
/// has exited or never existed.
#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return false;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code as *mut u32);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // `kill(pid, 0)` returns 0 if the process exists and we have permission
    // to signal it; -1 + ESRCH if it does not exist.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Whether the live process behind `record.pid` is still the one `record`
/// tracks, given its creation time as read now (`live_unix`, and the exact
/// FILETIME `live_ft` when the platform has one): a record with no creation
/// time cannot be judged and passes on liveness alone; an unreadable live
/// time is not proven to be the same process and fails; otherwise
/// [`is_same_process`]. Pure, so the identity rule is tested on every OS.
pub(crate) fn tracked_is_same(
    record: PidWithSpawnedAt,
    live_unix: Option<i64>,
    live_ft: Option<u64>,
) -> bool {
    if record.spawned_at_unix <= 0 && record.spawned_at_ft.unwrap_or(0) == 0 {
        return true;
    }
    match live_unix {
        Some(live_unix) => is_same_process(record, live_unix, live_ft),
        None => false,
    }
}

/// Whether a `/proc/<pid>/stat` state is a live process: a zombie (`Z`)
/// or a dead task (`X`, `x`) has exited and holds nothing but its pid.
pub(crate) fn proc_state_is_alive(state: char) -> bool {
    !matches!(state, 'Z' | 'X' | 'x')
}

/// The boot time a tick's [`is_tracked_alive`] calls share, read ONCE per
/// tick: `/proc/stat`'s `btime` where `/proc` exists, `None` otherwise (and
/// always on Windows, which does not use it).
#[cfg(windows)]
pub fn proc_boot_time() -> Option<i64> {
    None
}

/// The boot time a tick's [`is_tracked_alive`] calls share, read ONCE per
/// tick: `/proc/stat`'s `btime` where `/proc` exists, `None` otherwise.
#[cfg(not(windows))]
pub fn proc_boot_time() -> Option<i64> {
    #[cfg(unix)]
    {
        super::process_tree::read_btime()
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Whether the process `record` tracks is still alive AS ITSELF: running,
/// and created when the record says ([`tracked_is_same`]). A pid that died
/// and was reused reads as not alive. Windows: one
/// `PROCESS_QUERY_LIMITED_INFORMATION` handle for `GetExitCodeProcess` and
/// `GetProcessTimes` (#2386's `creation_time`); `_btime` is unused.
#[cfg(windows)]
pub fn is_tracked_alive(record: PidWithSpawnedAt, _btime: Option<i64>) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    if record.pid == 0 {
        return false;
    }
    // SAFETY: OpenProcess takes no pointers; a non-null handle is queried
    // (both calls need only the query access asked for) and closed once.
    let (running, created) = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, record.pid);
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let running =
            GetExitCodeProcess(handle, &mut code as *mut u32) != 0 && code == STILL_ACTIVE;
        let created = qontinui_runner_win32::process_tree::creation_time(handle);
        CloseHandle(handle);
        (running, created.filter(|ft| *ft > 0))
    };
    running
        && tracked_is_same(
            record,
            created.map(super::process_table::filetime_to_unix_secs),
            created,
        )
}

/// Whether the process `record` tracks is still alive AS ITSELF: where
/// `/proc` exists, its `/proc/<pid>/stat` state must be live (a zombie is
/// dead: [`proc_state_is_alive`]) and its start time, against the tick's
/// `btime` ([`proc_boot_time`]), must match ([`tracked_is_same`], the 2 s
/// window: those times are whole seconds); a pid that is gone, or a tick
/// with no boot time, reads as not alive. Without `/proc` (macOS) there is
/// no stat to read, so this is liveness alone ([`pid_alive`]).
#[cfg(not(windows))]
pub fn is_tracked_alive(record: PidWithSpawnedAt, btime: Option<i64>) -> bool {
    if !std::path::Path::new("/proc/self/stat").exists() {
        return pid_alive(record.pid);
    }
    #[cfg(unix)]
    let stat = btime.and_then(|btime| super::process_tree::proc_stat(record.pid, btime));
    #[cfg(not(unix))]
    let stat: Option<(char, i64)> = None;
    match stat {
        Some((state, start)) => {
            proc_state_is_alive(state) && tracked_is_same(record, Some(start), None)
        }
        None => false,
    }
}

/// Two creation times (Unix seconds) at most this far apart name the same
/// process, for a record that carries no exact FILETIME. A second-granular
/// record — the WMI fallback's `CreationDate`, a `/proc` tick count, or one
/// persisted before `PidWithSpawnedAt::spawned_at_ft` existed — cannot be
/// compared exactly; two seconds is the window the orphan reclaim has always
/// allowed.
pub(crate) const SAME_PROCESS_SKEW_SECS: u64 = 2;

/// Whether the live process (created at `live_unix`, and at the exact FILETIME
/// `live_ft` when known) is the process `recorded` names:
///
/// - both sides carry a FILETIME: they must be EQUAL. Both are the kernel's
///   own creation stamp (`GetProcessTimes`), so a reused pid differs even
///   within the same second;
/// - otherwise: both Unix seconds known (`> 0`) and at most
///   [`SAME_PROCESS_SKEW_SECS`] apart.
///
/// Fails closed on an unknown side: a pid whose creation time cannot be read
/// cannot be told from a reuse.
pub(crate) fn is_same_process(
    recorded: PidWithSpawnedAt,
    live_unix: i64,
    live_ft: Option<u64>,
) -> bool {
    match (recorded.spawned_at_ft, live_ft) {
        (Some(rec), Some(live)) => rec > 0 && rec == live,
        _ => {
            recorded.spawned_at_unix > 0
                && live_unix > 0
                && live_unix.abs_diff(recorded.spawned_at_unix) <= SAME_PROCESS_SKEW_SECS
        }
    }
}

/// What [`kill_tree_if_same`] or [`kill_port_owner`] terminated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reaped {
    /// Pids `TerminateProcess` succeeded on, descendants before the root.
    pub(crate) killed: Vec<u32>,
    /// The root was signalled and is still running; the descendants in
    /// `killed` were still ended.
    pub(crate) root_survived: bool,
    /// Tree kill only: the process table could not be read, so the
    /// handle-proven root was signalled ALONE and its descendants were not
    /// reached (the reason). `None` when the walk read the table.
    pub(crate) descendants_unreached: Option<String>,
}

/// Why [`kill_tree_if_same`], [`kill_port_owner`] or [`kill_port_owners`]
/// signalled nothing (more).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KillRefusal {
    /// Port kill: nothing listens on the port; there is nothing to kill.
    NoListener,
    /// Port kill: the listener table could not be read (UNKNOWN, as distinct
    /// from [`Self::NoListener`]); no owner is guessed.
    ListenerUnknown(String),
    /// Port kill: the listener table names a protected pid
    /// ([`PROTECTED_PIDS`], or this runner).
    Protected(u32),
    /// Port kill: the listener row carries no socket creation time (`0`), so
    /// the process now holding the owner pid cannot be proven to be the
    /// socket's owner.
    BindTimeUnknown { pid: u32 },
    /// Port kill: the pid names a process created after the socket was, so
    /// it is not the process that created it (the owner exited and the pid
    /// was reused, before or after the read).
    CreatedAfterBind { pid: u32 },
    /// Port kill: the owner is not one this runner recorded for the
    /// configuration, nor a descendant of one.
    NotOurs { pid: u32 },
    /// Port kill loop: an owner already killed in this call still holds the
    /// listener.
    OwnerStillListening { pid: u32 },
    /// The record names no pid, or carries no creation time: a live process
    /// under that pid cannot be told from a reuse.
    RecordUnknown,
    /// The pid cannot be opened (Windows) or is not in the table (Unix): it
    /// no longer exists, or is not ours to open.
    NotOpenable,
    /// The live process's creation time cannot be read.
    LiveCreationUnknown,
    /// The pid names a different process now.
    PidReused {
        recorded: PidWithSpawnedAt,
        live_unix: i64,
        live_ft: u64,
    },
    /// The process table could not be read, or did not list this process,
    /// and nothing was signalled: the port kill never signals on it, and the
    /// tree kill's proven root had already exited or would not terminate.
    TableUnknown(String),
    /// The walk refused the root (it is this process).
    Root(String),
}

impl std::fmt::Display for KillRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KillRefusal::NoListener => f.write_str("nothing listens on the port"),
            KillRefusal::ListenerUnknown(why) => {
                write!(
                    f,
                    "the listener table is UNKNOWN ({why}); no owner is guessed"
                )
            }
            KillRefusal::Protected(pid) => write!(
                f,
                "the listener table names pid {pid}, which a port kill never signals \
                 (System Idle, System, or this runner)"
            ),
            KillRefusal::BindTimeUnknown { pid } => write!(
                f,
                "the listener row for pid {pid} carries no socket creation time, so the \
                 owner cannot be proven"
            ),
            KillRefusal::CreatedAfterBind { pid } => write!(
                f,
                "pid {pid} names a process created after the socket was (the owner exited \
                 and the pid was reused)"
            ),
            KillRefusal::NotOurs { pid } => write!(
                f,
                "pid {pid} is not one this runner recorded as started here, so it was \
                 left alone"
            ),
            KillRefusal::OwnerStillListening { pid } => write!(
                f,
                "pid {pid} was already killed in this call and still holds the listener"
            ),
            KillRefusal::RecordUnknown => f.write_str(
                "the record carries no pid or no creation time \
                 (fail-closed against pid reuse)",
            ),
            KillRefusal::NotOpenable => f.write_str(
                "the pid cannot be opened or is not listed (it no longer exists, or is not ours)",
            ),
            KillRefusal::LiveCreationUnknown => {
                f.write_str("the live process's creation time is unreadable")
            }
            KillRefusal::PidReused {
                recorded,
                live_unix,
                live_ft,
            } => write!(
                f,
                "the pid names a different process now (recorded creation {} / {:?}, \
                 live {live_unix} / {live_ft})",
                recorded.spawned_at_unix, recorded.spawned_at_ft
            ),
            KillRefusal::TableUnknown(why) => {
                write!(
                    f,
                    "the process table is UNKNOWN ({why}); nothing was signalled"
                )
            }
            KillRefusal::Root(why) => f.write_str(why),
        }
    }
}

/// The walk's table with two guards on top:
///
/// - a snapshot that does not list this process is a failed read (the runner
///   is always live, so such a list is not the process table; the same rule
///   `process_table::validate_walk` applies to the shared table);
/// - with `hold_until_read`, nothing is terminated until a snapshot has been
///   read. #2386's walk signals the root ALONE when its first snapshot fails.
///   The port kill holds instead: an owner's descendants are tracked nowhere
///   else, and the descendant that holds the listener would be orphaned
///   beyond any later walk rooted at the owner. The tree kill does not hold:
///   its callers pass every tracked descendant as its own root, so a
///   handle-proven root signalled alone leaves nothing tracked unreached:
///   each tracked descendant gets its own kill (#2386's behaviour, reported
///   as [`Reaped::descendants_unreached`]).
///
/// The walk reads its own table at the moment of the kill, never the shared
/// memo, so there is no `stale` table here: UNKNOWN is a read that failed.
struct GuardedTable<'a, T> {
    inner: &'a T,
    self_pid: u32,
    hold_until_read: bool,
    read: Cell<bool>,
}

impl<T: ProcessTable> ProcessTable for GuardedTable<'_, T> {
    type Handle = T::Handle;
    fn now(&self) -> u64 {
        self.inner.now()
    }
    fn snapshot(&self) -> std::io::Result<Vec<(u32, u32)>> {
        let rows = self.inner.snapshot()?;
        if !rows.iter().any(|&(pid, _)| pid == self.self_pid) {
            return Err(std::io::Error::other(format!(
                "the process snapshot did not list this process (pid {})",
                self.self_pid
            )));
        }
        self.read.set(true);
        Ok(rows)
    }
    fn open(&self, pid: u32) -> Option<T::Handle> {
        self.inner.open(pid)
    }
    fn creation_time(&self, h: &T::Handle) -> Option<u64> {
        self.inner.creation_time(h)
    }
    fn terminate(&self, h: &T::Handle) -> bool {
        (!self.hold_until_read || self.read.get()) && self.inner.terminate(h)
    }
    fn has_exited(&self, h: &T::Handle) -> bool {
        self.inner.has_exited(h)
    }
}

/// End `root` and its descendants through `table` with #2386's walk
/// ([`qontinui_runner_win32::process_tree::walk`]), but only while `root.pid`
/// is still the process recorded as `root` ([`is_same_process`]: the exact
/// FILETIME when the record carries one, the 2 s window otherwise).
///
/// The root's handle is taken BEFORE the identity check and held through the
/// walk: while it is open the pid cannot be reused, so the check and every
/// kill are about one process. A descendant joins only by #2386's
/// creation-time rule (`admits_descendant`), under a parent whose handle the
/// walk holds. When the process table cannot be read, the proven root is
/// signalled alone ([`GuardedTable`] explains why that is safe here).
///
/// Generic over [`ProcessTable`] so the refusals are tested against a
/// scripted table on every OS; production passes `Win32Table`.
pub(crate) fn kill_tree_if_same<T: ProcessTable>(
    table: &T,
    root: PidWithSpawnedAt,
    self_pid: u32,
    budget: Duration,
) -> Result<Reaped, KillRefusal> {
    if root.pid == 0 || (root.spawned_at_unix <= 0 && root.spawned_at_ft.unwrap_or(0) == 0) {
        return Err(KillRefusal::RecordUnknown);
    }
    let handle = table.open(root.pid).ok_or(KillRefusal::NotOpenable)?;
    let live_ft = table
        .creation_time(&handle)
        .filter(|ft| *ft > 0)
        .ok_or(KillRefusal::LiveCreationUnknown)?;
    let live_unix = super::process_table::filetime_to_unix_secs(live_ft);
    if !is_same_process(root, live_unix, Some(live_ft)) {
        return Err(KillRefusal::PidReused {
            recorded: root,
            live_unix,
            live_ft,
        });
    }
    kill_tree_from(table, &handle, root.pid, self_pid, budget, false)
}

/// Free `port` from ONE listener: end the process that owns its LISTENING
/// socket, and that process's tree, through `table` with #2386's walk.
/// `read_listener` is the listener-table read (production:
/// `process_table::port_listener_in_process`, in-process with no external
/// fallback), returning the owner pid and the socket's own creation time.
///
/// The owner's identity comes from its own handle, proven against the
/// socket: a process created AFTER the socket cannot be the one that created
/// it, so it is refused ([`KillRefusal::CreatedAfterBind`]) whenever the owner
/// pid was reused, before the read or after it. A row with no socket creation
/// time is refused, never guessed. A protected pid ([`PROTECTED_PIDS`], or
/// `self_pid`) is refused before anything is opened, and an unreadable
/// listener or process table is refused with nothing signalled.
///
/// The listener table keeps naming an owner that has exited while a child it
/// handed the socket to still listens (measured 2026-10-30). Whether that
/// exited owner can still be opened depends on whether something else holds
/// a handle to it: on the box measured, every exited process stayed openable
/// for over a minute (held by a process that user could not inspect, socket
/// or no socket), and then the walk's exited-root path reaches the child
/// (created after the owner, before the snapshot). Where nothing holds it,
/// the owner is [`KillRefusal::NotOpenable`] and the child is not linked by
/// parent pid alone; `ManagedProcess::stop` reaps its tracked descendants
/// for that case ([`free_port_after_stop`]).
///
/// `owns` is asked last, with the owner's pid and creation time read from the
/// open handle: whether this runner started that process for the configuration
/// whose port this is. A `false` is [`KillRefusal::NotOurs`].
pub(crate) fn kill_port_owner<T, R, O>(
    table: &T,
    port: u16,
    read_listener: R,
    owns: O,
    self_pid: u32,
    budget: Duration,
) -> Result<Reaped, KillRefusal>
where
    T: ProcessTable,
    R: FnOnce(u16) -> Result<Option<ListenerOwner>, String>,
    O: FnOnce(u32, u64) -> bool,
{
    let listener = read_listener(port)
        .map_err(KillRefusal::ListenerUnknown)?
        .ok_or(KillRefusal::NoListener)?;
    let owner = listener.pid;
    if PROTECTED_PIDS.contains(&owner) || owner == self_pid {
        return Err(KillRefusal::Protected(owner));
    }
    if listener.bind_ft == 0 {
        return Err(KillRefusal::BindTimeUnknown { pid: owner });
    }
    let handle = table.open(owner).ok_or(KillRefusal::NotOpenable)?;
    let created = table
        .creation_time(&handle)
        .filter(|ft| *ft > 0)
        .ok_or(KillRefusal::LiveCreationUnknown)?;
    if created > listener.bind_ft {
        return Err(KillRefusal::CreatedAfterBind { pid: owner });
    }
    if !owns(owner, created) {
        return Err(KillRefusal::NotOurs { pid: owner });
    }
    kill_tree_from(table, &handle, owner, self_pid, budget, true)
}

/// The most listener owners one port kill ends: an IPv4 and an IPv6 listener
/// can have different owners, and a worker can hold a listener for an owner
/// that was killed first. Bounded, so a respawning listener cannot hold the
/// caller.
pub(crate) const PORT_KILL_ROUNDS: usize = 4;

/// What [`kill_port_owners`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PortKill {
    /// Every pid terminated, in order, across rounds.
    pub(crate) killed: Vec<u32>,
    /// The owner each round acted on.
    pub(crate) owners: Vec<u32>,
    /// Why the loop stopped: `Some(NoListener)` once nothing listens (the port
    /// is free, or never was held); any other refusal when a round refused;
    /// `None` when [`PORT_KILL_ROUNDS`] ran out.
    pub(crate) stopped_by: Option<KillRefusal>,
    /// A round's owner survived `TerminateProcess`.
    pub(crate) owner_survived: bool,
}

/// How many times, [`SAME_OWNER_REREAD_GAP`] apart, a round re-reads the
/// listener while it still names an owner this call already killed:
/// `TerminateProcess` returns before the process has torn down, and its
/// sockets close as it does, so the first re-read can still see it.
pub(crate) const SAME_OWNER_REREADS: usize = 5;

/// The gap between those re-reads (5 x 50 ms: a quarter second at most).
pub(crate) const SAME_OWNER_REREAD_GAP: Duration = Duration::from_millis(50);

/// [`kill_port_owner`] until nothing listens on `port`, a round refuses, or
/// an owner already killed in this call is still named after
/// [`SAME_OWNER_REREADS`] re-reads, at most [`PORT_KILL_ROUNDS`] rounds. Each
/// round reads the listener afresh.
pub(crate) fn kill_port_owners<T, R, O>(
    table: &T,
    port: u16,
    mut read_listener: R,
    owns: O,
    self_pid: u32,
    budget: Duration,
) -> PortKill
where
    T: ProcessTable,
    R: FnMut(u16) -> Result<Option<ListenerOwner>, String>,
    O: Fn(u32, u64) -> bool,
{
    let mut out = PortKill {
        killed: Vec::new(),
        owners: Vec::new(),
        stopped_by: None,
        owner_survived: false,
    };
    let mut read = |port| match read_listener(port) {
        Ok(Some(listener)) => Ok(listener),
        Ok(None) => Err(KillRefusal::NoListener),
        Err(why) => Err(KillRefusal::ListenerUnknown(why)),
    };
    for _ in 0..PORT_KILL_ROUNDS {
        let mut listener = match read(port) {
            Ok(listener) => listener,
            Err(why) => {
                out.stopped_by = Some(why);
                break;
            }
        };
        let mut rereads = 0;
        while out.owners.contains(&listener.pid) && rereads < SAME_OWNER_REREADS {
            std::thread::sleep(SAME_OWNER_REREAD_GAP);
            rereads += 1;
            listener = match read(port) {
                Ok(listener) => listener,
                Err(why) => {
                    out.stopped_by = Some(why);
                    return out;
                }
            };
        }
        if out.owners.contains(&listener.pid) {
            out.stopped_by = Some(KillRefusal::OwnerStillListening { pid: listener.pid });
            break;
        }
        out.owners.push(listener.pid);
        match kill_port_owner(table, port, |_| Ok(Some(listener)), &owns, self_pid, budget) {
            Ok(reaped) => {
                out.killed.extend(reaped.killed);
                out.owner_survived |= reaped.root_survived;
            }
            Err(why) => {
                out.stopped_by = Some(why);
                break;
            }
        }
    }
    out
}

/// The walk both kills share: `root` (pid `root_pid`) is a handle the caller
/// already identified and holds; the walk runs under [`GuardedTable`], holding
/// every signal until a read when `hold_until_read`.
fn kill_tree_from<T: ProcessTable>(
    table: &T,
    root: &T::Handle,
    root_pid: u32,
    self_pid: u32,
    budget: Duration,
    hold_until_read: bool,
) -> Result<Reaped, KillRefusal> {
    let gated = GuardedTable {
        inner: table,
        self_pid,
        hold_until_read,
        read: Cell::new(false),
    };
    match walk(&gated, root, root_pid, self_pid, budget) {
        Ok(report) => Ok(Reaped {
            killed: report.killed,
            root_survived: false,
            descendants_unreached: None,
        }),
        Err(TreeKillError::RootSurvived { killed, .. }) => Ok(Reaped {
            killed,
            root_survived: true,
            descendants_unreached: None,
        }),
        Err(TreeKillError::SnapshotFailed { detail, killed, .. }) if !killed.is_empty() => {
            Ok(Reaped {
                killed,
                root_survived: false,
                descendants_unreached: Some(detail),
            })
        }
        Err(TreeKillError::SnapshotFailed { detail, .. }) => Err(KillRefusal::TableUnknown(detail)),
        Err(TreeKillError::Root(why)) => Err(KillRefusal::Root(why)),
    }
}

/// What `ManagedProcess::stop` does for its health port once the root's tree
/// kill has run: wait for the port; when it is still held, reap every
/// tracked descendant concurrently (each identity-checked by
/// `kill_descendant_tree`, on Unix as on Windows; the root's tree kill cannot
/// reach a worker whose parent already exited, and a tracked worker is
/// exactly that orphan), then kill what still listens and is this process's
/// own (`kill_port_process`), then wait again. Returns whether the port is free
/// at the end; a port still held is logged at ERROR, because the next start
/// will refuse it.
///
/// Generic over the three steps so the sequence is tested without a process.
pub(crate) async fn free_port_after_stop<W, WF, R, RF, K, KF>(
    name: &str,
    port: u16,
    tracked: &[PidWithSpawnedAt],
    mut wait_free: W,
    mut reap: R,
    mut kill_port: K,
) -> bool
where
    W: FnMut(u16) -> WF,
    WF: Future<Output = bool>,
    R: FnMut(PidWithSpawnedAt) -> RF,
    RF: Future<Output = usize>,
    K: FnMut(u16) -> KF,
    KF: Future<Output = bool>,
{
    if wait_free(port).await {
        return true;
    }
    tracing::warn!(
        "Port {port} still in use after stopping '{name}': reaping {} tracked descendants, \
         then the port's owner",
        tracked.len()
    );
    // Concurrently, as `restart_process` reaps: each is an independent,
    // identity-checked kill.
    let reaped: usize = futures::future::join_all(tracked.iter().map(|root| reap(*root)))
        .await
        .into_iter()
        .sum();
    let killed = kill_port(port).await;
    if wait_free(port).await {
        tracing::info!(
            "Port {port} freed after stopping '{name}' (tracked descendants reaped: {reaped}, \
             port kill terminated a process: {killed})"
        );
        return true;
    }
    tracing::error!(
        "Port {port} is STILL held after stopping '{name}' (tracked descendants reaped: \
         {reaped}, port kill terminated a process: {killed}); the next start will refuse \
         the port"
    );
    false
}

/// The pid owning the LISTENING socket on `port`, read in-process with no
/// external fallback; `None` when nothing listens, when the table cannot be
/// read, and always off Windows. The reconcile loop's per-tick owner-change
/// probe uses it, so it must never create a process.
pub fn listener_pid_in_process(port: u16) -> Option<u32> {
    if !cfg!(windows) {
        return None;
    }
    super::process_table::port_listener_in_process(port)
        .ok()
        .flatten()
        .map(|listener| listener.pid)
}

/// Force-kill the subtree rooted at `root`, including the root, while
/// `root.pid` is still the process recorded as `root`. Used by restart-time
/// reaping and the startup orphan reclaim, which know each tracked descendant
/// (and when it was created) directly.
///
/// In-process: no process is created ([`kill_tree_if_same`] over #2386's
/// Toolhelp walk, `qontinui_runner_win32::process_tree`). The root is refused
/// unless its creation time, read on a handle held through the kill, matches
/// the record ([`is_same_process`]: exactly when the record carries a
/// FILETIME, within 2 s otherwise); a descendant joins only by #2386's
/// creation-time rule; and when the process table cannot be read, the proven
/// root is signalled alone (logged), as #2386 does.
///
/// Returns the number of processes terminated; `0` when nothing was signalled
/// (the pid no longer exists, names a different process now, or the table is
/// UNKNOWN with the root already gone; each is logged).
#[cfg(windows)]
pub async fn kill_descendant_tree(root: PidWithSpawnedAt) -> usize {
    use qontinui_runner_win32::process_tree::Win32Table;
    let outcome = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        kill_tree_if_same(&Win32Table, root, std::process::id(), KILL_TIMEOUT)
    })
    .await;
    match outcome {
        Ok(Ok(reaped)) => {
            if reaped.root_survived {
                tracing::warn!(
                    "process_capture::health: kill_descendant_tree pid {}: the root survived \
                     TerminateProcess (descendants killed: {:?})",
                    root.pid,
                    reaped.killed
                );
            }
            if let Some(why) = &reaped.descendants_unreached {
                tracing::warn!(
                    "process_capture::health: kill_descendant_tree pid {}: the process table \
                     is UNKNOWN ({why}); the proven root was ended alone",
                    root.pid
                );
            }
            reaped.killed.len()
        }
        // The common case after `stop()` already ended the tree, and the reuse
        // guard doing its job: neither is a fault.
        Ok(Err(why @ (KillRefusal::NotOpenable | KillRefusal::PidReused { .. }))) => {
            tracing::debug!(
                "process_capture::health: kill_descendant_tree pid {}: nothing killed: {why}",
                root.pid
            );
            0
        }
        Ok(Err(why)) => {
            tracing::warn!(
                "process_capture::health: kill_descendant_tree pid {}: nothing killed: {why}",
                root.pid
            );
            0
        }
        Err(e) => {
            tracing::warn!(
                "process_capture::health: kill_descendant_tree pid {}: the tree-kill task failed: {e}",
                root.pid
            );
            0
        }
    }
}

/// The pids a Unix tree kill of `root` may signal, from one fresh read of
/// the shared process table (on Linux its `/proc` walk, whose creation times
/// are whole seconds): `root.pid` only while it is still the process
/// recorded as `root` ([`is_same_process`], the 2 s window), then every
/// descendant linked to it through parents created no later than their
/// child, deepest first and the root last. A child whose creation time is
/// unreadable (`0`) is not linked, and neither is this process. An UNKNOWN
/// table (`stale`, or empty: macOS has no `/proc`) is refused.
///
/// A pid can be reused between this read and the signal, so
/// [`kill_descendant_tree`] binds each signal to the start this read listed.
/// Platform-independent so it is tested on every OS.
pub(crate) fn unix_kill_targets(
    root: PidWithSpawnedAt,
    snapshot: &ProcessSnapshot,
    self_pid: u32,
) -> Result<Vec<u32>, KillRefusal> {
    if snapshot.is_unknown() {
        return Err(KillRefusal::TableUnknown(format!(
            "stale: {}, empty: {}",
            snapshot.stale,
            snapshot.parent_map.is_empty()
        )));
    }
    if root.pid == 0 || root.spawned_at_unix <= 0 {
        return Err(KillRefusal::RecordUnknown);
    }
    if root.pid == self_pid {
        return Err(KillRefusal::Root(format!(
            "pid {}: refusing to signal the calling process's own tree",
            root.pid
        )));
    }
    let live_unix = *snapshot
        .creation_times
        .get(&root.pid)
        .ok_or(KillRefusal::NotOpenable)?;
    if live_unix <= 0 {
        return Err(KillRefusal::LiveCreationUnknown);
    }
    if !is_same_process(root, live_unix, None) {
        return Err(KillRefusal::PidReused {
            recorded: root,
            live_unix,
            live_ft: 0,
        });
    }
    let mut order = Vec::new();
    let mut seen = std::collections::HashSet::from([root.pid]);
    let mut queue = std::collections::VecDeque::from([(root.pid, live_unix)]);
    while let Some((parent, parent_created)) = queue.pop_front() {
        for &child in snapshot.parent_map.get(&parent).into_iter().flatten() {
            if child == self_pid || !seen.insert(child) {
                continue;
            }
            // Every parent here has a known (> 0) creation time, so an
            // unreadable child (`0`) fails this too.
            let created = snapshot.creation_times.get(&child).copied().unwrap_or(0);
            if created >= parent_created {
                order.push(child);
                queue.push_back((child, created));
            }
        }
    }
    order.reverse();
    order.push(root.pid);
    Ok(order)
}

/// SIGKILL `root` and its descendants ([`unix_kill_targets`]), only while
/// `root.pid` is still the process recorded as `root`, from one fresh read of
/// the shared process table (`process_table::snapshot_fresh`: on Linux the
/// in-process `/proc` walk, no child process). An UNKNOWN table refuses, and
/// is logged: on macOS, which has no `/proc`, every call refuses.
///
/// Returns the number of processes signalled; `0` when there was none.
#[cfg(not(windows))]
pub async fn kill_descendant_tree(root: PidWithSpawnedAt) -> usize {
    let snapshot = super::process_table::snapshot_fresh().await;
    let targets = match unix_kill_targets(root, &snapshot, std::process::id()) {
        Ok(targets) => targets,
        // The common case after `stop()` already ended the tree, and the reuse
        // guard doing its job: neither is a fault.
        Err(why @ (KillRefusal::NotOpenable | KillRefusal::PidReused { .. })) => {
            tracing::debug!(
                "process_capture::health: kill_descendant_tree pid {}: nothing killed: {why}",
                root.pid
            );
            return 0;
        }
        Err(why) => {
            tracing::warn!(
                "process_capture::health: kill_descendant_tree pid {}: nothing killed: {why}",
                root.pid
            );
            return 0;
        }
    };
    // Each signal is bound to the start the table read listed, so a number that
    // was reused since is spared. Only Linux gets here with a table; a row
    // without a start is not signalled.
    targets
        .into_iter()
        .filter(|pid| {
            snapshot
                .start_ticks
                .get(pid)
                .is_some_and(|start| super::port_listeners::end_if_same(*pid, *start))
        })
        .count()
}

/// Check if a port is currently in use (accepting connections).
pub fn is_port_in_use(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let socket = match socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    ) {
        Ok(s) => s,
        Err(_) => return false,
    };

    socket
        .connect_timeout(&addr.into(), Duration::from_millis(500))
        .is_ok()
}

/// Wait for a port to become free (not accepting connections).
/// Returns true if the port is free, false if timeout elapsed.
pub async fn wait_for_port_free(port: u16, timeout: Duration) -> bool {
    let start = std::time::Instant::now();
    let check_interval = Duration::from_millis(200);

    loop {
        if !is_port_in_use(port) {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        tokio::time::sleep(check_interval).await;
    }
}

/// Wait for a port to start accepting connections.
/// Returns true if the port is up, false if timeout elapsed.
pub async fn wait_for_port_ready(port: u16, timeout: Duration) -> bool {
    let start = std::time::Instant::now();
    let check_interval = Duration::from_millis(500);

    loop {
        if is_port_in_use(port) {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        tokio::time::sleep(check_interval).await;
    }
}

/// What freeing a port did, and what it left alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PortFreeing {
    /// The processes that were ended.
    pub(crate) killed: Vec<u32>,
    /// Listeners left alone, because they are not this configuration's own.
    pub(crate) left: Vec<u32>,
    /// The listeners could not be read, so nothing was ended: the reason.
    pub(crate) unknown: Option<String>,
}

/// Free `port` from what this runner itself started: kill the process that
/// owns its LISTENING socket, and that process's tree, while that owner is one
/// of `own` or descends from one, until nothing listens ([`kill_port_owners`]: at most
/// [`PORT_KILL_ROUNDS`] owners, an IPv4 and an IPv6 owner included).
///
/// In-process: no process is created ([`kill_port_owner`] over #2386's
/// Toolhelp walk). The owner and the socket's own creation time come from
/// the in-process listener read alone
/// (`process_table::port_listener_in_process`). When that table is
/// unreadable, or the `QONTINUI_PROCESS_TABLE_IN_PROCESS=0` kill switch is
/// set, nothing is killed and a WARN says why: the kill path creates no
/// process, and the `Get-NetTCPConnection` / `netstat` fallbacks this used to
/// spawn are gone. An owner created after the socket (a reused pid) is
/// refused, System Idle (0), System (4) and this runner are never signalled,
/// and a descendant joins only by #2386's creation-time rule.
///
/// `own` is what was recorded for ONE configuration. A listener of somebody
/// else, or of another managed process, is left alone and named in the answer
/// ([`super::port_listeners::belongs_to`]).
#[cfg(windows)]
pub(crate) async fn kill_port_process(port: u16, own: &[PidWithSpawnedAt]) -> PortFreeing {
    use qontinui_runner_win32::process_tree::Win32Table;
    let own = own.to_vec();
    let outcome = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        let self_pid = std::process::id();
        kill_port_owners(
            &Win32Table,
            port,
            super::process_table::port_listener_in_process,
            |pid, created| {
                // An unreadable table leaves the exact record to decide.
                let table = super::process_table::walk_in_process().unwrap_or_default();
                super::port_listeners::belongs_by_snapshot(&own, pid, created, self_pid, &table)
            },
            self_pid,
            KILL_TIMEOUT,
        )
    })
    .await;
    let kill = match outcome {
        Ok(kill) => kill,
        Err(e) => {
            tracing::warn!(
                "process_capture::health: kill_port_process port {port}: the tree-kill task failed: {e}"
            );
            return PortFreeing {
                unknown: Some(format!("the task that ends processes failed: {e}")),
                ..PortFreeing::default()
            };
        }
    };
    if kill.owner_survived {
        tracing::warn!(
            "process_capture::health: kill_port_process port {port}: an owner survived \
             TerminateProcess (owners {:?}, killed {:?})",
            kill.owners,
            kill.killed
        );
    }
    match &kill.stopped_by {
        Some(KillRefusal::NoListener) => tracing::debug!(
            "process_capture::health: kill_port_process port {port}: no listener left \
             (owners {:?}, killed {:?})",
            kill.owners,
            kill.killed
        ),
        Some(why) => tracing::warn!(
            "process_capture::health: kill_port_process port {port}: stopped (owners {:?}, \
             killed {:?}): {why}",
            kill.owners,
            kill.killed
        ),
        None => tracing::warn!(
            "process_capture::health: kill_port_process port {port}: still listening after \
             {PORT_KILL_ROUNDS} owners (owners {:?}, killed {:?})",
            kill.owners,
            kill.killed
        ),
    }
    let (left, unknown) = match kill.stopped_by {
        Some(KillRefusal::NotOurs { pid } | KillRefusal::Protected(pid)) => (vec![pid], None),
        Some(KillRefusal::ListenerUnknown(why)) => (Vec::new(), Some(why)),
        _ => (Vec::new(), None),
    };
    PortFreeing {
        killed: kill.killed,
        left,
        unknown,
    }
}

/// Free `port` from what this runner itself started: SIGKILL every process
/// that listens on it and is one of `own`, or descends from one through living
/// parents ([`super::port_listeners::belongs_to`]).
///
/// `own` is what was recorded for ONE configuration. A client of the port, a
/// listener of somebody else, one of another managed process, and one whose
/// start time cannot be read are left alone; listeners are named in the answer.
#[cfg(not(windows))]
pub(crate) async fn kill_port_process(port: u16, own: &[PidWithSpawnedAt]) -> PortFreeing {
    let own = own.to_vec();
    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        end_own_listeners(port, &own, super::port_listeners::read_port(port))
    })
    .await
    .unwrap_or_else(|e| PortFreeing {
        unknown: Some(format!("the task that ends processes failed: {e}")),
        ..PortFreeing::default()
    })
}

/// [`kill_port_process`] once the port has been read.
#[cfg(not(windows))]
fn end_own_listeners(port: u16, own: &[PidWithSpawnedAt], read: PortRead) -> PortFreeing {
    use super::port_listeners::{belongs_to, end_if_same, process_facts};
    let mut done = PortFreeing::default();
    let holders = match read {
        PortRead::Free => return done,
        PortRead::Held(pids) => pids,
        PortRead::Unknown(why) => {
            tracing::warn!("process_capture::health: port {port}: nothing ended: {why}");
            done.unknown = Some(why);
            return done;
        }
    };
    let self_pid = std::process::id();
    // Decided for every holder before the first signal: ending a parent takes
    // away the chain its child is recognised by.
    let mut to_end = Vec::new();
    for pid in holders {
        // The start that ownership is judged by is the one the signal is bound
        // to: a process that takes over the number in between is spared.
        let stamp = process_facts(pid).map_or(0, |f| f.stamp);
        let same_start = |p: u32| process_facts(p).filter(|f| p != pid || f.stamp == stamp);
        if belongs_to(own, pid, self_pid, same_start) {
            to_end.push((pid, stamp));
        } else {
            tracing::warn!(
                "process_capture::health: port {port}: pid {pid} was left alone: this runner \
                 has no record of having started it here"
            );
            done.left.push(pid);
        }
    }
    for (pid, stamp) in to_end {
        if end_if_same(pid, stamp) {
            done.killed.push(pid);
        } else {
            tracing::debug!(
                "process_capture::health: port {port}: pid {pid} was gone before the signal"
            );
        }
    }
    done
}

/// Free `port` of what is left from an earlier run of the configuration `id`:
/// [`kill_port_process`] with what `recorded` holds for that id alone. The
/// record outlives the process; `runtime.descendant_pids` is cleared at its
/// exit, and a leftover is met only after that.
pub(crate) async fn end_leftover_of(
    id: &str,
    port: u16,
    recorded: &super::orphan_state::OrphanState,
) -> PortFreeing {
    let own = recorded.trees.get(id).map_or(&[][..], Vec::as_slice);
    kill_port_process(port, own).await
}

/// Freeing a port, on real sockets and real processes.
#[cfg(test)]
mod port_owner_tests {
    use crate::process_capture::port_listeners::{read_port, PortRead};

    /// A loaded machine can use up the budget of one read.
    fn answered(port: u16) -> PortRead {
        // Two equal reads, for the reason `port_kill_tests::holders` gives.
        let mut last = read_port(port);
        for _ in 0..30 {
            let next = read_port(port);
            if next == last && !matches!(next, PortRead::Unknown(_)) {
                return next;
            }
            last = next;
        }
        panic!("port {port} could not be read: {last:?}");
    }

    #[test]
    fn a_port_nobody_listens_on_reads_free_and_an_own_listener_reads_held() {
        // Another test or process may take the number once it is let go, so one
        // of a few numbers has to read free.
        let freed = (0..10).any(|_| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a listener");
            let port = listener.local_addr().expect("listener address").port();
            assert_eq!(answered(port), PortRead::Held(vec![std::process::id()]));
            drop(listener);
            answered(port) == PortRead::Free
        });
        assert!(freed, "no released port read free");
    }
}

#[cfg(all(test, unix))]
mod port_kill_tests {
    use super::*;
    use crate::process_capture::orphan_state;
    use crate::process_capture::port_listeners::{
        end_if_same, holders_under, process_facts, read_port_within, LiveRecord,
    };
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::process::{Child, Command, Stdio};

    /// Reading who holds a port looks at every process, which on a loaded
    /// machine takes longer than the runner waits. These tests are about whom
    /// the read names.
    const LOOKUP: Duration = Duration::from_secs(300);

    /// A child that is ended with the test, however the test ends.
    struct Held(Child);

    impl Held {
        fn pid(&self) -> u32 {
            self.0.id()
        }
        fn record(&self) -> PidWithSpawnedAt {
            record_of(self.pid())
        }
        fn alive(&mut self) -> bool {
            self.0.try_wait().unwrap().is_none()
        }
        /// The signal that ended it.
        fn ended_by(&mut self) -> Option<i32> {
            std::os::unix::process::ExitStatusExt::signal(&self.0.wait().unwrap())
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn record_of(pid: u32) -> PidWithSpawnedAt {
        LiveRecord::of(pid)
            .expect("a live process has a start time")
            .record
    }

    /// A process a child of this one started, ended with the test too.
    struct Grandchild(LiveRecord);

    impl Grandchild {
        /// Its number is the first line `parent` prints.
        fn of(parent: &mut Held) -> Self {
            let mut line = String::new();
            BufReader::new(parent.0.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            Self(LiveRecord::of(line.trim().parse().unwrap()).expect("it lives"))
        }
        fn pid(&self) -> u32 {
            self.0.record.pid
        }
    }

    impl Drop for Grandchild {
        fn drop(&mut self) {
            end_if_same(self.pid(), self.0.stamp);
        }
    }

    fn command(program: &str, args: &[&str]) -> Command {
        let mut command = crate::process_helpers::no_window(program);
        command.args(args);
        command
    }

    fn listener() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    /// Start `command` with `listener` as its stdin; this process keeps no copy.
    fn holding(listener: TcpListener, mut command: Command) -> Held {
        let stdin = Stdio::from(std::os::fd::OwnedFd::from(listener));
        Held(command.stdin(stdin).spawn().unwrap())
    }

    /// Who holds `port`, once two reads agree: a child another test is just
    /// starting has this process's sockets until it runs its own program.
    fn holders(port: u16) -> PortRead {
        let mut last = read_port_within(port, LOOKUP);
        for _ in 0..100 {
            let next = read_port_within(port, LOOKUP);
            if next == last {
                return next;
            }
            last = next;
        }
        panic!("the holders of port {port} keep changing: {last:?}");
    }

    fn free(port: u16, own: &[PidWithSpawnedAt]) -> PortFreeing {
        end_own_listeners(port, own, holders(port))
    }

    /// The client is started first, so it has the lower number, which is the
    /// one a bare `lsof -i :<port>` prints first.
    #[test]
    fn port_kill_ends_the_server_and_spares_a_client_with_a_lower_number() {
        let (socket, port) = listener();
        let script =
            format!("read -r _; exec 3<>/dev/tcp/127.0.0.1/{port}; echo up; read -t 900 -u 3");
        let mut client = Held(
            command("bash", &["-c", &script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut server = holding(socket, command("sleep", &["900"]));
        client.0.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        let mut line = String::new();
        BufReader::new(client.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "up\n", "the client is connected");

        // Both are recorded, so only listening tells them apart.
        let own = [client.record(), server.record()];
        let done = free(port, &own);
        assert_eq!(done.killed, [server.pid()]);
        assert_eq!(server.ended_by(), Some(libc::SIGKILL));
        assert!(client.alive(), "a client of the port was ended");
    }

    #[test]
    fn port_kill_spares_a_listener_this_runner_did_not_start() {
        let (socket, port) = listener();
        let mut stranger = holding(socket, command("sleep", &["900"]));
        let ours = Held(command("sleep", &["900"]).spawn().unwrap());

        for own in [vec![], vec![ours.record()]] {
            let done = free(port, &own);
            assert_eq!(done.killed, [0u32; 0]);
            assert_eq!(done.left, [stranger.pid()], "and it is named");
        }
        // Its number is recorded, for a process that started at another time.
        let mut reused = stranger.record();
        reused.spawned_at_unix -= 60;
        assert_eq!(free(port, &[reused]).left, [stranger.pid()]);
        assert!(stranger.alive());
    }

    #[test]
    fn port_kill_spares_this_process() {
        let (_socket, port) = listener();
        let me = record_of(std::process::id());
        assert_eq!(free(port, &[me]).left, [std::process::id()]);
    }

    /// Two managed processes: a wrapper and the listener it started, and
    /// another one. The port is freed from the first one's record only.
    #[test]
    fn port_kill_spares_a_listener_of_another_managed_process() {
        let (socket, port) = listener();
        // The child is ended first. The wrapper then stops itself, so that it
        // cannot exit before its own signal.
        let script = "sleep 900 <&0 & echo $!; wait; kill -STOP $$";
        let mut wrapper = holding(socket, {
            let mut c = command("bash", &["-c", script]);
            c.stdout(Stdio::piped());
            c
        });
        let child = Grandchild::of(&mut wrapper);
        let service = child.pid();
        let other = Held(command("sleep", &["900"]).spawn().unwrap());

        let spared = free(port, &[other.record()]);
        assert_eq!(spared.killed, [0u32; 0]);
        assert_eq!(sorted(spared.left), sorted(vec![wrapper.pid(), service]));
        assert!(wrapper.alive() && process_facts(service).is_some());

        // While the wrapper lives, the listener under it can be recorded; for
        // another process there is nothing to record.
        let under = holders_under(wrapper.record(), holders(port));
        assert!(under.contains(&child.0.record), "{under:?}");
        assert_eq!(holders_under(other.record(), holders(port)), []);

        // The wrapper alone is recorded; its child is known by the living chain.
        let done = free(port, &[wrapper.record()]);
        assert_eq!(sorted(done.killed), sorted(vec![wrapper.pid(), service]));
        assert_eq!(wrapper.ended_by(), Some(libc::SIGKILL));
        wait_gone(service);
    }

    /// The wrapper has exited, so nothing but the persisted record says whose
    /// the listener is. Starting another configuration on the port spares it.
    #[tokio::test(flavor = "multi_thread")]
    async fn port_kill_ends_a_leftover_of_the_same_configuration_only() {
        let (socket, port) = listener();
        let mut wrapper = holding(socket, {
            let mut c = command("bash", &["-c", "sleep 900 <&0 >&2 & echo $!"]);
            c.stdout(Stdio::piped());
            c
        });
        let leftover = Grandchild::of(&mut wrapper);
        assert!(wrapper.0.wait().unwrap().success());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("process_tree_state.json");
        let mut state = orphan_state::OrphanState::new();
        state
            .trees
            .insert("svc".to_string(), vec![leftover.0.record]);
        orphan_state::save_to(&file, &state).unwrap();
        let state = orphan_state::load_from(&file);

        let spared = end_leftover("other", port, &state).await;
        assert_eq!(spared.killed, [0u32; 0]);
        assert_eq!(spared.left, [leftover.pid()]);
        let done = end_leftover("svc", port, &state).await;
        assert_eq!(done.killed, [leftover.pid()]);
        wait_gone(leftover.pid());
    }

    /// [`end_leftover_of`], again while the port could not be read: a loaded
    /// machine can use up the budget of one read.
    async fn end_leftover(id: &str, port: u16, state: &orphan_state::OrphanState) -> PortFreeing {
        for _ in 0..30 {
            let done = end_leftover_of(id, port, state).await;
            if done.unknown.is_none() {
                return done;
            }
        }
        panic!("port {port} could not be read");
    }

    /// The number is looked up, its process is replaced, and only then comes
    /// the signal: another start under the same number is spared.
    #[test]
    fn port_kill_spares_a_holder_that_took_over_the_number() {
        let (socket, port) = listener();
        let mut holder = holding(socket, command("sleep", &["900"]));
        let stamp = process_facts(holder.pid()).unwrap().stamp;
        assert!(!end_if_same(holder.pid(), stamp - 1), "an earlier process");
        assert!(!end_if_same(holder.pid(), 0), "a start nobody could read");
        assert!(holder.alive());
        assert_eq!(holders(port), PortRead::Held(vec![holder.pid()]));
        assert!(end_if_same(holder.pid(), stamp));
        assert_eq!(holder.ended_by(), Some(libc::SIGKILL));
    }

    /// A program without read permission runs, but its descriptors are hidden
    /// from its own user, as another user's are.
    #[cfg(target_os = "linux")]
    #[test]
    fn port_kill_ends_nothing_when_the_holder_is_hidden() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: nothing is hidden from root");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("sleep");
        // Copied by another process: a file this one has open for writing
        // could be inherited by a child of another test, and then not run.
        let copied = command("cp", &["/bin/sleep", program.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(copied.success());
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o111)).unwrap();
        let (socket, port) = listener();
        let mut hidden = holding(socket, command(program.to_str().unwrap(), &["900"]));

        let read = holders(port);
        assert!(matches!(read, PortRead::Unknown(_)), "{read:?}");
        let done = end_own_listeners(port, &[hidden.record()], read);
        assert_eq!(done.killed, [0u32; 0]);
        assert!(done.unknown.is_some());
        assert!(hidden.alive());
    }

    fn sorted(mut pids: Vec<u32>) -> Vec<u32> {
        pids.sort_unstable();
        pids
    }

    fn wait_gone(pid: u32) {
        for _ in 0..600 {
            if process_facts(pid).is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("process {pid} is still there");
    }
}

/// The Windows arms of the three helpers that used to create a process per
/// call (a `netstat` child for the port owner, a PowerShell/WMI child for the
/// tree kill, a PowerShell child with a `netstat` fallback for the port kill),
/// and the shared kill code they now run, create none — and the port kill's
/// listener read takes no external fallback. The Unix tree kill is pinned to
/// its identity-checked targets (`unix_kill_targets`) from one fresh table
/// read, since `stop()` reaches it too. Read from the files' own source,
/// as #2386's `process_tree_termination_source_creates_no_process` is: a
/// runtime census cannot prove the absence, because a child that already
/// exited is listed nowhere.
#[cfg(test)]
mod windows_arms_create_no_process {
    const HEALTH: &str = include_str!("health.rs");
    const PROCESS_TABLE: &str = include_str!("process_table.rs");
    const PORT_LISTENERS: &str = include_str!("port_listeners.rs");

    /// The item whose signature line starts with `signature` (at column 0),
    /// from that line to its closing `}` at column 0, searched in the
    /// production half of `src` (above its first `#[cfg(test)]`); with
    /// `under`, only an item directly under that line (a platform arm's
    /// `#[cfg(...)]`). Panics when there is none, so a renamed or deleted item
    /// is red, not vacuous.
    fn item(src: &str, signature: &str, under: Option<&str>) -> String {
        let mut prev = "";
        let mut item: Vec<&str> = Vec::new();
        for line in src.lines().take_while(|l| l.trim() != "#[cfg(test)]") {
            if item.is_empty() {
                if line.starts_with(signature) && under.is_none_or(|u| prev.trim() == u) {
                    item.push(line);
                }
                prev = line;
                continue;
            }
            item.push(line);
            if line == "}" {
                return item.join("\n");
            }
        }
        panic!("no complete `{signature}` item (under {under:?}) in the production half");
    }

    #[test]
    fn health_windows_port_owner_and_tree_kills_create_no_process() {
        const WIN: Option<&str> = Some("#[cfg(windows)]");
        const UNIX: Option<&str> = Some("#[cfg(not(windows))]");
        let items: [(&str, &str, Option<&str>, &[&str]); 8] = [
            (
                PORT_LISTENERS,
                "pub fn read_port(",
                WIN,
                &["super::process_table::port_owner(port)"],
            ),
            (
                HEALTH,
                "pub async fn kill_descendant_tree(",
                WIN,
                &["kill_tree_if_same(", "Win32Table"],
            ),
            (
                HEALTH,
                "pub async fn kill_descendant_tree(",
                UNIX,
                // The identity-checked targets, from one fresh table read.
                &["unix_kill_targets(", "process_table::snapshot_fresh()"],
            ),
            (
                HEALTH,
                "pub(crate) fn unix_kill_targets(",
                None,
                &["is_same_process(", "is_unknown()"],
            ),
            (
                HEALTH,
                "pub(crate) async fn kill_port_process(",
                WIN,
                // The owner read with NO external fallback: the kill path
                // creates no process.
                &[
                    "kill_port_owners(",
                    "Win32Table",
                    "process_table::port_listener_in_process",
                    "port_listeners::belongs_by_snapshot(",
                ],
            ),
            (
                HEALTH,
                "pub(crate) fn kill_port_owner<",
                None,
                &["kill_tree_from(", "bind_ft", "owns(owner, created)"],
            ),
            (HEALTH, "fn kill_tree_from<", None, &["walk(&gated"]),
            (
                PROCESS_TABLE,
                "pub(crate) fn port_listener_in_process(",
                None,
                &["platform::listening_port_listener("],
            ),
        ];
        for (src, signature, under, needed) in items {
            let item = item(src, signature, under);
            // The positive half first: an absence alone would pass on an item
            // that does nothing at all.
            for needed in needed {
                assert!(
                    item.contains(needed),
                    "`{signature}` no longer goes through `{needed}`:\n{item}"
                );
            }
            let code = item
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
                .to_ascii_lowercase();
            for forbidden in [
                "command",
                "no_window",
                "run_probe",
                "powershell",
                "pwsh",
                "netstat",
                "get-ciminstance",
                "get-nettcpconnection",
                "stop-process",
                "taskkill",
                "fallback",
            ] {
                assert!(
                    !code.contains(forbidden),
                    "`{forbidden}` in `{signature}`: it creates a process again:\n{item}"
                );
            }
        }
    }
}

/// The kills against a scripted table, on every OS: the root's identity,
/// the table-readability guard, the descendant rule, the port owner's proof
/// against the socket, the owner loop, and `stop()`'s port sequence — with no
/// real process.
#[cfg(test)]
mod kill_tree_tests {
    use super::*;
    use crate::process_capture::process_table::unix_secs_to_filetime;
    use std::cell::RefCell;

    /// This process, as the scripted table lists it.
    const SELF: u32 = 1;
    /// The Unix second the recorded root was created in.
    const T: i64 = 1_715_911_000;
    const BUDGET: Duration = Duration::from_secs(5);
    const PORT: u16 = 41_234;

    fn ft(unix: i64) -> u64 {
        unix_secs_to_filetime(u64::try_from(unix).expect("a positive Unix second"))
    }

    /// The port kill where every owner is the runner's own: these tests are
    /// about the other proofs. `kill_port_owner_leaves_what_is_not_ours` is
    /// about that one.
    fn kill_port_owner<T, R>(
        table: &T,
        port: u16,
        read: R,
        self_pid: u32,
        budget: Duration,
    ) -> Result<Reaped, KillRefusal>
    where
        T: ProcessTable,
        R: FnOnce(u16) -> Result<Option<ListenerOwner>, String>,
    {
        super::kill_port_owner(table, port, read, |_, _| true, self_pid, budget)
    }

    fn kill_port_owners<T, R>(
        table: &T,
        port: u16,
        read: R,
        self_pid: u32,
        budget: Duration,
    ) -> PortKill
    where
        T: ProcessTable,
        R: FnMut(u16) -> Result<Option<ListenerOwner>, String>,
    {
        super::kill_port_owners(table, port, read, |_, _| true, self_pid, budget)
    }

    /// The root (10), its child (11) and grandchild (12), and a stranger (13)
    /// that lists the root's pid as its parent but is older than the root: its
    /// real parent died and the pid was reused by the root.
    fn tree() -> Vec<(u32, u32, u64)> {
        vec![
            (10, 5, ft(T)),
            (11, 10, ft(T + 1)),
            (12, 11, ft(T + 2)),
            (13, 10, ft(T - 100)),
        ]
    }

    /// A second-granular record (no FILETIME) of pid 10.
    fn record(spawned_at_unix: i64) -> PidWithSpawnedAt {
        PidWithSpawnedAt {
            pid: 10,
            spawned_at_unix,
            spawned_at_ft: None,
        }
    }

    /// The listener on `PORT`, owned by `pid`, its socket created 46 ms after
    /// the root (the gap measured between a process and its listener).
    fn listener(pid: u32) -> ListenerOwner {
        ListenerOwner {
            pid,
            bind_ft: ft(T) + 460_516,
        }
    }

    /// How the scripted table answers a snapshot.
    #[derive(Clone, Copy)]
    enum Snap {
        Readable,
        Fails,
        OmitsSelf,
    }

    /// Rows are `(pid, parent pid, creation FILETIME)`; a terminated process
    /// leaves the table. A handle is `(pid, creation)`: the identity an open
    /// handle pins. An `unkillable` pid refuses `terminate`; an `exited` pid
    /// is a zombie — openable, already exited, and (like Toolhelp) not listed.
    struct Scripted {
        rows: RefCell<Vec<(u32, u32, u64)>>,
        snap: Snap,
        unkillable: Vec<u32>,
        exited: Vec<u32>,
        terminated: RefCell<Vec<u32>>,
    }

    impl Scripted {
        fn new(snap: Snap, rows: &[(u32, u32, u64)]) -> Self {
            let mut all = vec![(SELF, 0, ft(T - 10_000))];
            all.extend_from_slice(rows);
            Scripted {
                rows: RefCell::new(all),
                snap,
                unkillable: Vec::new(),
                exited: Vec::new(),
                terminated: RefCell::default(),
            }
        }

        fn terminated(&self) -> Vec<u32> {
            self.terminated.borrow().clone()
        }

        fn listed(&self, pid: u32) -> bool {
            self.rows.borrow().iter().any(|r| r.0 == pid)
        }
    }

    impl ProcessTable for Scripted {
        type Handle = (u32, u64);
        fn now(&self) -> u64 {
            ft(T + 3_600)
        }
        fn snapshot(&self) -> std::io::Result<Vec<(u32, u32)>> {
            let rows = self.rows.borrow();
            let live = rows.iter().filter(|r| !self.exited.contains(&r.0));
            match self.snap {
                Snap::Fails => Err(std::io::Error::other(
                    "scripted: the snapshot is unreadable",
                )),
                Snap::Readable => Ok(live.map(|r| (r.0, r.1)).collect()),
                Snap::OmitsSelf => Ok(live.filter(|r| r.0 != SELF).map(|r| (r.0, r.1)).collect()),
            }
        }
        fn open(&self, pid: u32) -> Option<(u32, u64)> {
            self.rows
                .borrow()
                .iter()
                .find(|r| r.0 == pid)
                .map(|r| (r.0, r.2))
        }
        fn creation_time(&self, h: &(u32, u64)) -> Option<u64> {
            Some(h.1)
        }
        fn terminate(&self, h: &(u32, u64)) -> bool {
            if self.unkillable.contains(&h.0) || self.exited.contains(&h.0) {
                return false;
            }
            let mut rows = self.rows.borrow_mut();
            let before = rows.len();
            rows.retain(|r| (r.0, r.2) != *h);
            let ended = rows.len() < before;
            if ended {
                self.terminated.borrow_mut().push(h.0);
            }
            ended
        }
        fn has_exited(&self, h: &(u32, u64)) -> bool {
            self.exited.contains(&h.0) || !self.rows.borrow().iter().any(|r| (r.0, r.2) == *h)
        }
    }

    // ── kill_tree_if_same ───────────────────────────────────────────────────

    #[test]
    fn health_tree_kill_ends_the_recorded_tree_descendants_first_and_spares_a_stranger() {
        let table = Scripted::new(Snap::Readable, &tree());
        let reaped = kill_tree_if_same(&table, record(T), SELF, BUDGET)
            .expect("the recorded process, from a readable table");
        assert_eq!(
            reaped,
            Reaped {
                killed: vec![12, 11, 10],
                root_survived: false,
                descendants_unreached: None,
            }
        );
        assert_eq!(table.terminated(), vec![12, 11, 10]);
        assert!(
            table.listed(13),
            "a process older than the root is not its child"
        );
    }

    #[test]
    fn health_tree_kill_compares_an_exact_filetime_exactly() {
        // The same Unix second, one 100 ns tick apart: the 2 s window would
        // pass it, the FILETIME comparison does not.
        let exact = |created: u64| PidWithSpawnedAt {
            pid: 10,
            spawned_at_unix: T,
            spawned_at_ft: Some(created),
        };
        let table = Scripted::new(Snap::Readable, &tree());
        assert!(matches!(
            kill_tree_if_same(&table, exact(ft(T) + 1), SELF, BUDGET),
            Err(KillRefusal::PidReused { .. })
        ));
        assert!(table.terminated().is_empty(), "{:?}", table.terminated());
        let reaped =
            kill_tree_if_same(&table, exact(ft(T)), SELF, BUDGET).expect("the exact creation time");
        assert_eq!(reaped.killed, vec![12, 11, 10]);
    }

    #[test]
    fn health_tree_kill_refuses_a_pid_that_names_a_different_process_now() {
        let table = Scripted::new(Snap::Readable, &tree());
        assert!(matches!(
            kill_tree_if_same(&table, record(T - 3), SELF, BUDGET),
            Err(KillRefusal::PidReused { live_unix: T, .. })
        ));
        assert_eq!(
            kill_tree_if_same(&table, record(0), SELF, BUDGET),
            Err(KillRefusal::RecordUnknown)
        );
        let no_pid = PidWithSpawnedAt {
            pid: 0,
            spawned_at_unix: T,
            spawned_at_ft: Some(ft(T)),
        };
        assert_eq!(
            kill_tree_if_same(&table, no_pid, SELF, BUDGET),
            Err(KillRefusal::RecordUnknown),
            "a record naming pid 0 is unknown, whatever its creation time"
        );
        assert!(
            table.terminated().is_empty(),
            "nothing is signalled for a pid that is not the recorded process: {:?}",
            table.terminated()
        );
    }

    #[test]
    fn health_tree_kill_signals_only_the_proven_root_when_the_table_is_unreadable() {
        for (snap, why) in [
            (Snap::Fails, "unreadable"),
            (Snap::OmitsSelf, "did not list this process"),
        ] {
            let table = Scripted::new(snap, &tree());
            let reaped = kill_tree_if_same(&table, record(T), SELF, BUDGET)
                .expect("the proven root is still ended");
            assert_eq!(reaped.killed, vec![10], "{why}");
            assert!(
                reaped
                    .descendants_unreached
                    .as_deref()
                    .is_some_and(|d| d.contains(why)),
                "{reaped:?}"
            );
            assert!(
                table.listed(11) && table.listed(12),
                "{why}: descendants are not reached"
            );
        }
    }

    #[test]
    fn health_tree_kill_reports_a_root_that_survives() {
        let mut table = Scripted::new(Snap::Readable, &tree());
        table.unkillable.push(10);
        assert_eq!(
            kill_tree_if_same(&table, record(T), SELF, BUDGET),
            Ok(Reaped {
                killed: vec![12, 11],
                root_survived: true,
                descendants_unreached: None,
            })
        );
    }

    #[test]
    fn health_tree_kill_refuses_an_unreadable_live_creation_time() {
        let table = Scripted::new(Snap::Readable, &[(10, 5, 0), (11, 10, ft(T + 1))]);
        assert_eq!(
            kill_tree_if_same(&table, record(T), SELF, BUDGET),
            Err(KillRefusal::LiveCreationUnknown)
        );
        assert!(table.terminated().is_empty(), "{:?}", table.terminated());
    }

    #[test]
    fn health_tree_kill_signals_nothing_for_an_exited_pid_or_this_process() {
        let table = Scripted::new(Snap::Readable, &tree());
        let gone = PidWithSpawnedAt {
            pid: 99,
            spawned_at_unix: T,
            spawned_at_ft: None,
        };
        assert_eq!(
            kill_tree_if_same(&table, gone, SELF, BUDGET),
            Err(KillRefusal::NotOpenable)
        );
        let me = PidWithSpawnedAt {
            pid: SELF,
            spawned_at_unix: T - 10_000,
            spawned_at_ft: None,
        };
        assert!(
            matches!(
                kill_tree_if_same(&table, me, SELF, BUDGET),
                Err(KillRefusal::Root(_))
            ),
            "this process is never a root"
        );
        assert!(table.terminated().is_empty(), "{:?}", table.terminated());
    }

    /// W2: a tracked descendant is alive only AS ITSELF. A reused pid (a
    /// different creation time) reads as dead; a record with no creation
    /// time passes on liveness; an unreadable live time is not proof.
    #[test]
    fn health_tracked_identity_reads_a_reused_pid_as_dead() {
        let exact = PidWithSpawnedAt {
            pid: 12,
            spawned_at_unix: T,
            spawned_at_ft: Some(ft(T) + 3),
        };
        assert!(tracked_is_same(exact, Some(T), Some(ft(T) + 3)));
        assert!(
            !tracked_is_same(exact, Some(T), Some(ft(T) + 4)),
            "W1 died and W2 got its pid in the same second"
        );
        assert!(tracked_is_same(record(T), Some(T + 2), None));
        assert!(
            !tracked_is_same(record(T), Some(T + 30), None),
            "a reused pid"
        );
        assert!(
            !tracked_is_same(record(T), None, None),
            "an unreadable live time"
        );
        assert!(
            tracked_is_same(record(0), None, None),
            "no recorded creation time: liveness alone decides"
        );
    }

    /// A zombie (`Z`) or a dead task (`X`) reads as dead even though its pid
    /// is still listed; running and sleeping states read as alive.
    #[test]
    fn health_a_zombie_reads_as_dead() {
        for state in ['Z', 'X', 'x'] {
            assert!(!proc_state_is_alive(state), "{state}");
        }
        for state in ['R', 'S', 'D', 'T', 'I'] {
            assert!(proc_state_is_alive(state), "{state}");
        }
    }

    #[test]
    fn health_same_process_is_exact_on_filetimes_and_within_two_seconds_otherwise() {
        let secs = |unix| PidWithSpawnedAt {
            pid: 10,
            spawned_at_unix: unix,
            spawned_at_ft: None,
        };
        // Second-granular arm.
        assert!(is_same_process(secs(T), T, None));
        assert!(is_same_process(secs(T), T + 2, Some(ft(T + 2))));
        assert!(is_same_process(secs(T), T - 2, None));
        assert!(!is_same_process(secs(T), T + 3, None));
        assert!(!is_same_process(secs(T), T - 3, None));
        assert!(!is_same_process(secs(0), 0, None), "both unknown");
        assert!(!is_same_process(secs(0), T, None), "recorded unknown");
        assert!(!is_same_process(secs(T), 0, None), "live unknown");
        // Exact arm: both sides carry a FILETIME.
        let exact = PidWithSpawnedAt {
            pid: 10,
            spawned_at_unix: T,
            spawned_at_ft: Some(ft(T) + 7),
        };
        assert!(is_same_process(exact, T, Some(ft(T) + 7)));
        assert!(
            !is_same_process(exact, T, Some(ft(T) + 8)),
            "one tick apart in the same second is a different process"
        );
        assert!(
            is_same_process(exact, T, None),
            "no live FILETIME: the 2 s window decides"
        );
    }

    // ── unix_kill_targets (the Unix tree kill) ──────────────────────────────

    /// A readable Unix table: rows are `(pid, parent pid, creation Unix
    /// seconds)`, `0` = unreadable.
    fn unix_table(rows: &[(u32, u32, i64)]) -> ProcessSnapshot {
        let mut snap = ProcessSnapshot {
            stale: false,
            ..ProcessSnapshot::default()
        };
        for &(pid, ppid, created) in rows {
            snap.parent_map.entry(ppid).or_default().push(pid);
            snap.creation_times.insert(pid, created);
        }
        snap
    }

    /// Root 10 with child 11 and grandchild 12; this process listed under 11;
    /// a stranger (13) older than the root under the root's pid; a child (14)
    /// whose creation time is unreadable.
    fn unix_tree() -> ProcessSnapshot {
        unix_table(&[
            (SELF, 11, T + 5),
            (10, 5, T),
            (11, 10, T + 1),
            (12, 11, T + 2),
            (13, 10, T - 100),
            (14, 10, 0),
        ])
    }

    #[test]
    fn health_unix_tree_kill_targets_the_recorded_tree_only() {
        assert_eq!(
            unix_kill_targets(record(T), &unix_tree(), SELF),
            Ok(vec![12, 11, 10]),
            "descendants deepest first, the root last; not this process, not a \
             stranger older than its parent, not an unreadable child"
        );
        assert_eq!(
            unix_kill_targets(record(T + 2), &unix_tree(), SELF),
            Ok(vec![12, 11, 10]),
            "a second-granular record within 2 s is the same process"
        );
    }

    #[test]
    fn health_unix_tree_kill_refuses_a_reused_pid_and_anything_unknown() {
        let tree = unix_tree();
        assert!(matches!(
            unix_kill_targets(record(T - 3), &tree, SELF),
            Err(KillRefusal::PidReused { live_unix: T, .. })
        ));
        assert_eq!(
            unix_kill_targets(record(0), &tree, SELF),
            Err(KillRefusal::RecordUnknown)
        );
        let no_pid = PidWithSpawnedAt {
            pid: 0,
            spawned_at_unix: T,
            spawned_at_ft: None,
        };
        assert_eq!(
            unix_kill_targets(no_pid, &tree, SELF),
            Err(KillRefusal::RecordUnknown)
        );
        let gone = PidWithSpawnedAt {
            pid: 99,
            spawned_at_unix: T,
            spawned_at_ft: None,
        };
        assert_eq!(
            unix_kill_targets(gone, &tree, SELF),
            Err(KillRefusal::NotOpenable)
        );
        let unreadable = unix_table(&[(SELF, 0, T - 10_000), (10, 5, 0)]);
        assert_eq!(
            unix_kill_targets(record(T), &unreadable, SELF),
            Err(KillRefusal::LiveCreationUnknown)
        );
        let me = PidWithSpawnedAt {
            pid: SELF,
            spawned_at_unix: T + 5,
            spawned_at_ft: None,
        };
        assert!(matches!(
            unix_kill_targets(me, &tree, SELF),
            Err(KillRefusal::Root(_))
        ));
        // A stale table, and the empty one a host without `/proc` (macOS)
        // produces, are UNKNOWN: nothing is a target.
        let stale = ProcessSnapshot {
            stale: true,
            ..unix_tree()
        };
        assert!(matches!(
            unix_kill_targets(record(T), &stale, SELF),
            Err(KillRefusal::TableUnknown(_))
        ));
        let no_proc = ProcessSnapshot {
            stale: false,
            ..ProcessSnapshot::default()
        };
        assert!(matches!(
            unix_kill_targets(record(T), &no_proc, SELF),
            Err(KillRefusal::TableUnknown(_))
        ));
    }

    // ── kill_port_owner ─────────────────────────────────────────────────────

    #[test]
    fn health_port_kill_ends_the_owner_tree_and_spares_a_stranger() {
        let table = Scripted::new(Snap::Readable, &tree());
        let reaped = kill_port_owner(&table, PORT, |_| Ok(Some(listener(10))), SELF, BUDGET)
            .expect("a live owner created before its socket, from readable tables");
        assert_eq!(
            reaped,
            Reaped {
                killed: vec![12, 11, 10],
                root_survived: false,
                descendants_unreached: None,
            }
        );
        assert!(
            table.listed(13),
            "a process older than the owner is not its child"
        );
    }

    /// The owner is proven against its socket, and is asked about by its own
    /// creation time; it is not one of ours, so nothing is signalled.
    #[test]
    fn kill_port_owner_leaves_what_is_not_ours() {
        let table = Scripted::new(Snap::Readable, &tree());
        let asked = RefCell::new(Vec::new());
        let kill = super::kill_port_owners(
            &table,
            PORT,
            |_| Ok(Some(listener(10))),
            |pid, created| {
                asked.borrow_mut().push((pid, created));
                false
            },
            SELF,
            BUDGET,
        );
        assert_eq!(kill.stopped_by, Some(KillRefusal::NotOurs { pid: 10 }));
        assert!(kill.killed.is_empty());
        assert!(table.terminated().is_empty(), "{:?}", table.terminated());
        assert_eq!(asked.into_inner(), vec![(10, ft(T))]);
    }

    #[test]
    fn health_port_kill_reaches_the_child_of_an_exited_but_openable_owner() {
        // Measured 2026-10-30: the listener table keeps naming the exited
        // owner, and the exited owner stayed openable. The walk's exited-root
        // path then ends the child that holds the socket.
        let mut table = Scripted::new(Snap::Readable, &[(10, 5, ft(T)), (11, 10, ft(T + 1))]);
        table.exited.push(10);
        let reaped = kill_port_owner(&table, PORT, |_| Ok(Some(listener(10))), SELF, BUDGET)
            .expect("an exited owner that can still be opened");
        assert_eq!(reaped.killed, vec![11]);
        assert!(!reaped.root_survived);
    }

    #[test]
    fn health_port_kill_refuses_this_process_and_system_pids() {
        // System (4) is listed and openable here, so only the refusal keeps it.
        let mut rows = tree();
        rows.push((4, 0, ft(T - 20_000)));
        for pid in [SELF, 0, 4] {
            let table = Scripted::new(Snap::Readable, &rows);
            assert_eq!(
                kill_port_owner(&table, PORT, move |_| Ok(Some(listener(pid))), SELF, BUDGET),
                Err(KillRefusal::Protected(pid)),
                "pid {pid}"
            );
            assert!(
                table.terminated().is_empty(),
                "pid {pid}: {:?}",
                table.terminated()
            );
        }
    }

    #[test]
    fn health_port_kill_refuses_an_unreadable_read() {
        // The listener table cannot be read: no owner is guessed.
        let table = Scripted::new(Snap::Readable, &tree());
        let unreadable = || "scripted: the listener table is unreadable".to_string();
        assert_eq!(
            kill_port_owner(&table, PORT, |_| Err(unreadable()), SELF, BUDGET),
            Err(KillRefusal::ListenerUnknown(unreadable()))
        );
        assert!(table.terminated().is_empty(), "{:?}", table.terminated());
        // The owner was read, but the process table cannot be: unlike the tree
        // kill, not even the owner is signalled.
        for snap in [Snap::Fails, Snap::OmitsSelf] {
            let table = Scripted::new(snap, &tree());
            assert!(matches!(
                kill_port_owner(&table, PORT, |_| Ok(Some(listener(10))), SELF, BUDGET),
                Err(KillRefusal::TableUnknown(_))
            ));
            assert!(table.terminated().is_empty(), "{:?}", table.terminated());
        }
    }

    #[test]
    fn health_port_kill_proves_the_owner_against_the_socket_creation_time() {
        // Pid 20 was created AFTER the socket: the owner that created it has
        // exited and the pid is a stranger's, whenever it was reused.
        let mut rows = tree();
        rows.push((20, 5, ft(T + 7_200)));
        let table = Scripted::new(Snap::Readable, &rows);
        assert_eq!(
            kill_port_owner(&table, PORT, |_| Ok(Some(listener(20))), SELF, BUDGET),
            Err(KillRefusal::CreatedAfterBind { pid: 20 })
        );
        // A row with no socket creation time proves nothing.
        let unbound = ListenerOwner {
            pid: 10,
            bind_ft: 0,
        };
        assert_eq!(
            kill_port_owner(&table, PORT, |_| Ok(Some(unbound)), SELF, BUDGET),
            Err(KillRefusal::BindTimeUnknown { pid: 10 })
        );
        assert!(table.terminated().is_empty(), "{:?}", table.terminated());
        // An owner created in the same tick as its socket is its owner.
        let same_tick = ListenerOwner {
            pid: 10,
            bind_ft: ft(T),
        };
        assert!(kill_port_owner(&table, PORT, |_| Ok(Some(same_tick)), SELF, BUDGET).is_ok());
    }

    #[test]
    fn health_port_kill_refuses_an_unreadable_owner_creation_time() {
        let table = Scripted::new(Snap::Readable, &[(10, 5, 0), (11, 10, ft(T + 1))]);
        assert_eq!(
            kill_port_owner(&table, PORT, |_| Ok(Some(listener(10))), SELF, BUDGET),
            Err(KillRefusal::LiveCreationUnknown)
        );
        assert!(table.terminated().is_empty(), "{:?}", table.terminated());
    }

    #[test]
    fn health_port_kill_signals_nothing_without_a_listener_or_for_an_unopenable_owner() {
        let table = Scripted::new(Snap::Readable, &tree());
        assert_eq!(
            kill_port_owner(&table, PORT, |_| Ok(None), SELF, BUDGET),
            Err(KillRefusal::NoListener)
        );
        assert_eq!(
            kill_port_owner(&table, PORT, |_| Ok(Some(listener(99))), SELF, BUDGET),
            Err(KillRefusal::NotOpenable)
        );
        assert!(table.terminated().is_empty(), "{:?}", table.terminated());
    }

    // ── kill_port_owners ────────────────────────────────────────────────────

    /// A listener read that answers from a script, one answer per call.
    fn reads(
        script: Vec<Result<Option<ListenerOwner>, String>>,
    ) -> impl FnMut(u16) -> Result<Option<ListenerOwner>, String> {
        let mut script = script.into_iter();
        move |_| script.next().unwrap_or(Ok(None))
    }

    #[test]
    fn health_port_kill_loop_ends_two_owners_then_stops_when_nothing_listens() {
        let mut rows = tree();
        rows.push((30, 5, ft(T)));
        let table = Scripted::new(Snap::Readable, &rows);
        let kill = kill_port_owners(
            &table,
            PORT,
            reads(vec![
                Ok(Some(listener(10))),
                Ok(Some(listener(30))),
                Ok(None),
            ]),
            SELF,
            BUDGET,
        );
        assert_eq!(
            kill,
            PortKill {
                killed: vec![12, 11, 10, 30],
                owners: vec![10, 30],
                stopped_by: Some(KillRefusal::NoListener),
                owner_survived: false,
            }
        );
    }

    #[test]
    fn health_port_kill_loop_stops_on_the_same_owner_a_refusal_or_the_round_cap() {
        // The same owner named again after its kill.
        let table = Scripted::new(Snap::Readable, &tree());
        let kill = kill_port_owners(&table, PORT, |_| Ok(Some(listener(10))), SELF, BUDGET);
        assert_eq!(kill.killed, vec![12, 11, 10]);
        assert_eq!(
            kill.stopped_by,
            Some(KillRefusal::OwnerStillListening { pid: 10 })
        );
        // A refusal (here: the listener read fails) ends it with nothing killed.
        let table = Scripted::new(Snap::Readable, &tree());
        let kill = kill_port_owners(
            &table,
            PORT,
            |_| Err("scripted: unreadable".to_string()),
            SELF,
            BUDGET,
        );
        assert!(kill.killed.is_empty());
        assert!(matches!(
            kill.stopped_by,
            Some(KillRefusal::ListenerUnknown(_))
        ));
        // A new owner every round: at most PORT_KILL_ROUNDS of them.
        let rows: Vec<(u32, u32, u64)> = (40..46).map(|pid| (pid, 5, ft(T))).collect();
        let table = Scripted::new(Snap::Readable, &rows);
        let mut next = 40;
        let kill = kill_port_owners(
            &table,
            PORT,
            move |_| {
                next += 1;
                Ok(Some(listener(next - 1)))
            },
            SELF,
            BUDGET,
        );
        assert_eq!(kill.owners, vec![40, 41, 42, 43]);
        assert_eq!(kill.owners.len(), PORT_KILL_ROUNDS);
        assert_eq!(kill.stopped_by, None);
    }

    #[test]
    fn health_port_kill_loop_rereads_an_owner_that_is_still_tearing_down() {
        // The listener still names owner 10 for one read after its kill
        // (TerminateProcess returns before the process is gone); the re-read
        // then sees the second (IPv6) owner, 30, and the loop ends it too.
        let mut rows = tree();
        rows.push((30, 5, ft(T)));
        let table = Scripted::new(Snap::Readable, &rows);
        let kill = kill_port_owners(
            &table,
            PORT,
            reads(vec![
                Ok(Some(listener(10))),
                Ok(Some(listener(10))),
                Ok(Some(listener(30))),
                Ok(None),
            ]),
            SELF,
            BUDGET,
        );
        assert_eq!(kill.owners, vec![10, 30]);
        assert_eq!(kill.killed, vec![12, 11, 10, 30]);
        assert_eq!(kill.stopped_by, Some(KillRefusal::NoListener));
    }

    // ── free_port_after_stop (ManagedProcess::stop's port sequence) ─────────

    /// Drive the sequence with scripted waits; returns (freed, call log).
    async fn stop_sequence(waits: Vec<bool>, tracked: &[PidWithSpawnedAt]) -> (bool, Vec<String>) {
        let log = RefCell::new(Vec::new());
        let waits = RefCell::new(waits.into_iter());
        let freed = free_port_after_stop(
            "svc",
            PORT,
            tracked,
            |p| {
                log.borrow_mut().push(format!("wait {p}"));
                std::future::ready(waits.borrow_mut().next().unwrap_or(false))
            },
            |root: PidWithSpawnedAt| {
                log.borrow_mut().push(format!("reap {}", root.pid));
                std::future::ready(1usize)
            },
            |p| {
                log.borrow_mut().push(format!("kill {p}"));
                std::future::ready(true)
            },
        )
        .await;
        (freed, log.into_inner())
    }

    #[tokio::test]
    async fn health_stop_frees_a_held_port_by_reaping_tracked_descendants_then_killing_then_waiting(
    ) {
        let tracked = [
            record(T),
            PidWithSpawnedAt {
                pid: 11,
                spawned_at_unix: T + 1,
                spawned_at_ft: Some(ft(T + 1)),
            },
        ];
        let (freed, log) = stop_sequence(vec![false, true], &tracked).await;
        assert!(freed);
        assert_eq!(
            log,
            vec![
                "wait 41234",
                "reap 10",
                "reap 11",
                "kill 41234",
                "wait 41234"
            ]
        );
        // Still held after all of it: reported, not hidden.
        let (freed, log) = stop_sequence(vec![false, false], &tracked).await;
        assert!(!freed);
        assert_eq!(log.len(), 5, "{log:?}");
    }

    #[tokio::test]
    async fn health_stop_does_nothing_more_when_the_port_frees() {
        let (freed, log) = stop_sequence(vec![true], &[record(T)]).await;
        assert!(freed);
        assert_eq!(log, vec!["wait 41234"]);
    }
}
