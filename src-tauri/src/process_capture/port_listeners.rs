//! Who listens on a port, and whether that process is one this runner started.
//!
//! Freeing a port may end only what the runner itself started for the same
//! [`ProcessConfig.id`](super::types::ProcessConfig). Three questions decide
//! it, each of which can go unanswered:
//!
//! - who listens ([`read_port`]). A client of the port is never named, and a
//!   holder that cannot be seen is [`PortRead::Unknown`], not a free port;
//! - whether that process belongs to the configuration ([`belongs_to`]);
//! - whether the number still names that process when the signal is sent
//!   ([`end_if_same`] on Unix; on Windows the kill holds an open handle).
//!
//! Every "cannot tell" ends in nothing being signalled.

use super::process_tree::PidWithSpawnedAt;

#[cfg(unix)]
use crate::process_helpers::{run_probe_quiet, DegradeReason, ProbeOutcome};

/// What reading a port's listeners answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortRead {
    /// Nothing listens on the port.
    Free,
    /// These processes hold a listening socket on it. Never empty. More than
    /// one when IPv4 and IPv6 have different holders, or when processes share
    /// one socket. A further holder that could not be seen is not mentioned.
    Held(Vec<u32>),
    /// Something listens and its holder cannot be seen (another user's
    /// process), or the read failed: the reason.
    Unknown(String),
}

impl PortRead {
    /// The first holder, for a caller that shows one number.
    pub fn first_holder(&self) -> Option<u32> {
        match self {
            PortRead::Held(pids) => pids.first().copied(),
            PortRead::Free | PortRead::Unknown(_) => None,
        }
    }
}

/// The processes listening on local TCP `port`: the in-process listener table,
/// with `process_table::port_owner`'s circuit-protected query behind it. It
/// names one owner, the IPv4 one first.
#[cfg(windows)]
pub fn read_port(port: u16) -> PortRead {
    match super::process_table::port_owner(port) {
        Ok(Some(pid)) => PortRead::Held(vec![pid]),
        Ok(None) => PortRead::Free,
        Err(why) => PortRead::Unknown(why),
    }
}

/// Budget for one external read of the listener table. These are reads of
/// kernel state; one that takes longer is stuck, and waiting does not help.
#[cfg(unix)]
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The processes listening on local TCP `port`: `ss`, or `lsof` where there is
/// no working `ss` (macOS, minimal images).
///
/// Blocking, and bounded: it runs on a timer for each managed process, and an
/// unbounded read once used up the runner's blocking threads.
#[cfg(unix)]
pub fn read_port(port: u16) -> PortRead {
    read_port_within(port, READ_TIMEOUT)
}

/// [`read_port`] with the budget of each external read.
#[cfg(unix)]
pub(crate) fn read_port_within(port: u16, budget: std::time::Duration) -> PortRead {
    let mut ss = crate::process_helpers::no_window("ss");
    ss.args(["-ltnpH", &format!("sport = :{port}")]);
    // Quiet: a missing `ss` is ordinary, and `lsof` then answers.
    match run_probe_quiet(ss, budget, "process_capture::port_listeners: ss") {
        ProbeOutcome::Captured(raw) => from_ss(&String::from_utf8_lossy(&raw), port),
        ProbeOutcome::Degraded(_) => read_port_lsof(port, budget),
    }
}

/// What `ss` listed for `port`.
#[cfg(unix)]
fn from_ss(out: &str, port: u16) -> PortRead {
    match parse_ss(out) {
        PortRead::Free => nothing_listed(port),
        read => read,
    }
}

/// No listener was listed. That is a free port only if it does not answer: the
/// listener can be in another network namespace (a published container port),
/// and `lsof` leaves out what this user may not see without saying so.
#[cfg(unix)]
fn nothing_listed(port: u16) -> PortRead {
    if answers_on_loopback(port) {
        PortRead::Unknown(
            "it answers, but the process that listens there cannot be seen from here".to_string(),
        )
    } else {
        PortRead::Free
    }
}

