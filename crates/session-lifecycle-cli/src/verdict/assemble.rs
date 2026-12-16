//! One session's kernel state, assembled from what was READ and nothing else.
//!
//! [`assemble`] starts from [`SessionState::unread`] (every axis `Unknown`)
//! and overlays only the axes a read produced; the dials start fail-closed
//! (the close dial `Unknown`, the latch unreadable). It is pure over its
//! inputs, so the shadow run loop ([`crate::run`], PR 4d) calls it every two
//! minutes on fresh reads, and a test can hand it a fake's.

use serde::Serialize;
use session_lifecycle::{
    input_from, Activity, Budgets, ComposerWitness, CustodyAxis, Declared, Dial, Dials, Dur,
    HostCaps, Hosting as KHosting, Instance, Latch, Mode, Observed, OwnedAxis, PaneKind, PaneShape,
    Parked, SelfConts, SessionState, Timestamp, Tri, Unk, WakeBudget,
};

use super::drain::DrainRead;
use crate::runner::SessionRow;
use crate::witness::State;

/// The transcript stamp: its size and the identity of its last record, never
/// the record's content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TranscriptStamp {
    pub path: String,
    pub bytes: u64,
    /// `None` for an empty transcript.
    pub last_record: Option<LastRecord>,
}

/// The last JSONL record's identity: its `uuid` (and `timestamp`, when it
/// carries one), else the sha256 of the line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum LastRecord {
    Uuid {
        uuid: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
        /// The line ended with a newline (a record still being written does
        /// not).
        complete: bool,
    },
    Digest {
        sha256: String,
        complete: bool,
    },
}

/// `(pid, procStart)` of the pane's `claude`, plus what the hosting axis
/// needs beside them (not stamped).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProcStamp {
    pub pid: u32,
    /// `/proc/<pid>/stat` field 22 (clock ticks since boot), the registry's
    /// `procStart`.
    pub proc_start: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<i64>,
    #[serde(skip)]
    pub config_dir: Option<String>,
    #[serde(skip)]
    pub cc_version: Option<String>,
    #[serde(skip)]
    pub pane_shape: Option<PaneShape>,
}

/// The composer witness's reading, and the text its input rows render as
/// (a Draft's input text; whatever an Unknown's located rows still show).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerRead {
    pub state: State,
    pub reason: String,
    pub input: Option<String>,
    /// Why `input` is `None` when the reason is not "nothing renderable" (a
    /// pane whose bytes were never read, say).
    pub input_absent: Option<String>,
}

impl ComposerRead {
    /// The kernel's witness (`session_lifecycle::input_from`'s input).
    pub fn witness(&self) -> ComposerWitness {
        match self.state {
            State::Clear => ComposerWitness::Empty,
            State::Draft => ComposerWitness::Text {
                bytes: u32::try_from(self.input.as_ref().map_or(0, String::len))
                    .unwrap_or(u32::MAX),
            },
            State::Unknown => ComposerWitness::Unreadable,
        }
    }
}

/// A custody read: the touched set's custody and the evidence it rests on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustodyRead {
    pub axis: CustodyAxis,
    pub evidence: String,
}

/// The kernel axes this host has no adapter for yet (A, S, P, W, O, R, the
/// mode, the pane kind, the close dial, the latch). The real host leaves every
/// one `None`, so each reads `Unknown`; a fake fills them to prove the fold.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtraAxes {
    pub activity: Option<Activity>,
    pub selfcont: Option<SelfConts>,
    pub parked: Option<Parked>,
    pub work: Option<Declared>,
    pub owned: Option<OwnedAxis>,
    pub revived: Option<Tri>,
    pub mode: Option<Mode>,
    pub pane_kind: Option<PaneKind>,
    pub close_dial: Option<Dial>,
    pub latch: Option<Latch>,
}

/// The interim narrowings the kernel does not carry (I2 is the composer
/// stamp). `None` is "not evaluated", which refuses; the real host evaluates
/// none of them yet (Phases 52/54).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Narrowings {
    /// Continuation-permit pacing.
    pub i3: Option<Tri>,
    /// Root-cwd move.
    pub i4: Option<Tri>,
    /// Close rate limit.
    pub i5: Option<Tri>,
    /// Tenant proof.
    pub i7: Option<Tri>,
}

