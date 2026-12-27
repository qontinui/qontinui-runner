//! WHICH process is on the other end of a local connection.
//!
//! The guard answers "whose user"; a route that must know the caller is one
//! particular process (the lifecycle hook ingest, plan
//! `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`,
//! Phase 3) asks here. The same table lookups, the same fail-closed reading: a
//! peer that is not provably the runner's own user has no process identity.
//!
//! Linux reports a socket INODE, not a pid, and an inode is held by every
//! process that inherited the descriptor. So the question answered on both
//! platforms is [`PeerProcess::is_held_by`]: "does this candidate hold the
//! peer socket?".

use std::net::SocketAddr;
use std::time::SystemTime;

use axum::extract::connect_info::Connected;
use axum::serve::IncomingStream;

use super::{GuardedListener, Unresolved};

/// The connection a request arrived on, as axum connect info.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerConn {
    /// Our end; `None` when the socket could not name it (nothing resolves).
    pub local: Option<SocketAddr>,
    pub peer: SocketAddr,
    pub accepted_at: SystemTime,
}

impl Connected<IncomingStream<'_, GuardedListener>> for PeerConn {
    fn connect_info(stream: IncomingStream<'_, GuardedListener>) -> Self {
        PeerConn {
            local: stream.io().local_addr().ok(),
            peer: *stream.remote_addr(),
            accepted_at: SystemTime::now(),
        }
    }
}

/// The peer end's process, as far as the platform names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerProcess {
    /// The owning pid (Windows).
    Pid(u32),
    /// The peer socket's inode (Linux).
    SocketInode(u64),
}

impl PeerProcess {
    /// Does process `pid` hold the peer socket? Blocking (`/proc` on Linux).
    /// A process whose descriptors cannot be read is not proven to hold it.
    pub fn is_held_by(&self, pid: u32) -> bool {
        match *self {
            PeerProcess::Pid(owner) => owner == pid,
            PeerProcess::SocketInode(inode) => holds_socket(pid, inode),
        }
    }
}

#[cfg(target_os = "linux")]
fn holds_socket(pid: u32, inode: u64) -> bool {
    let want = format!("socket:[{inode}]");
    std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
        fds.flatten()
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .any(|target| target.as_os_str() == want.as_str())
    })
}

#[cfg(not(target_os = "linux"))]
fn holds_socket(_pid: u32, _inode: u64) -> bool {
    false
}

impl PeerConn {
    /// Resolve the peer's process, refusing any peer that is not provably the
    /// runner's own user. Blocking: call it off the async workers.
    pub fn resolve(&self) -> Result<PeerProcess, Unresolved> {
        let local = self.local.ok_or(Unresolved::NoMatchingSocket)?;
        resolve_os(local, self.peer, self.accepted_at)
    }
}

#[cfg(windows)]
fn resolve_os(
    local: SocketAddr,
    peer: SocketAddr,
    accepted_at: SystemTime,
) -> Result<PeerProcess, Unresolved> {
    use super::{decide, OwnerResolver, Verdict};
    let resolver = super::windows::TcpTableResolver;
    let own = resolver.own_user().ok();
    let found = resolver.resolve(local, peer, accepted_at);
    match decide(own.as_ref(), &found) {
        Verdict::Admit => found
            .pid
            .map(PeerProcess::Pid)
            .ok_or(Unresolved::NoMatchingSocket),
        Verdict::RefuseOtherUser(_) => Err(Unresolved::NoMatchingSocket),
        Verdict::RefuseUnresolved(why) => Err(why),
    }
}

#[cfg(target_os = "linux")]
fn resolve_os(
    local: SocketAddr,
    peer: SocketAddr,
    _accepted_at: SystemTime,
) -> Result<PeerProcess, Unresolved> {
    // One retry: a chunked /proc read can miss a row mid-churn.
    let row = match super::linux::proc_peer_row(local, peer) {
        Err(Unresolved::NoMatchingSocket) => super::linux::proc_peer_row(local, peer)?,
        other => other?,
    };
    // SAFETY: geteuid has no preconditions and cannot fail.
    if row.uid != unsafe { libc::geteuid() } {
        return Err(Unresolved::NoMatchingSocket);
    }
    Ok(PeerProcess::SocketInode(row.inode))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn resolve_os(
    _local: SocketAddr,
    _peer: SocketAddr,
    _accepted_at: SystemTime,
) -> Result<PeerProcess, Unresolved> {
    Err(Unresolved::TableUnreadable)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real loopback connection: this process holds the peer end, and the
    /// resolver says so; a pid that does not exist holds nothing.
    #[cfg(any(windows, target_os = "linux"))]
    #[tokio::test]
    async fn peer_process_of_our_own_connection_is_us() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(local).await.unwrap();
        let (server, peer) = listener.accept().await.unwrap();
        let conn = PeerConn {
            local: Some(local),
            peer,
            accepted_at: SystemTime::now(),
        };
        let found = tokio::task::spawn_blocking(move || {
            conn.resolve()
                .map(|p| (p.is_held_by(std::process::id()), p.is_held_by(u32::MAX - 7)))
        })
        .await
        .unwrap();
        assert_eq!(found, Ok((true, false)));
        drop((client, server));
    }

    #[test]
    fn peer_process_a_connection_that_does_not_exist_is_unresolved() {
        let conn = PeerConn {
            local: Some("127.0.0.1:1".parse().unwrap()),
            peer: "127.0.0.1:2".parse().unwrap(),
            accepted_at: SystemTime::now(),
        };
        assert!(conn.resolve().is_err());
        assert!(PeerConn {
            local: None,
            ..conn
        }
        .resolve()
        .is_err());
    }
}