/// `ss -ltnpH "sport = :<port>"`: one line for each listening socket. The
/// processes are listed only where this user may see them.
#[cfg(unix)]
fn parse_ss(out: &str) -> PortRead {
    let mut pids = Vec::new();
    let mut hidden = 0usize;
    for line in out.lines().filter(|l| l.trim_start().starts_with("LISTEN")) {
        let seen = pids_in_ss_line(line);
        if seen.is_empty() {
            hidden += 1;
        }
        for pid in seen {
            if !pids.contains(&pid) {
                pids.push(pid);
            }
        }
    }
    match (pids.is_empty(), hidden) {
        (false, _) => PortRead::Held(pids),
        (true, 0) => PortRead::Free,
        (true, _) => PortRead::Unknown(HIDDEN_HOLDER.to_string()),
    }
}

#[cfg(unix)]
const HIDDEN_HOLDER: &str = "a process listens there that this user is not allowed to see";

/// The numbers in `users:(("name",pid=12,fd=3),("name",pid=13,fd=3))`.
#[cfg(unix)]
fn pids_in_ss_line(line: &str) -> Vec<u32> {
    line.split("pid=")
        .skip(1)
        .filter_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .filter(|pid| *pid > 0)
        .collect()
}

/// `-sTCP:LISTEN`, because a bare `-i :<port>` also lists the port's clients,
/// and this runner is a client of the services it manages.
#[cfg(unix)]
fn read_port_lsof(port: u16, budget: std::time::Duration) -> PortRead {
    let mut lsof = crate::process_helpers::no_window("lsof");
    lsof.args(["-nP", "-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"]);
    let out = match run_probe_quiet(lsof, budget, "process_capture::port_listeners: lsof") {
        ProbeOutcome::Captured(raw) => String::from_utf8_lossy(&raw).into_owned(),
        // `lsof` exits 1 when it lists nothing.
        ProbeOutcome::Degraded(DegradeReason::Status) => String::new(),
        ProbeOutcome::Degraded(why) => {
            return PortRead::Unknown(format!("neither ss nor lsof answered ({why:?})"))
        }
    };
    let pids: Vec<u32> = out
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .filter(|pid| *pid > 0)
        .collect();
    if !pids.is_empty() {
        PortRead::Held(pids)
    } else {
        nothing_listed(port)
    }
}

#[cfg(unix)]
fn answers_on_loopback(port: u16) -> bool {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
    [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ]
    .into_iter()
    .any(|ip| {
        TcpStream::connect_timeout(
            &SocketAddr::new(ip, port),
            std::time::Duration::from_millis(500),
        )
        .is_ok()
    })
}

/// What [`belongs_to`] needs to know of one live process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcFacts {
    pub(crate) parent: u32,
    /// When it started, in Unix seconds. `0` when unknown.
    pub(crate) started_unix: i64,
    /// The exact creation FILETIME (Windows).
    pub(crate) started_ft: Option<u64>,
    /// When it started, in the finest unit the system has: clock ticks since
    /// boot (Linux), microseconds (macOS), FILETIME (Windows). Constant for
    /// the life of the process, so with the number it is the process's
    /// identity. `0` when unknown.
    pub(crate) stamp: u64,
}

/// Longest parent chain followed. Real trees are shallow; this ends a cycle in
/// a table that was read while processes came and went.
const MAX_CHAIN: usize = 64;

/// Whether `pid` is a process `own` records, or descends from one through
/// living parents.
///
/// `own` holds what this runner started for ONE configuration, so a listener
/// of another managed process does not belong. A record names a process only
/// while the start time agrees too ([`super::health::is_same_process`]). In
/// the chain a child may not be older than its parent: such a parent got a
/// number that was used before. The chain ends at this runner (`self_pid`),
/// which every managed process descends from. Whatever cannot be read does not
/// belong.
pub(crate) fn belongs_to(
    own: &[PidWithSpawnedAt],
    pid: u32,
    self_pid: u32,
    facts: impl Fn(u32) -> Option<ProcFacts>,
) -> bool {
    let mut current = pid;
    let mut child_stamp = u64::MAX;
    for _ in 0..MAX_CHAIN {
        if current <= 1 || current == self_pid {
            return false;
        }
        let Some(f) = facts(current).filter(|f| f.stamp > 0 && f.stamp <= child_stamp) else {
            return false;
        };
        if own.iter().any(|record| {
            record.pid == current
                && super::health::is_same_process(*record, f.started_unix, f.started_ft)
        }) {
            return true;
        }
        child_stamp = f.stamp;
        current = f.parent;
    }
    false
}