impl Narrowings {
    pub fn each(&self) -> [(&'static str, Option<&Tri>); 4] {
        [
            ("I3", self.i3.as_ref()),
            ("I4", self.i4.as_ref()),
            ("I5", self.i5.as_ref()),
            ("I7", self.i7.as_ref()),
        ]
    }
}

/// Every per-session read the verdict takes (the pending count is read through
/// its own seam, [`super::PendingCount`]).
#[derive(Debug, Clone)]
pub struct SessionReads {
    pub transcript: Result<TranscriptStamp, String>,
    pub composer: ComposerRead,
    pub proc: Result<ProcStamp, String>,
    pub custody: Result<CustodyRead, String>,
    /// I1, from the running build and the pane's cell.
    pub host_caps: Result<HostCaps, String>,
    pub extra: ExtraAxes,
    pub narrowings: Narrowings,
}

/// What the guard is evaluated on.
#[derive(Debug, Clone)]
pub struct Assembled {
    pub state: SessionState,
    pub dials: Dials,
    pub host: HostCaps,
}

/// An observation made at `now`.
fn obs<T>(now: Timestamp) -> impl Fn(T) -> Observed<T> {
    move |v| Observed::new(v, now)
}

/// Build one session's kernel input from its reads. Anything not read stays
/// `Unknown`.
pub fn assemble(
    session_id: &str,
    now: Timestamp,
    row: Option<&SessionRow>,
    r: &SessionReads,
    drain: &DrainRead,
) -> Assembled {
    let mut s = SessionState::unread(session_id, now);

    // G1: coord's row as the runner observed it.
    if let Some(row) = row {
        s.coord_finished = obs(now)(match &row.coord_status {
            Some(st) => Tri::from_bool(st == "finished"),
            None => Tri::Unknown(Unk::new(
                "coord_row",
                row.coord_unobserved_reason
                    .clone()
                    .unwrap_or_else(|| "coord.observed.sessionStatus is null".into()),
            )),
        });
    }

    // H: only a complete live reading.
    if let Ok(p) = &r.proc {
        if let (Some(config_dir), Some(cc_version), Some(pane_shape)) =
            (&p.config_dir, &p.cc_version, p.pane_shape)
        {
            s.hosting = obs(now)(KHosting::Live {
                instance: Instance {
                    pid: p.pid,
                    proc_start: p.proc_start,
                },
                config_dir: config_dir.clone(),
                cc_version: cc_version.clone(),
                pane_shape,
                registry_seen: true,
            });
        }
    }

    // I: the composer witness is the only positive witness this host has.
    s.input = obs(now)(input_from(
        None,
        None,
        Some(&r.composer.witness()),
        false,
        now,
    ));

    // K.
    if let Ok(c) = &r.custody {
        s.custody = obs(now)(c.axis.clone());
    }

    let x = &r.extra;
    if let Some(v) = &x.activity {
        s.activity = obs(now)(v.clone());
    }
    if let Some(v) = &x.selfcont {
        s.selfcont = obs(now)(v.clone());
    }
    if let Some(v) = &x.parked {
        s.parked = obs(now)(v.clone());
    }
    if let Some(v) = &x.work {
        s.work = obs(now)(v.clone());
    }
    if let Some(v) = &x.owned {
        s.owned = obs(now)(v.clone());
    }
    if let Some(v) = &x.revived {
        s.revived = obs(now)(v.clone());
    }
    if let Some(m) = x.mode {
        s.mode = m;
    }
    if let Some(k) = x.pane_kind {
        s.pane_kind = k;
    }

    let dials = Dials {
        close: x.close_dial.unwrap_or(Dial::Unknown),
        cont: Dial::Unknown,
        resume_unfinished: Dial::Unknown,
        // Unreadable within one poll interval reads Unknown (G9).
        latch: x.latch.unwrap_or(Latch::Unreadable { since: now }),
        latch_poll_interval: Dur::mins(1),
        grace_override: None,
        budgets: Budgets::Unknown(Unk::new("budgets", "not read by this host")),
        resume_account_has_budget: Tri::unknown("budgets", "not read by this host"),
        wake: WakeBudget {
            headroom: None,
            used_this_tick: 0,
        },
        // I8, read as "no drain on the device but this run's own hold"; an
        // unreadable drain holds too.
        drain_or_self_hold: !drain.permits(),
        per_tab_never_prompt: false,
    };
    let host = r.host_caps.clone().unwrap_or(HostCaps {
        build_allowlisted: false,
        cell_allowlisted: false,
        ..HostCaps::INTERIM
    });
    Assembled {
        state: s,
        dials,
        host,
    }
}
