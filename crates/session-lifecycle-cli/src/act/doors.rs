//! The seams the actuators act through: the pane doors (the runner's
//! loopback), the lease, and the doors this PR cannot reach yet.
//!
//! Every actuator takes these as traits so that its refusal and failure cells
//! run against a scripted pane, and so that the production wiring is one small
//! struct each ([`HostDoors`], [`AbsentDoors`]).
//!
//! **The unbuilt doors fail closed.** The lease (Phase 26), the census poster
//! (Phase 50) and the C3 write (Phase 18) have no door on any running build.
//! [`AbsentDoors`] answers each with `door_absent`, naming the phase that
//! builds it; it never grants, never pretends and never falls back to acting
//! without one. Until those phases land, every `--act` of this crate refuses
//! at the lease, after its intent is journaled.

use serde::Serialize;

use crate::adapters::proc::Proc;
use crate::runner::{DoorError, Runner};
use crate::witness::{read_pane, PaneReading};

/// The pane's `claude`, identified so that a pid reused between two reads is
/// not mistaken for the same session (TOCTOU).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Identity {
    pub claude_pid: u32,
    pub root_pid: u32,
    /// `/proc/<claude_pid>/stat` field 22: with the pid it identifies the
    /// process, so a pid reused between two reads is a different identity.
    pub start_ticks: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claude {
    Running(Identity),
    Gone,
    Unknown(String),
}

/// The pane doors one typed exit or residue clear uses.
pub trait PaneDoors {
    fn read_pane(&self, terminal_id: &str) -> PaneReading;
    fn write(&self, terminal_id: &str, bytes: &[u8]) -> Result<(), DoorError>;
    fn delete(&self, terminal_id: &str) -> Result<(), DoorError>;
    /// Whether `GET /terminals` lists the pane as alive.
    fn listed(&self, terminal_id: &str) -> Result<bool, DoorError>;
    fn claude(&self, terminal_id: &str) -> Claude;
    fn sleep_ms(&self, ms: u64);
    fn now_unix(&self) -> i64;
}

/// Why a lease was not granted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refusal {
    /// `door_absent` or `lease_held` / `lease_unknown` from a real door.
    pub reason: String,
    pub door_absent: bool,
    /// The plan phase that builds the missing door.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub built_by_phase: Option<u32>,
}

/// Proof a lease was granted for one operation on one pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Grant {
    pub token: String,
}

pub trait Lease {
    fn acquire(&self, terminal_id: &str, op_id: &str) -> Result<Grant, Refusal>;
    fn release(&self, grant: Grant);
}

/// Census poster and C3 write: the other two unbuilt doors.
pub trait Posters {
    fn post_census(&self, op_id: &str) -> Result<(), Refusal>;
    fn write_c3(&self, op_id: &str) -> Result<(), Refusal>;
}

/// The production lease, census and C3: none of them exists yet.
pub struct AbsentDoors;

fn absent(door: &str, phase: u32) -> Refusal {
    Refusal {
        reason: format!("door_absent: {door} (built by lifecycle plan Phase {phase})"),
        door_absent: true,
        built_by_phase: Some(phase),
    }
}

impl Lease for AbsentDoors {
    fn acquire(&self, _terminal_id: &str, _op_id: &str) -> Result<Grant, Refusal> {
        Err(absent("lease", 26))
    }
    fn release(&self, _grant: Grant) {}
}

impl Posters for AbsentDoors {
    fn post_census(&self, _op_id: &str) -> Result<(), Refusal> {
        Err(absent("census", 50))
    }
    fn write_c3(&self, _op_id: &str) -> Result<(), Refusal> {
        Err(absent("c3", 18))
    }
}

/// The real pane doors: the runner's loopback plus this host's `/proc`.
pub struct HostDoors<'a> {
    pub runner: &'a Runner,
    pub proc: &'a Proc,
}

