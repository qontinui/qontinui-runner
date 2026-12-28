//! The real [`AtStopReads`]: the runner's GET doors, this host's `/proc`, the
//! Claude files, and coord's device drain read. GETs only.

use std::cell::RefCell;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use session_lifecycle::{HostCaps, PaneShape};
use sha2::{Digest, Sha256};

use super::assemble::{
    ComposerRead, CustodyRead, LastRecord, Narrowings, ProcStamp, SessionReads, TranscriptStamp,
};
use super::drain::{proven_single_tenant, read_drain, DrainRead};
use super::{AtStopReads, ExtraAxes};
use crate::adapters::files::{config_dir, open_regular, read_registry, transcript_of};
use crate::adapters::proc::Proc;
use crate::build_id::{
    build_match, host_caps, Admit, Allowlist, CellKey, Hosting, Launch, Provenance,
};
use crate::coord::credential::Staged;
use crate::coord::http::CoordHttp;
use crate::runner::{OpenSession, Runner, SessionRow};
use crate::witness::read_pane_with_input;

/// Why the custody stamp is UNKNOWN on this host.
pub const NO_CUSTODY_ADAPTER: &str = "qontinui-lifecycle has no porcelain/custody adapter yet: \
     the touched set's custody is not read, so custody is UNKNOWN";

/// The first tail window read for the last record; it grows x4 up to
/// [`TAIL_CAP`].
const TAIL_FIRST: u64 = 64 * 1024;
/// A last record longer than this is not identified (UNKNOWN).
pub const TAIL_CAP: u64 = 16 * 1024 * 1024;

pub struct HostReads<'a> {
    pub runner: &'a Runner,
    pub proc: &'a Proc,
    pub http: &'a dyn CoordHttp,
    pub staged: &'a Result<Staged, String>,
    /// `Err` when the runner is not provably on this host: its panes' pids are
    /// then not this `/proc`'s, and no pid is read.
    pub same_host: Result<(), String>,
    pub home: Option<String>,
    /// What the cell must be admitted for, for I1's cell bit ([`host_caps`]):
    /// the at-stop verdict's close and witness by default.
    required: &'static [Admit],
    /// The I1 build match and the runner's OS, cached until [`Self::forget_caps`].
    caps_base:
        RefCell<Option<Result<(crate::build_id::BuildMatch, crate::build_id::HostOs), String>>>,
}

impl<'a> HostReads<'a> {
    pub fn new(
        runner: &'a Runner,
        proc: &'a Proc,
        http: &'a dyn CoordHttp,
        staged: &'a Result<Staged, String>,
        same_host: Result<(), String>,
        home: Option<String>,
    ) -> Self {
        HostReads {
            runner,
            proc,
            http,
            staged,
            same_host,
            home,
            required: &[Admit::Close, Admit::Witness],
            caps_base: RefCell::new(None),
        }
    }

    /// Ask I1 for every action in `required` (the shadow run loop's decision
    /// may also continue a session, which pastes).
    #[must_use]
    pub fn with_required(mut self, required: &'static [Admit]) -> Self {
        self.required = required;
        self
    }

    /// Drop the cached I1 build match and runner OS: the next session read
    /// re-reads `/health` and `/settings/device-info`. The at-stop verdict is
    /// one pass and never calls it; the run loop calls it every tick, so a
    /// runner rebuilt onto another build is never judged by the old one.
    pub fn forget_caps(&self) {
        self.caps_base.borrow_mut().take();
    }

    /// The running build's I1 match and the runner's OS, read once until
    /// [`Self::forget_caps`].
    fn caps_base(&self) -> Result<(crate::build_id::BuildMatch, crate::build_id::HostOs), String> {
        if let Some(v) = self.caps_base.borrow().as_ref() {
            return v.clone();
        }
        let v = self.read_caps_base();
        *self.caps_base.borrow_mut() = Some(v.clone());
        v
    }

    fn read_caps_base(
        &self,
    ) -> Result<(crate::build_id::BuildMatch, crate::build_id::HostOs), String> {
        let list = Allowlist::compiled();
        let health = self.runner.health().map_err(|e| format!("/health: {e}"))?;
        let build = build_match(Provenance::from_health(&health).as_ref(), &list);
        let os = self
            .runner
            .host_os()
            .map_err(|e| format!("/settings/device-info: {e}"))?
            .ok_or_else(|| "the runner reports an OS no cell was measured on".to_string())?;
        Ok((build, os))
    }
}

/// What one pane's process read produced.
struct PaneProbe {
    stamp: Result<ProcStamp, String>,
    config: Option<std::path::PathBuf>,
    launch: Option<Launch>,
    hosting: Option<Hosting>,
}

