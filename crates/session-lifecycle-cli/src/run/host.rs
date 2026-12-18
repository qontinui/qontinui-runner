//! The production seams of the run loop: [`HostRunReads`] (the runner's GET
//! doors, this host's `/proc` and Claude files through the at-stop verdict's
//! [`HostReads`], coord's drain, the owner resolve and C2), the wall clock with
//! its stop request, and the journal as the record sink.
//!
//! **Nothing is frozen for the run.** [`RunReads::begin_tick`] drops
//! [`HostReads`]' cached I1 build match and runner OS every tick, and
//! re-stages the coord bearers (one per bound tenant, through the same
//! staging door as every other subcommand) when they are older than
//! [`CREDENTIAL_REFRESH_MS`], when the last staging failed, or when any coord
//! read since the last staging answered 401 ([`AuthWatch`]). No bearer is
//! ever written to the journal or printed: the tick report names only how
//! many tenants were staged.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

use super::c2::{read_obligations, C2Read};
use super::{Clock, RecordSink, RunReads, Tenancy, CREDENTIAL_REFRESH_MS};
use crate::act::journal::Journal;
use crate::coord::credential::{Bearer, Staged};
use crate::coord::http::{Answer, CoordHttp, Method};
use crate::coord::joins::resolve_owner;
use crate::runner::{DoorError, OpenSession, Runner, SessionRow};
use crate::verdict::drain::read_drain_for;
use crate::verdict::host::HostReads;
use crate::verdict::{AtStopReads, DrainRead, SessionReads};

/// A coord client that remembers whether any answer was a 401, so the next
/// tick re-stages instead of reading on an expired bearer for days.
pub struct AuthWatch<'a> {
    inner: &'a dyn CoordHttp,
    saw_401: Cell<bool>,
}

impl<'a> AuthWatch<'a> {
    pub fn new(inner: &'a dyn CoordHttp) -> Self {
        AuthWatch {
            inner,
            saw_401: Cell::new(false),
        }
    }
}

impl CoordHttp for AuthWatch<'_> {
    fn call(
        &self,
        method: Method,
        path: &str,
        bearer: &Bearer,
        body: Option<&Value>,
    ) -> Result<Answer, DoorError> {
        let a = self.inner.call(method, path, bearer, body);
        if matches!(&a, Ok(a) if a.status == 401) {
            self.saw_401.set(true);
        }
        a
    }
}

/// Stages one bearer per bound tenant (`CoordArgs::stage` in production).
pub type Stager<'a> = &'a dyn Fn() -> Result<Staged, String>;

/// The real reads.
pub struct HostRunReads<'a> {
    runner: &'a Runner,
    host: &'a HostReads<'a>,
    http: AuthWatch<'a>,
    stage: Stager<'a>,
    staged: RefCell<Result<Staged, String>>,
    /// When the bearers were last staged (`None`: never yet).
    staged_at: Cell<Option<i64>>,
}

impl<'a> HostRunReads<'a> {
    /// Nothing is staged until the first tick's [`RunReads::begin_tick`].
    pub fn new(
        runner: &'a Runner,
        host: &'a HostReads<'a>,
        http: &'a dyn CoordHttp,
        stage: Stager<'a>,
    ) -> Self {
        HostRunReads {
            runner,
            host,
            http: AuthWatch::new(http),
            stage,
            staged: RefCell::new(Err("no tick has staged the coord credentials yet".into())),
            staged_at: Cell::new(None),
        }
    }

    /// Why the bearers are due a re-stage at `now_ms`, if they are.
    fn restage_due(&self, now_ms: i64) -> Option<&'static str> {
        let at = match self.staged_at.get() {
            None => return Some("first tick"),
            Some(at) => at,
        };
        if self.http.saw_401.get() {
            Some("a coord read answered 401")
        } else if self.staged.borrow().is_err() {
            Some("the last staging failed")
        } else if now_ms.saturating_sub(at) >= CREDENTIAL_REFRESH_MS {
            Some("refresh interval elapsed")
        } else {
            None
        }
    }

    /// The bearers staged now, or why there are none.
    fn with_bearers<T>(&self, f: impl FnOnce(&[Bearer]) -> T, none: impl FnOnce(String) -> T) -> T {
        match &*self.staged.borrow() {
            Ok(s) => f(&s.bearers),
            Err(e) => none(format!("no coord credential: {e}")),
        }
    }
}

impl RunReads for HostRunReads<'_> {
    fn begin_tick(&self, now_ms: i64) -> Option<String> {
        self.host.forget_caps();
        let why = self.restage_due(now_ms)?;
        let fresh = (self.stage)();
        let note = match &fresh {
            Ok(s) => format!(
                "coord credentials staged ({why}): {} tenant(s)",
                s.bearers.len()
            ),
            Err(e) => format!("coord credential staging failed ({why}): {e}"),
        };
        *self.staged.borrow_mut() = fresh;
        self.staged_at.set(Some(now_ms));
        self.http.saw_401.set(false);
        Some(note)
    }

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
        // No restart hold is this loop's: any drain is foreign.
        self.with_bearers(
            |b| read_drain_for(&self.http, b, None, false),
            |reason| DrainRead::Unknown { reason },
        )
    }

    fn owner(&self, claude_session_id: &str) -> Tenancy {
        self.with_bearers(
            |b| resolve_owner(&self.http, b, claude_session_id),
            |reason| Tenancy::Unknown { reason },
        )
    }

    fn obligations(&self, claude_session_id: &str, tenant: &str) -> C2Read {
        self.with_bearers(
            |b| read_obligations(&self.http, b, claude_session_id, tenant),
            |reason| C2Read::Unknown { reason },
        )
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