impl PaneDoors for HostDoors<'_> {
    fn read_pane(&self, terminal_id: &str) -> PaneReading {
        read_pane(self.runner, terminal_id)
    }

    fn write(&self, terminal_id: &str, bytes: &[u8]) -> Result<(), DoorError> {
        self.runner.write_terminal(terminal_id, bytes)
    }

    fn delete(&self, terminal_id: &str) -> Result<(), DoorError> {
        self.runner.delete_terminal(terminal_id)
    }

    fn listed(&self, terminal_id: &str) -> Result<bool, DoorError> {
        Ok(self
            .runner
            .terminals()?
            .iter()
            .any(|r| r.id == terminal_id && r.is_alive))
    }

    fn claude(&self, terminal_id: &str) -> Claude {
        let rows = match self.runner.terminals() {
            Ok(r) => r,
            Err(e) => return Claude::Unknown(format!("terminals:{e}")),
        };
        let Some(row) = rows.iter().find(|r| r.id == terminal_id && r.is_alive) else {
            // Not listed alive: the pane is gone, so is its claude.
            return Claude::Gone;
        };
        let Some(root_pid) = row.pid else {
            return Claude::Unknown("terminal row has no pid".into());
        };
        match self.proc.pane_claude(root_pid) {
            Ok(p) => match self.proc.stat(p.claude_pid) {
                Some(st) => Claude::Running(Identity {
                    claude_pid: p.claude_pid,
                    root_pid: p.root_pid,
                    start_ticks: st.start_ticks,
                }),
                None => Claude::Unknown("the pane's claude start time is unreadable".into()),
            },
            Err(e) if e.contains("not_running") || e.contains(":0_claude_in_pane") => Claude::Gone,
            Err(e) => Claude::Unknown(e),
        }
    }

    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }

    fn now_unix(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(0)
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A scripted pane for the actuators' cells.
    use std::cell::RefCell;

    use super::*;
    use crate::witness::classify::{Detail, Reading, State};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Composer {
        Clear,
        Text(String),
        Unreadable,
    }

    pub struct Pane {
        pub composer: RefCell<Composer>,
        pub alive: RefCell<bool>,
        pub shell_left: RefCell<bool>,
        pub identity: RefCell<Identity>,
        pub writes: RefCell<Vec<Vec<u8>>>,
        pub deletes: RefCell<u32>,
        /// Fail the Nth write (1-based), once.
        pub fail_write: RefCell<Option<usize>>,
        /// Whether a CR submits `/exit` (the composer text clears, claude exits).
        pub cr_exits: RefCell<bool>,
        /// Swap the claude identity after this many reads.
        pub swap_identity_after_reads: RefCell<Option<usize>>,
        pub reads: RefCell<usize>,
        /// After this many reads the composer becomes this (a user typing
        /// between a host's read and its write).
        pub change_after_reads: RefCell<Option<(usize, Composer)>>,
        pub now: RefCell<i64>,
    }

    impl Pane {
        pub fn new(composer: Composer) -> Pane {
            Pane {
                composer: RefCell::new(composer),
                alive: RefCell::new(true),
                shell_left: RefCell::new(true),
                identity: RefCell::new(Identity {
                    claude_pid: 4242,
                    root_pid: 4200,
                    start_ticks: 77,
                }),
                writes: RefCell::new(Vec::new()),
                deletes: RefCell::new(0),
                fail_write: RefCell::new(None),
                cr_exits: RefCell::new(true),
                swap_identity_after_reads: RefCell::new(None),
                reads: RefCell::new(0),
                change_after_reads: RefCell::new(None),
                now: RefCell::new(1_000),
            }
        }

        pub fn written(&self) -> Vec<String> {
            self.writes
                .borrow()
                .iter()
                .map(|w| String::from_utf8_lossy(w).into_owned())
                .collect()
        }
    }

    impl PaneDoors for Pane {
        fn read_pane(&self, terminal_id: &str) -> PaneReading {
            *self.reads.borrow_mut() += 1;
            let change = self.change_after_reads.borrow().clone();
            if let Some((n, c)) = change {
                if *self.reads.borrow() > n {
                    *self.composer.borrow_mut() = c;
                }
            }
            let reading = match &*self.composer.borrow() {
                Composer::Clear => Reading {
                    state: State::Clear,
                    reason: "clear".into(),
                    text: String::new(),
                    input_text: String::new(),
                    detail: Detail::default(),
                },
                Composer::Text(t) => Reading {
                    state: State::Draft,
                    reason: "draft".into(),
                    text: t.clone(),
                    input_text: t.clone(),
                    detail: Detail {
                        candidates: vec![[0, 2]],
                        ..Detail::default()
                    },
                },
                Composer::Unreadable => Reading {
                    state: State::Unknown,
                    reason: "unreadable".into(),
                    text: String::new(),
                    input_text: String::new(),
                    detail: Detail::default(),
                },
            };
            PaneReading {
                terminal_id: terminal_id.to_string(),
                cols: Some(120),
                rows: Some(30),
                bytes: Some(0),
                reading,
            }
        }

        fn write(&self, _terminal_id: &str, bytes: &[u8]) -> Result<(), DoorError> {
            let n = self.writes.borrow().len() + 1;
            if *self.fail_write.borrow() == Some(n) {
                *self.fail_write.borrow_mut() = None;
                return Err(DoorError::Transport("scripted write failure".into()));
            }
            self.writes.borrow_mut().push(bytes.to_vec());
            let s = String::from_utf8_lossy(bytes).into_owned();
            if s == "\r" {
                if *self.cr_exits.borrow()
                    && matches!(&*self.composer.borrow(), Composer::Text(t) if t == "/exit")
                {
                    *self.composer.borrow_mut() = Composer::Unreadable;
                    *self.alive.borrow_mut() = false;
                }
            } else if s.bytes().all(|b| b == 0x7f) {
                let mut c = self.composer.borrow_mut();
                if let Composer::Text(t) = &*c {
                    let keep = t.chars().count().saturating_sub(s.len());
                    let rest: String = t.chars().take(keep).collect();
                    *c = if rest.is_empty() {
                        Composer::Clear
                    } else {
                        Composer::Text(rest)
                    };
                }
            } else {
                let was_clear = matches!(&*self.composer.borrow(), Composer::Clear);
                if was_clear {
                    *self.composer.borrow_mut() = Composer::Text(s);
                }
            }
            Ok(())
        }

        fn delete(&self, _terminal_id: &str) -> Result<(), DoorError> {
            *self.deletes.borrow_mut() += 1;
            *self.shell_left.borrow_mut() = false;
            Ok(())
        }

        fn listed(&self, _terminal_id: &str) -> Result<bool, DoorError> {
            Ok(*self.alive.borrow() || *self.shell_left.borrow())
        }

        fn claude(&self, _terminal_id: &str) -> Claude {
            if let Some(n) = *self.swap_identity_after_reads.borrow() {
                if *self.reads.borrow() >= n {
                    self.identity.borrow_mut().claude_pid = 9999;
                }
            }
            if *self.alive.borrow() {
                Claude::Running(self.identity.borrow().clone())
            } else {
                Claude::Gone
            }
        }

        fn sleep_ms(&self, _ms: u64) {}

        fn now_unix(&self) -> i64 {
            *self.now.borrow()
        }
    }

    /// A lease that grants.
    pub struct Granting;
    impl Lease for Granting {
        fn acquire(&self, _t: &str, op: &str) -> Result<Grant, Refusal> {
            Ok(Grant {
                token: format!("lease-{op}"),
            })
        }
        fn release(&self, _g: Grant) {}
    }

    /// A lease the door refuses (held by a peer).
    pub struct Held;
    impl Lease for Held {
        fn acquire(&self, _t: &str, _op: &str) -> Result<Grant, Refusal> {
            Err(Refusal {
                reason: "lease_held".into(),
                door_absent: false,
                built_by_phase: None,
            })
        }
        fn release(&self, _g: Grant) {}
    }
}