impl HostReads<'_> {
    fn probe(&self, s: &OpenSession) -> PaneProbe {
        let none = |e: String| PaneProbe {
            stamp: Err(e),
            config: None,
            launch: None,
            hosting: None,
        };
        if let Err(e) = &self.same_host {
            return none(e.clone());
        }
        let root = match self.runner.terminals() {
            Ok(rows) => match rows
                .iter()
                .find(|r| r.id == s.terminal_id)
                .and_then(|r| r.pid)
            {
                Some(p) => p,
                None => return none("the pane lists no pid".into()),
            },
            Err(e) => return none(format!("GET /terminals: {e}")),
        };
        let pane = match self.proc.pane_claude(root) {
            Ok(p) => p,
            Err(e) => return none(e),
        };
        let Some(stat) = self.proc.stat(pane.claude_pid) else {
            return none(format!("/proc/{}/stat unreadable", pane.claude_pid));
        };
        let proc_home = self.proc.env_var(pane.claude_pid, "HOME");
        let config = config_dir(
            self.proc.env_var(pane.claude_pid, "CLAUDE_CONFIG_DIR"),
            proc_home.as_deref().or(self.home.as_deref()),
        );
        let registry = config
            .as_ref()
            .and_then(|c| read_registry(c, pane.claude_pid, Some(stat.start_ticks)));
        if let Err(e) = session_proof(
            registry.as_ref().map(|r| r.session_id.as_deref()),
            pane.claude_pid,
            &s.claude_session_id,
        ) {
            // The config dir is still the pane process's own: keep it for the
            // transcript lookup.
            return PaneProbe { config, ..none(e) };
        }
        let pane_shape = match (pane.hosting, pane.launch) {
            (_, Some(Launch::Bash)) => Some(PaneShape::BashHosted),
            (Some(Hosting::Holder), Some(Launch::Direct)) => Some(PaneShape::Holder),
            (Some(Hosting::InProcess), Some(Launch::Direct)) => Some(PaneShape::InProcess),
            _ => None,
        };
        PaneProbe {
            stamp: Ok(ProcStamp {
                pid: pane.claude_pid,
                proc_start: stat.start_ticks,
                start_ms: self.proc.start_ms(pane.claude_pid),
                config_dir: config.as_ref().map(|c| c.display().to_string()),
                cc_version: registry.as_ref().and_then(|r| r.version.clone()),
                pane_shape,
            }),
            config,
            launch: pane.launch,
            hosting: pane.hosting,
        }
    }

    fn host_caps_for(&self, probe: &PaneProbe) -> Result<HostCaps, String> {
        let (build, os) = self.caps_base()?;
        let key = CellKey {
            host_os: Some(os),
            cc_version: probe.stamp.as_ref().ok().and_then(|p| p.cc_version.clone()),
            launch: probe.launch,
            hosting: probe.hosting,
        };
        // The close guard decides, and the composer witness is what G6 reads
        // (plus whatever `with_required` added).
        Ok(host_caps(
            &build,
            &key,
            self.required,
            &Allowlist::compiled(),
        ))
    }

    fn transcript(&self, probe: &PaneProbe, session: &str) -> Result<TranscriptStamp, String> {
        // The pane process's own config dir first; else this process's. A
        // file found under either is named by the session id, so it is that
        // session's whichever dir held it.
        let mine = config_dir(
            std::env::var("CLAUDE_CONFIG_DIR").ok(),
            self.home.as_deref(),
        );
        let path = probe
            .config
            .iter()
            .chain(mine.iter())
            .find_map(|c| transcript_of(c, session))
            .ok_or_else(|| format!("no transcript for {session} under any known config dir"))?;
        transcript_stamp(&path)
    }
}