/// [`belongs_to`] for Windows: `pid` was opened and created at `created_ft`,
/// and its parents come from `snapshot`, a walk made while that handle was
/// open. An owner the walk does not list (it exited, and its socket lives on
/// in a child) still belongs when a record names it exactly.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn belongs_by_snapshot(
    own: &[PidWithSpawnedAt],
    pid: u32,
    created_ft: u64,
    self_pid: u32,
    snapshot: &super::process_tree::ProcessSnapshot,
) -> bool {
    let parent_of = |child: u32| {
        snapshot
            .parent_map
            .iter()
            .find(|(_, children)| children.contains(&child))
            .map_or(0, |(parent, _)| *parent)
    };
    belongs_to(own, pid, self_pid, |p| {
        let listed = snapshot.creation_filetimes.get(&p).copied();
        let stamp = if p == pid { created_ft } else { listed? };
        Some(ProcFacts {
            // A row about another process says nothing of this one's parent.
            parent: if listed == Some(stamp) {
                parent_of(p)
            } else {
                0
            },
            started_unix: super::process_table::filetime_to_unix_secs(stamp),
            started_ft: Some(stamp),
            stamp,
        })
    })
}

/// What the system says of `pid` now; `None` when it is gone, a zombie, or
/// cannot be read.
#[cfg(target_os = "linux")]
pub(crate) fn process_facts(pid: u32) -> Option<ProcFacts> {
    let stat = qontinui_pty_holder::proc_identity::stat(pid).filter(|s| !s.zombie)?;
    let boot = super::process_tree::read_btime()?;
    // SAFETY: sysconf takes no pointers.
    let per_sec = i64::from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1));
    Some(ProcFacts {
        parent: u32::try_from(stat.ppid).unwrap_or(0),
        started_unix: boot + i64::try_from(stat.start_ticks).ok()? / per_sec,
        started_ft: None,
        stamp: stat.start_ticks,
    })
}

#[cfg(target_os = "macos")]
fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_bsdinfo is plain data, for which all zeroes is a value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    // SAFETY: the buffer is a local of exactly the size passed.
    let read = unsafe {
        libc::proc_pidinfo(
            i32::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        )
    };
    (read == size).then_some(info)
}

#[cfg(target_os = "macos")]
pub(crate) fn process_facts(pid: u32) -> Option<ProcFacts> {
    let info = bsd_info(pid)?;
    Some(ProcFacts {
        parent: info.pbi_ppid,
        started_unix: i64::try_from(info.pbi_start_tvsec).ok()?,
        started_ft: None,
        stamp: info
            .pbi_start_tvsec
            .checked_mul(1_000_000)?
            .checked_add(info.pbi_start_tvusec)?,
    })
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn process_facts(_pid: u32) -> Option<ProcFacts> {
    None
}

/// A process this runner knows from the moment it was its living child: the
/// record that can be saved, and the exact start a signal is bound to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LiveRecord {
    pub(crate) record: PidWithSpawnedAt,
    pub(crate) stamp: u64,
}

#[cfg(unix)]
impl LiveRecord {
    pub(crate) fn of(pid: u32) -> Option<Self> {
        let f = process_facts(pid).filter(|f| f.stamp > 0)?;
        Some(Self {
            record: PidWithSpawnedAt {
                pid,
                spawned_at_unix: f.started_unix,
                spawned_at_ft: None,
            },
            stamp: f.stamp,
        })
    }

    /// Whether the number now names a process that started at another time.
    pub(crate) fn was_replaced(&self) -> bool {
        process_facts(self.record.pid).is_some_and(|f| f.stamp != self.stamp)
    }

