//! The production seams of the run loop: [`HostRunReads`] (the runner's GET
//! doors, this host's `/proc` and Claude files through the at-stop verdict's
//! [`HostReads`], coord's drain, the owner resolve and C2), the wall clock with
//! its stop request, and the journal as the record sink.
//!
//! The coord bearers are staged ONCE per run by the caller and held here; no
//! bearer is ever written to the journal or printed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

use super::c2::{read_obligations, C2Read};
use super::{Clock, RecordSink, RunReads, Tenancy};
use crate::act::journal::Journal;
use crate::coord::credential::Staged;
use crate::coord::http::CoordHttp;
use crate::coord::joins::resolve_owner;
use crate::runner::{OpenSession, Runner, SessionRow};
use crate::verdict::drain::read_drain_for;
use crate::verdict::host::HostReads;
use crate::verdict::{AtStopReads, DrainRead, SessionReads};

/// The real reads.
pub struct HostRunReads<'a> {
    pub runner: &'a Runner,
    pub host: &'a HostReads<'a>,
    pub http: &'a dyn CoordHttp,
    pub staged: &'a Result<Staged, String>,
}

impl RunReads for HostRunReads<'_> {
    fn live_panes(&self) -> Result<Vec<String>, String> {
        self.runner
            .terminals()
            .map(|rows| {
                rows.into_iter()
                    .filter(|r| r.is_alive)
                    .map(|r| r.id)
                    .collect()
            })
            .map_err(|e| format!("GET /terminals: {e}"))
    }

    fn open_sessions(&self) -> Result<Vec<OpenSession>, String> {
        AtStopReads::open_sessions(self.host)
    }

    fn session_row(&self, claude_session_id: &str) -> Result<SessionRow, String> {
        AtStopReads::session_row(self.host, claude_session_id)
    }

    fn session(&self, s: &OpenSession) -> SessionReads {
        AtStopReads::session(self.host, s)
    }

    fn drain(&self) -> DrainRead {
        match self.staged {
            // No restart hold is this loop's: any drain is foreign.
            Ok(s) => read_drain_for(self.http, &s.bearers, None, false),
            Err(e) => DrainRead::Unknown {
                reason: format!("no coord credential: {e}"),
            },
        }
    }

    fn owner(&self, claude_session_id: &str) -> Tenancy {
        match self.staged {
            Ok(s) => resolve_owner(self.http, &s.bearers, claude_session_id),
            Err(e) => Tenancy::Unknown {
                reason: format!("no coord credential: {e}"),
            },
        }
    }

    fn obligations(&self, claude_session_id: &str, tenant: &str) -> C2Read {
        match self.staged {
            Ok(s) => read_obligations(self.http, &s.bearers, claude_session_id, tenant),
            Err(e) => C2Read::Unknown {
                reason: format!("no coord credential: {e}"),
            },
        }
    }
}

/// Set by the stop handler; read at the loop's safe points.
static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_stop_signal(_sig: libc::c_int) {
    // Async-signal-safe: one atomic store, nothing else.
    STOP.store(true, Ordering::SeqCst);
}

/// Route SIGINT and SIGTERM to a stop request honoured between ticks. `Err`
/// where no handler is installed (non-unix): there a Ctrl-C ends the process
/// where it stands, which the journal's torn-tail repair already tolerates.
pub fn install_stop_handler() -> Result<(), String> {
    #[cfg(unix)]
    {
        let handler = on_stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        for sig in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: the handler only performs an atomic store, which is
            // async-signal-safe; `signal` is called before any thread starts.
            let prev = unsafe { libc::signal(sig, handler) };
            if prev == libc::SIG_ERR {
                return Err(format!("signal({sig}) failed"));
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        Err("no stop handler on this platform: Ctrl-C is not deferred to a safe point".into())
    }
}

/// The wall clock.
pub struct WallClock;

impl Clock for WallClock {
    fn now_ms(&self) -> i64 {
        crate::paste::now_ms()
    }
    fn sleep_ms(&self, ms: i64) {
        std::thread::sleep(Duration::from_millis(u64::try_from(ms).unwrap_or(0)));
    }
    fn stop_requested(&self) -> bool {
        STOP.load(Ordering::SeqCst)
    }
}

/// The append-only journal (fsynced, locked, hardened open) as the sink.
impl RecordSink for Journal {
    fn append(
        &self,
        now_unix: i64,
        kind: &str,
        op_id: &str,
        terminal_id: Option<&str>,
        session_id: Option<&str>,
        detail: Value,
    ) -> Result<(), String> {
        Journal::append(self, now_unix, kind, op_id, terminal_id, session_id, detail)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}