impl AtStopReads for HostReads<'_> {
    fn device_id(&self) -> Result<String, String> {
        self.runner
            .device_id()
            .map_err(|e| format!("/settings/device-info: {e}"))
    }

    fn open_sessions(&self) -> Result<Vec<OpenSession>, String> {
        self.runner
            .open_sessions()
            .map_err(|e| format!("GET /control/sessions/info: {e}"))
    }

    fn session_row(&self, claude_session_id: &str) -> Result<SessionRow, String> {
        self.runner
            .session_row(claude_session_id)
            .map_err(|e| format!("GET /sessions/{claude_session_id}: {e}"))
    }

    fn drain(&self, prepare_id: &str) -> DrainRead {
        match self.staged {
            Ok(s) => read_drain(self.http, &s.bearers, prepare_id, proven_single_tenant(s)),
            Err(e) => DrainRead::Unknown {
                reason: format!("no coord credential: {e}"),
            },
        }
    }

    fn session(&self, s: &OpenSession) -> SessionReads {
        let (pane, input) = read_pane_with_input(self.runner, &s.terminal_id);
        // No bytes means the pane was never read (a transport, status or
        // listing failure): say so rather than "nothing renderable".
        let input_absent = match (&input, pane.bytes) {
            (None, None) => Some(format!(
                "pane bytes never read ({}): nothing to render",
                pane.reading.reason
            )),
            _ => None,
        };
        let probe = self.probe(s);
        SessionReads {
            transcript: self.transcript(&probe, &s.claude_session_id),
            composer: ComposerRead {
                state: pane.reading.state,
                reason: pane.reading.reason,
                input,
                input_absent,
            },
            host_caps: self.host_caps_for(&probe),
            proc: probe.stamp,
            custody: custody_read(),
            extra: host_extra_axes(),
            narrowings: host_narrowings(),
        }
    }
}

/// The kernel axes this host reads: none of A, S, P, W, O, R, the mode, the
/// pane kind, the close dial or the latch yet, so every one is `Unknown`.
pub fn host_extra_axes() -> ExtraAxes {
    ExtraAxes::default()
}

/// The interim narrowings outside the kernel this host evaluates: none of
/// I3, I4, I5, I7 yet (Phases 52/54), so every one refuses.
pub fn host_narrowings() -> Narrowings {
    Narrowings::default()
}

/// The custody read this host can take: none yet, so UNKNOWN.
pub fn custody_read() -> Result<CustodyRead, String> {
    Err(NO_CUSTODY_ADAPTER.into())
}

/// The pane's `claude` runs `session`, by its registry record (joined to the
/// process by `procStart`). `registry` is `None` when no record was read, and
/// `Some(None)` when the record names no session (a stale one names none).
pub fn session_proof(
    registry: Option<Option<&str>>,
    claude_pid: u32,
    session: &str,
) -> Result<(), String> {
    match registry.flatten() {
        Some(id) if id == session => Ok(()),
        Some(other) => Err(format!(
            "the pane's claude (pid {claude_pid}) runs session {other}, not {session}"
        )),
        None => Err(format!(
            "registry record unreadable: the pane's claude (pid {claude_pid}) is not proven to run {session}"
        )),
    }
}

/// A transcript's size and its last record's identity. Reads only the tail,
/// through the hardened open (a link or FIFO is refused).
pub fn transcript_stamp(path: &Path) -> Result<TranscriptStamp, String> {
    let mut f = open_regular(path, fs::OpenOptions::new().read(true))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let stamp = |last_record| TranscriptStamp {
        path: path.display().to_string(),
        bytes: len,
        last_record,
    };
    if len == 0 {
        return Ok(stamp(None));
    }
    let mut window = TAIL_FIRST.min(len);
    loop {
        f.seek(SeekFrom::Start(len - window))
            .map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; usize::try_from(window).map_err(|e| e.to_string())?];
        f.read_exact(&mut buf).map_err(|e| e.to_string())?;
        let complete = buf.last() == Some(&b'\n');
        let body_end = buf
            .iter()
            .rposition(|b| !matches!(b, b'\n' | b'\r'))
            .map_or(0, |i| i + 1);
        let body = buf.get(..body_end).unwrap_or_default();
        if body.is_empty() && window == len {
            return Ok(stamp(None));
        }
        match body.iter().rposition(|b| *b == b'\n') {
            Some(i) => {
                return Ok(stamp(Some(identify(
                    body.get(i + 1..).unwrap_or_default(),
                    complete,
                ))))
            }
            None if window == len => return Ok(stamp(Some(identify(body, complete)))),
            None if window >= TAIL_CAP => {
                return Err(format!("the last record exceeds {TAIL_CAP} bytes"))
            }
            None => window = (window * 4).min(len).min(TAIL_CAP),
        }
    }
}

/// A record's `uuid` (and `timestamp`), else the line's sha256.
fn identify(line: &[u8], complete: bool) -> LastRecord {
    let v: Option<serde_json::Value> = serde_json::from_slice(line).ok();
    let field = |k: &str| {
        v.as_ref()
            .and_then(|v| v.get(k))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    match field("uuid") {
        Some(uuid) => LastRecord::Uuid {
            uuid,
            timestamp: field("timestamp"),
            complete,
        },
        None => LastRecord::Digest {
            sha256: format!("{:x}", Sha256::digest(line)),
            complete,
        },
    }
}