    #[cfg(test)]
    pub(crate) fn is_live(&self) -> bool {
        process_facts(self.record.pid).is_some_and(|f| f.stamp == self.stamp)
    }
}

/// The processes of `read` that are `root` or descend from it. Asked while the
/// root lives: once it has gone, its children have another parent.
#[cfg(unix)]
pub(crate) fn holders_under(root: PidWithSpawnedAt, read: PortRead) -> Vec<PidWithSpawnedAt> {
    let PortRead::Held(pids) = read else {
        return Vec::new();
    };
    // The start is read before the check and compared after it, so what is
    // recorded is the process that was checked.
    pids.into_iter()
        .filter_map(LiveRecord::of)
        .filter(|live| {
            belongs_to(&[root], live.record.pid, std::process::id(), process_facts)
                && !live.was_replaced()
        })
        .map(|live| live.record)
        .collect()
}

/// SIGKILL `pid` if it is still the process that started at `stamp`. `true`
/// when the signal was sent.
///
/// On Linux a pidfd is opened first, then the start is compared, and the
/// signal goes through the pidfd: once the comparison has held, the number
/// cannot come to mean another process.
#[cfg(target_os = "linux")]
pub(crate) fn end_if_same(pid: u32, stamp: u64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    pid > 1
        && stamp > 0
        && qontinui_pty_holder::reap::kill_verified(pid, |p| {
            u32::try_from(p)
                .ok()
                .and_then(process_facts)
                .is_some_and(|f| f.stamp == stamp)
        })
        .is_some()
}

/// SIGKILL `pid` if it is still the process that started at `stamp`. `true`
/// when the signal was sent.
///
/// No handle that pins the number is used here, so the comparison is made right
/// before the signal. What remains is the time between those two system calls:
/// in it the process would have to end, be reaped, and its number be given to
/// another process.
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn end_if_same(pid: u32, stamp: u64) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    if raw <= 1 || stamp == 0 || process_facts(pid).is_none_or(|f| f.stamp != stamp) {
        return false;
    }
    // SAFETY: kill(2) takes no pointers.
    unsafe { libc::kill(raw, libc::SIGKILL) == 0 }
}

