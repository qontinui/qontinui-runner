//! The seams the actuators act through: the pane doors (the runner's
//! loopback) and the lease.
//!
//! Every actuator takes these as traits so that its refusal and failure cells
//! run against a scripted pane, and so that the production wiring is one small
//! struct each ([`HostDoors`] here; the lease is [`crate::coord::lease::CoordLease`]
//! and the C3 writer [`crate::coord::CoordPosters`]).
//!
//! `AbsentDoors` is a TEST DOUBLE only (PR 4b): it refuses every lease and
//! C3 write with `door_absent`, which the real doors now say only when a call
//! finds a door absent. There is no census poster: one census writer runs per
//! device (Phase 50), and this crate only READS census state.

use serde::Serialize;

use crate::adapters::proc::Proc;
use crate::runner::{DoorError, Runner};
use crate::witness::{read_pane, PaneReading};

/// The pane's `claude`, identified so that a pid reused between two reads is
/// not mistaken for the same session (TOCTOU).
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// The pane doors the actuators use. None of them ends a tab.
pub trait PaneDoors {
    fn read_pane(&self, terminal_id: &str) -> PaneReading;
    /// Write to the pane. Takes the [`Grant`] the lease issued for THIS pane:
    /// an actuator cannot reach a pane write without holding one, and a
    /// grant for another pane, or one past its `expires_at`, is refused
    /// before any byte is sent ([`Grant::covers`]).
    fn write(&self, grant: &Grant, terminal_id: &str, bytes: &[u8]) -> Result<(), DoorError>;
    fn claude(&self, terminal_id: &str) -> Claude;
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

/// Proof a lease was granted for one operation on one pane, until
/// `expires_at_unix`.
///
/// Only this crate's [`Lease`] implementations mint one ([`Grant::new`] is
/// crate-private), it is not `Clone`, and [`Lease::release`] consumes it, so a
/// pane write cannot be reached without a live grant for that pane.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Grant {
    lease_id: String,
    terminal_id: String,
    /// Unix seconds, the clock [`PaneDoors::now_unix`] reads: the grant
    /// covers nothing at or past it.
    expires_at_unix: i64,
}

impl Grant {
    pub(crate) fn new(
        lease_id: impl Into<String>,
        terminal_id: impl Into<String>,
        expires_at_unix: i64,
    ) -> Grant {
        Grant {
            lease_id: lease_id.into(),
            terminal_id: terminal_id.into(),
            expires_at_unix,
        }
    }

    pub fn lease_id(&self) -> &str {
        &self.lease_id
    }

    pub fn terminal_id(&self) -> &str {
        &self.terminal_id
    }

    pub fn expires_at_unix(&self) -> i64 {
        self.expires_at_unix
    }

    /// `Ok` when this grant covers `terminal_id` at `now_unix`, else the
    /// refusal every pane door returns before sending anything: a grant for
    /// another pane, or one at or past its `expires_at`, covers nothing.
    pub fn covers(&self, terminal_id: &str, now_unix: i64) -> Result<(), DoorError> {
        if self.terminal_id != terminal_id {
            return Err(DoorError::Refused(format!(
                "the lease grant {} is for pane {}, not {terminal_id}",
                self.lease_id, self.terminal_id
            )));
        }
        if now_unix >= self.expires_at_unix {
            return Err(DoorError::Refused(format!(
                "the lease grant {} expired at {} (now {now_unix})",
                self.lease_id, self.expires_at_unix
            )));
        }
        Ok(())
    }
}

pub trait Lease {
    fn acquire(&self, terminal_id: &str, op_id: &str) -> Result<Grant, Refusal>;
    fn release(&self, grant: Grant);
}

/// The C3 write (`POST /sessions/:id/lifecycle-events`).
pub trait Posters {
    fn write_c3(&self, op_id: &str) -> Result<(), Refusal>;
}

/// A lease and C3 writer that refuse everything with `door_absent`: a test
/// double (the production doors are in [`crate::coord`]).
#[cfg(test)]
pub struct AbsentDoors;

#[cfg(test)]
fn absent(door: &str, phase: u32) -> Refusal {
    Refusal {
        reason: format!("door_absent: {door} (built by lifecycle plan Phase {phase})"),
        door_absent: true,
        built_by_phase: Some(phase),
    }
}