/// What the program is called, for a person who has to decide about it. Only
/// the name: a command line can carry a secret.
pub(crate) fn process_name(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok();
    #[cfg(target_os = "macos")]
    let name = bsd_info(pid).map(|info| {
        info.pbi_comm
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| char::from(*c as u8))
            .collect::<String>()
    });
    #[cfg(windows)]
    let name = super::process_table::snapshot_blocking().names.remove(&pid);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let name: Option<String> = {
        let _ = pid;
        None
    };
    name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn port_listeners_ss_lines_name_every_holder_once_and_say_when_one_is_hidden() {
        let shared =
            "LISTEN 0 5 0.0.0.0:80 0.0.0.0:* users:((\"a b\",pid=12,fd=3),(\"c\",pid=13,fd=3))\n\
                      LISTEN 0 5 [::]:80 [::]:* users:((\"a b\",pid=12,fd=4))\n";
        assert_eq!(parse_ss(shared), PortRead::Held(vec![12, 13]));
        assert_eq!(parse_ss(""), PortRead::Free);
        let hidden = "LISTEN 0 5 0.0.0.0:80 0.0.0.0:*\n";
        assert!(matches!(parse_ss(hidden), PortRead::Unknown(_)));
        let one_hidden = format!("{hidden}LISTEN 0 5 [::]:80 [::]:* users:((\"a\",pid=9,fd=4))\n");
        assert_eq!(parse_ss(&one_hidden), PortRead::Held(vec![9]));
    }

    #[cfg(unix)]
    #[test]
    fn port_listeners_a_port_that_answers_is_not_free_when_nothing_is_listed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let read = from_ss("", port);
        assert!(matches!(read, PortRead::Unknown(_)), "{read:?}");
    }

    const RUNNER: u32 = 100;

    /// (pid, parent, start). The start is seconds and stamp in one.
    fn table(rows: &'static [(u32, u32, i64)]) -> impl Fn(u32) -> Option<ProcFacts> {
        move |pid| {
            rows.iter()
                .find(|row| row.0 == pid)
                .map(|&(_, parent, start)| ProcFacts {
                    parent,
                    started_unix: start,
                    started_ft: None,
                    stamp: u64::try_from(start).unwrap(),
                })
        }
    }

    fn rec(pid: u32, start: i64) -> PidWithSpawnedAt {
        PidWithSpawnedAt {
            pid,
            spawned_at_unix: start,
            spawned_at_ft: None,
        }
    }

    #[test]
    fn port_listeners_a_process_belongs_by_its_record_or_through_living_parents() {
        let live = table(&[
            (100, 1, 10),
            (200, 100, 1_000),
            (201, 200, 1_001),
            (202, 201, 1_002),
            (300, 100, 1_000),
            (301, 300, 1_005),
        ]);
        let own = [rec(200, 1_000)];
        assert!(belongs_to(&own, 200, RUNNER, &live), "the record itself");
        assert!(belongs_to(&own, 202, RUNNER, &live), "a grandchild");
        assert!(
            !belongs_to(&own, 301, RUNNER, &live),
            "another managed process: its chain reaches this runner, not the record"
        );
        assert!(!belongs_to(&own, 999, RUNNER, &live), "not in the table");
        assert!(!belongs_to(&[], 200, RUNNER, &live), "nothing recorded");
        // A record that names the runner itself authorizes nothing.
        assert!(!belongs_to(&[rec(RUNNER, 10)], 301, RUNNER, &live));
    }

    #[test]
    fn port_listeners_a_number_that_was_used_again_does_not_belong() {
        // The recorded number now names a process that started later.
        let own = [rec(200, 1_000)];
        assert!(!belongs_to(&own, 200, RUNNER, table(&[(200, 1, 5_000)])));
        // The parent's number was used again: the child is older than it.
        let reused = table(&[(200, 1, 1_002), (201, 200, 1_001)]);
        assert!(!belongs_to(&own, 201, RUNNER, reused));
        // No start time, on either side.
        assert!(!belongs_to(&own, 200, RUNNER, table(&[(200, 1, 0)])));
        assert!(!belongs_to(
            &[rec(200, 0)],
            200,
            RUNNER,
            table(&[(200, 1, 1_000)])
        ));
        // A cycle ends.
        let cycle = table(&[(201, 202, 1_000), (202, 201, 1_000)]);
        assert!(!belongs_to(&own, 201, RUNNER, cycle));
    }

    #[test]
    fn port_listeners_windows_owner_belongs_by_exact_creation_time() {
        use super::super::process_table::{filetime_to_unix_secs, unix_secs_to_filetime};
        use super::super::process_tree::ProcessSnapshot;
        let ft = |secs: u64| unix_secs_to_filetime(1_700_000_000 + secs);
        let mut snap = ProcessSnapshot::default();
        for (pid, parent, created) in [(200, 100, ft(0)), (201, 200, ft(1)), (300, 100, ft(0))] {
            snap.parent_map.entry(parent).or_default().push(pid);
            snap.creation_filetimes.insert(pid, created);
        }
        let own = [PidWithSpawnedAt {
            pid: 200,
            spawned_at_unix: filetime_to_unix_secs(ft(0)),
            spawned_at_ft: Some(ft(0)),
        }];
        let belongs = |pid, created| belongs_by_snapshot(&own, pid, created, RUNNER, &snap);
        assert!(belongs(200, ft(0)));
        assert!(belongs(201, ft(1)), "a child");
        assert!(!belongs(200, ft(0) + 1), "the number was used again");
        assert!(!belongs(201, ft(5)), "the row is about an earlier 201");
        assert!(!belongs(300, ft(0)), "another managed process");
        // The owner exited, so no walk lists it; the record still names it.
        let empty = ProcessSnapshot::default();
        assert!(belongs_by_snapshot(&own, 200, ft(0), RUNNER, &empty));
        assert!(!belongs_by_snapshot(&own, 201, ft(1), RUNNER, &empty));
    }
}