#[cfg(test)]
impl Lease for AbsentDoors {
    fn acquire(&self, _terminal_id: &str, _op_id: &str) -> Result<Grant, Refusal> {
        Err(absent("lease", 26))
    }
    fn release(&self, _grant: Grant) {}
}

#[cfg(test)]
impl Posters for AbsentDoors {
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

    fn write(&self, grant: &Grant, terminal_id: &str, bytes: &[u8]) -> Result<(), DoorError> {
        grant.covers(terminal_id, self.now_unix())?;
        self.runner.write_terminal(terminal_id, bytes)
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
        /// Whether the pane runs a `claude`.
        pub alive: RefCell<bool>,
        pub identity: RefCell<Identity>,
        pub writes: RefCell<Vec<Vec<u8>>>,
        /// Fail the Nth write (1-based), once.
        pub fail_write: RefCell<Option<usize>>,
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
                identity: RefCell::new(Identity {
                    claude_pid: 4242,
                    root_pid: 4200,
                    start_ticks: 77,
                }),
                writes: RefCell::new(Vec::new()),
                fail_write: RefCell::new(None),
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

        fn write(&self, grant: &Grant, terminal_id: &str, bytes: &[u8]) -> Result<(), DoorError> {
            grant.covers(terminal_id, self.now_unix())?;
            let n = self.writes.borrow().len() + 1;
            if *self.fail_write.borrow() == Some(n) {
                *self.fail_write.borrow_mut() = None;
                return Err(DoorError::Transport("scripted write failure".into()));
            }
            self.writes.borrow_mut().push(bytes.to_vec());
            // Each DEL takes one character off the composer's end.
            let dels = bytes.iter().filter(|b| **b == 0x7f).count();
            let mut c = self.composer.borrow_mut();
            if let Composer::Text(t) = &*c {
                let keep = t.chars().count().saturating_sub(dels);
                let rest: String = t.chars().take(keep).collect();
                *c = if rest.is_empty() {
                    Composer::Clear
                } else {
                    Composer::Text(rest)
                };
            }
            Ok(())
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

        fn now_unix(&self) -> i64 {
            *self.now.borrow()
        }
    }

    /// A lease that grants, with no expiry inside any test's clock.
    pub struct Granting;
    impl Lease for Granting {
        fn acquire(&self, t: &str, op: &str) -> Result<Grant, Refusal> {
            Ok(Grant::new(format!("lease-{op}"), t, i64::MAX))
        }
        fn release(&self, _g: Grant) {}
    }

    /// A lease that grants until `.0` (unix seconds).
    pub struct GrantingUntil(pub i64);
    impl Lease for GrantingUntil {
        fn acquire(&self, t: &str, op: &str) -> Result<Grant, Refusal> {
            Ok(Grant::new(format!("lease-{op}"), t, self.0))
        }
        fn release(&self, _g: Grant) {}
    }

    /// A broken lease that grants for a different pane than asked.
    pub struct Foreign;
    impl Lease for Foreign {
        fn acquire(&self, _t: &str, op: &str) -> Result<Grant, Refusal> {
            Ok(Grant::new(
                format!("lease-{op}"),
                "some-other-pane",
                i64::MAX,
            ))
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

#[cfg(test)]
mod tests {
    use super::fake::{Composer, Pane};
    use super::*;

    const T: &str = "e5ca254f-4f70-41f2-be1a-e4c5184f749a";

    #[test]
    fn an_expired_grant_refuses_before_any_byte() {
        let p = Pane::new(Composer::Clear);
        *p.now.borrow_mut() = 1_000;
        let g = Grant::new("lease-1", T, 1_000);
        assert!(matches!(g.covers(T, 1_000), Err(DoorError::Refused(_))));
        assert!(g.covers(T, 999).is_ok());
        assert!(matches!(p.write(&g, T, b"x"), Err(DoorError::Refused(_))));
        assert!(p.writes.borrow().is_empty(), "no byte was written");
    }

    #[test]
    fn a_grant_for_another_pane_refuses_before_any_byte() {
        let p = Pane::new(Composer::Clear);
        let g = Grant::new("lease-1", "other-pane", i64::MAX);
        let e = p.write(&g, T, b"x").expect_err("foreign grant");
        assert!(e.to_string().contains("other-pane"), "{e}");
        assert!(p.writes.borrow().is_empty());
    }
}
