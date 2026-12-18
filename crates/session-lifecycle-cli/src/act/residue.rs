//! The T43 residue cell: the interim host was killed between typing `/exit`
//! and the CR, and on relaunch the composer holds exactly `/exit` (SP-N4).
//!
//! The residue is the host's OWN and is cleared and read back empty BEFORE
//! anything else touches the pane: it is never read as a `Draft`, never
//! pasted over (which would merge with it and submit `/exit<message>`), and
//! never submitted. What makes it ours is the journal: an operation that
//! journaled `exit.typed` and never reached a terminal record
//! (`exit.closed`, `exit.residue_cleared`, `exit.residue_absent`). A composer
//! holding `/exit` with no such record is the user's text and is left alone,
//! as is a composer holding anything else.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::json;

use super::doors::{Lease, PaneDoors};
use super::exit::EXIT_TEXT;
use super::journal::{Entry, Journal, JournalError};
use super::pane_lock::PaneLock;
use crate::runner::check_terminal_id;
use crate::witness::classify::State;
use crate::witness::echo_confirmed;

/// One DEL per character of `/exit`.
const CLEAR_BYTES: &[u8] = &[0x7f; EXIT_TEXT.len()];

const TERMINAL_KINDS: &[&str] = &["exit.closed", "exit.residue_cleared", "exit.residue_absent"];

/// A typed exit that journaled its typing and never finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenTyping {
    pub op_id: String,
    pub terminal_id: String,
}

/// The unfinished typed exits for `terminal_id`, oldest first.
pub fn open_typings(entries: &[Entry], terminal_id: &str) -> Vec<OpenTyping> {
    let mut ops: BTreeMap<&str, (u64, bool, bool, &str)> = BTreeMap::new();
    for e in entries {
        let Some(t) = e.terminal_id.as_deref() else {
            continue;
        };
        if t != terminal_id {
            continue;
        }
        let o = ops
            .entry(e.op_id.as_str())
            .or_insert((e.seq, false, false, t));
        if e.kind == "exit.typed" {
            o.1 = true;
        }
        if TERMINAL_KINDS.contains(&e.kind.as_str()) {
            o.2 = true;
        }
        // A failure that proves the composer cannot hold residue (claude is
        // gone, or the composer read back empty after the CR) leaves nothing
        // to clear.
        if e.kind == "exit.failed"
            && e.detail.get("residue_possible").and_then(|v| v.as_bool()) == Some(false)
        {
            o.2 = true;
        }
    }
    let mut open: Vec<(u64, OpenTyping)> = ops
        .into_iter()
        .filter(|(_, (_, typed, done, _))| *typed && !*done)
        .map(|(op, (seq, _, _, t))| {
            (
                seq,
                OpenTyping {
                    op_id: op.to_string(),
                    terminal_id: t.to_string(),
                },
            )
        })
        .collect();
    open.sort_by_key(|(s, _)| *s);
    open.into_iter().map(|(_, o)| o).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Recovery {
    /// No journaled typing is unfinished for this pane: nothing to clear, and
    /// whatever the composer holds is not ours.
    NothingOwed,
    /// Residue cleared and read back `Clear` twice.
    Cleared { ops: Vec<String> },
    /// The journal owes a clear but the composer is already empty.
    Absent { ops: Vec<String> },
    /// Left untouched, with the reason: the composer holds something that is
    /// not exactly our residue, or could not be read.
    LeftInPlace { reason: String },
    /// Refused before any byte (input, lock, journal or lease).
    Refused { by: String, reason: String },
    /// A write or read-back failed, or the clear landed and read back empty
    /// but journaling it did not (`reason` says which).
    Failed { reason: String },
}

pub struct ResidueRun<'a, D: PaneDoors, L: Lease> {
    pub doors: &'a D,
    pub lease: &'a L,
    pub journal: &'a Journal,
}

impl<D: PaneDoors, L: Lease> ResidueRun<'_, D, L> {
    fn log(
        &self,
        kind: &str,
        op: &str,
        t: &str,
        detail: serde_json::Value,
    ) -> Result<(), JournalError> {
        self.journal
            .append(self.doors.now_unix(), kind, op, Some(t), None, detail)
            .map(|_| ())
    }

    /// Clear this host's own `/exit` residue from `terminal_id`, if the
    /// journal says there is some. Run it before ANY other action on the pane.
    pub fn recover(&self, terminal_id: &str, recovery_op: &str) -> Recovery {
        if check_terminal_id(terminal_id).is_err() {
            return Recovery::Refused {
                by: "input".into(),
                reason: "not a terminal id".into(),
            };
        }
        // The per-pane lock is taken BEFORE the journal is read and held to
        // the release: a typed exit still running on this pane holds it, so
        // its in-flight `/exit` is never cleared from under it.
        let _lock = match PaneLock::acquire(self.journal.dir(), terminal_id) {
            Ok(l) => l,
            Err(r) => {
                return Recovery::Refused {
                    by: "lock".into(),
                    reason: r.reason,
                }
            }
        };
        let history = match self.journal.read() {
            Ok(h) => h,
            Err(e) => {
                return Recovery::Refused {
                    by: "journal".into(),
                    reason: e.to_string(),
                }
            }
        };
        let owed = open_typings(&history.entries, terminal_id);
        if owed.is_empty() {
            return Recovery::NothingOwed;
        }
        let ops: Vec<String> = owed.iter().map(|o| o.op_id.clone()).collect();

        // Journal, then lease.
        if let Err(e) = self.log(
            "residue.intent",
            recovery_op,
            terminal_id,
            json!({"ops": ops}),
        ) {
            return Recovery::Refused {
                by: "journal".into(),
                reason: e.to_string(),
            };
        }
        let grant = match self.lease.acquire(terminal_id, recovery_op) {
            Ok(g) => g,
            Err(r) => {
                let _ = self.log(
                    "residue.refused",
                    recovery_op,
                    terminal_id,
                    json!({"by": "lease", "reason": r.reason}),
                );
                return Recovery::Refused {
                    by: "lease".into(),
                    reason: r.reason,
                };
            }
        };
        let out = self.clear(&grant, terminal_id, recovery_op, &ops);
        self.lease.release(grant);
        out
    }

    fn clear(
        &self,
        grant: &super::doors::Grant,
        t: &str,
        recovery_op: &str,
        ops: &[String],
    ) -> Recovery {
        // The pane must hold a running claude we can identify.
        let super::doors::Claude::Running(id) = self.doors.claude(t) else {
            return self.leave(
                t,
                recovery_op,
                "the pane's claude is not provably running".into(),
            );
        };
        // Two reads that agree before any decision (a transient redraw or a
        // modal over the composer reads once and is gone).
        let first = self.doors.read_pane(t).reading;
        let second = self.doors.read_pane(t).reading;
        if first.state != second.state || first.input_text != second.input_text {
            return self.leave(
                t,
                recovery_op,
                "the composer changed between two reads".into(),
            );
        }
        match first.state {
            State::Clear => {
                for op in ops {
                    if let Err(e) =
                        self.log("exit.residue_absent", op, t, json!({"by": recovery_op}))
                    {
                        return Recovery::Refused {
                            by: "journal".into(),
                            reason: e.to_string(),
                        };
                    }
                }
                return Recovery::Absent { ops: ops.to_vec() };
            }
            State::Unknown => {
                return self.leave(
                    t,
                    recovery_op,
                    format!("the composer is unreadable: {}", first.reason),
                );
            }
            State::Draft => {}
        }
        // Exactly our residue, as the exit's own echo read defines it: one
        // composer whose non-dim text is exactly `/exit`. Anything else is
        // somebody's draft and is never touched.
        let echo = echo_confirmed(&first);
        if !echo.confirmed {
            return self.leave(
                t,
                recovery_op,
                format!(
                    "the composer holds a draft that is not exactly `/exit` ({})",
                    echo.reason
                ),
            );
        }
        // Same-instant re-read, immediately before the first byte: still
        // exactly `/exit`, same claude process.
        let last = self.doors.read_pane(t).reading;
        if !echo_confirmed(&last).confirmed
            || self.doors.claude(t) != super::doors::Claude::Running(id)
        {
            return self.leave(
                t,
                recovery_op,
                "the composer or the claude changed before the clear".into(),
            );
        }
        if let Err(e) = grant.covers(t, self.doors.now_unix()) {
            let why = e.to_string();
            let _ = self.log(
                "residue.refused",
                recovery_op,
                t,
                json!({"by": "lease", "reason": why}),
            );
            return Recovery::Refused {
                by: "lease".into(),
                reason: why,
            };
        }
        if let Err(e) = self.doors.write(grant, t, CLEAR_BYTES) {
            let _ = self.log(
                "residue.failed",
                recovery_op,
                t,
                json!({"reason": e.to_string()}),
            );
            return Recovery::Failed {
                reason: format!("clearing write: {e}"),
            };
        }
        // Read back empty, twice (same-instant re-read).
        for n in 1..=2 {
            let r = self.doors.read_pane(t).reading;
            if r.state != State::Clear {
                let why = format!(
                    "read-back {n}: the composer reads {} ({})",
                    r.state.as_str(),
                    r.reason
                );
                let _ = self.log("residue.failed", recovery_op, t, json!({"reason": why}));
                return Recovery::Failed { reason: why };
            }
        }
        for op in ops {
            if let Err(e) = self.log("exit.residue_cleared", op, t, json!({"by": recovery_op})) {
                // NOT `Refused`: the DELs were written and the composer read
                // back empty. Only the record is missing, so the debt stays
                // owed and the next recovery resolves it as `Absent`.
                return Recovery::Failed {
                    reason: format!(
                        "the residue was cleared and read back empty, but journaling \
                         `exit.residue_cleared` for {op} failed: {e}"
                    ),
                };
            }
        }
        Recovery::Cleared { ops: ops.to_vec() }
    }

    fn leave(&self, t: &str, recovery_op: &str, reason: String) -> Recovery {
        let _ = self.log(
            "residue.left_in_place",
            recovery_op,
            t,
            json!({"reason": reason}),
        );
        Recovery::LeftInPlace { reason }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::act::doors::fake::{Composer, Granting, Held, Pane};
    use crate::act::doors::AbsentDoors;
    use crate::act::exit::{admit_exit, ExitRun, Outcome};
    use crate::act::journal::tests::tmp;
    use crate::build_id::Admission;

    const T: &str = "e5ca254f-4f70-41f2-be1a-e4c5184f749a";

    fn journal(tag: &str) -> Journal {
        Journal::at(&tmp(tag), "dev-1").expect("journal")
    }

    /// The T43 setup: a typed exit that was killed between `/exit` and the CR.
    /// The killed host journaled `exit.typed`, wrote `/exit`, and never
    /// reached `exit.submitting`.
    fn killed_between_exit_and_cr(j: &Journal, p: &Pane) {
        let i1 = Admission {
            admitted: true,
            reason: "r".into(),
            evidence: None,
        };
        let a = admit_exit(T, &i1, &p.read_pane(T).reading).expect("admit");
        // run the exit to the point of the kill: a pane whose CR write fails
        // and then the process is "killed" (nothing after it runs)
        *p.fail_write.borrow_mut() = Some(2);
        let run = ExitRun {
            doors: p,
            lease: &Granting,
            journal: j,
        };
        let out = run.typed_exit(a, "killed-op");
        assert!(matches!(out, Outcome::Failed { step: 4, .. }), "{out:?}");
        assert_eq!(
            *p.composer.borrow(),
            Composer::Text("/exit".into()),
            "the residue is on the pane"
        );
    }

    fn run<'a>(p: &'a Pane, j: &'a Journal) -> ResidueRun<'a, Pane, Granting> {
        ResidueRun {
            doors: p,
            lease: &Granting,
            journal: j,
        }
    }

    #[test]
    fn t43_the_residue_is_cleared_and_read_back_empty() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43");
        killed_between_exit_and_cr(&j, &p);
        let writes_before = p.written().len();
        let r = run(&p, &j).recover(T, "recover-1");
        assert_eq!(
            r,
            Recovery::Cleared {
                ops: vec!["killed-op".into()]
            }
        );
        assert_eq!(*p.composer.borrow(), Composer::Clear);
        // only the clearing write; never a CR, never a paste
        let after = &p.written()[writes_before..];
        assert_eq!(after, ["\u{7f}\u{7f}\u{7f}\u{7f}\u{7f}"]);
        assert!(!p
            .written()
            .iter()
            .skip(writes_before)
            .any(|w| w.contains('\r')));
        // and the journal now says it is resolved: a second recovery owes nothing
        assert_eq!(run(&p, &j).recover(T, "recover-2"), Recovery::NothingOwed);
    }

    #[test]
    fn t43_a_second_relaunch_never_clears_what_is_no_longer_ours() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43b");
        killed_between_exit_and_cr(&j, &p);
        assert!(matches!(
            run(&p, &j).recover(T, "r1"),
            Recovery::Cleared { .. }
        ));
        // the user now types `/exit` themselves: a journal with nothing owed
        *p.composer.borrow_mut() = Composer::Text("/exit".into());
        let w = p.written().len();
        assert_eq!(run(&p, &j).recover(T, "r2"), Recovery::NothingOwed);
        assert_eq!(
            p.written().len(),
            w,
            "the user's own `/exit` is not ours to delete"
        );
    }

    #[test]
    fn a_draft_that_is_not_exactly_the_residue_is_never_touched() {
        for text in ["/exit now", "/exi", "hello /exit", "/exit\nand more"] {
            let p = Pane::new(Composer::Clear);
            let j = journal("t43c");
            killed_between_exit_and_cr(&j, &p);
            *p.composer.borrow_mut() = Composer::Text(text.into());
            let w = p.written().len();
            let r = run(&p, &j).recover(T, "r");
            assert!(matches!(r, Recovery::LeftInPlace { .. }), "{text:?}: {r:?}");
            assert_eq!(p.written().len(), w, "{text:?}: no byte may touch a draft");
        }
    }

    #[test]
    fn a_user_who_types_between_the_read_and_the_clear_loses_nothing() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43k");
        killed_between_exit_and_cr(&j, &p);
        let w = p.written().len();
        // after the two agreeing reads, the user appends text
        let n = *p.reads.borrow() + 2;
        *p.change_after_reads.borrow_mut() = Some((n, Composer::Text("/exitx".into())));
        let r = run(&p, &j).recover(T, "r");
        assert!(matches!(r, Recovery::LeftInPlace { .. }), "{r:?}");
        assert_eq!(p.written().len(), w, "no DEL reached the user's text");
    }

    #[test]
    fn a_flickering_composer_never_resolves_the_debt() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43l");
        killed_between_exit_and_cr(&j, &p);
        // one Clear reading (a redraw) between two `/exit` readings
        *p.composer.borrow_mut() = Composer::Clear;
        *p.change_after_reads.borrow_mut() =
            Some((*p.reads.borrow() + 1, Composer::Text("/exit".into())));
        let r = run(&p, &j).recover(T, "r");
        assert!(matches!(r, Recovery::LeftInPlace { .. }), "{r:?}");
        assert_eq!(
            open_typings(&j.read().expect("read").entries, T).len(),
            1,
            "still owed"
        );
    }

    #[test]
    fn a_delivered_cr_leaves_no_residue_owed() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43m");
        let i1 = Admission {
            admitted: true,
            reason: "r".into(),
            evidence: None,
        };
        let a = admit_exit(T, &i1, &p.read_pane(T).reading).expect("admit");
        // the CR lands and empties the composer, but claude stays: step 5
        // fails with the composer read back Clear
        *p.cr_exits.borrow_mut() = false;
        *p.change_after_reads.borrow_mut() = Some((*p.reads.borrow() + 4, Composer::Clear));
        let out = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        }
        .typed_exit(a, "op");
        assert!(
            matches!(
                out,
                Outcome::Failed {
                    step: 5,
                    residue_possible: false,
                    ..
                }
            ),
            "{out:?}"
        );
        assert!(open_typings(&j.read().expect("read").entries, T).is_empty());
        // the user later types `/exit` themselves: not ours to delete
        *p.composer.borrow_mut() = Composer::Text("/exit".into());
        assert_eq!(run(&p, &j).recover(T, "r"), Recovery::NothingOwed);
    }

    #[test]
    fn a_cr_that_did_not_take_leaves_the_residue_owed_and_recover_clears_it() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43n");
        let i1 = Admission {
            admitted: true,
            reason: "r".into(),
            evidence: None,
        };
        let a = admit_exit(T, &i1, &p.read_pane(T).reading).expect("admit");
        // the CR is written but does not take: `/exit` stays, claude stays
        *p.cr_exits.borrow_mut() = false;
        let out = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        }
        .typed_exit(a, "op");
        assert!(matches!(out, Outcome::Failed { step: 5, .. }), "{out:?}");
        assert_eq!(open_typings(&j.read().expect("read").entries, T).len(), 1);
        assert_eq!(
            run(&p, &j).recover(T, "r"),
            Recovery::Cleared {
                ops: vec!["op".into()]
            }
        );
        assert_eq!(*p.composer.borrow(), Composer::Clear);
    }

    #[test]
    fn a_journal_failure_after_the_clear_reports_the_clear_never_a_refusal() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43o");
        killed_between_exit_and_cr(&j, &p);
        // the DELs land, then the journal becomes unwritable (a corrupt line)
        struct BreaksJournal<'a>(&'a Pane, &'a Journal);
        impl PaneDoors for BreaksJournal<'_> {
            fn read_pane(&self, t: &str) -> crate::witness::PaneReading {
                self.0.read_pane(t)
            }
            fn write(
                &self,
                g: &crate::act::doors::Grant,
                t: &str,
                b: &[u8],
            ) -> Result<(), crate::runner::DoorError> {
                let r = self.0.write(g, t, b);
                let mut f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(self.1.path())
                    .expect("open");
                std::io::Write::write_all(&mut f, b"not json\n").expect("corrupt");
                r
            }
            fn delete(
                &self,
                g: &crate::act::doors::Grant,
                t: &str,
            ) -> Result<(), crate::runner::DoorError> {
                self.0.delete(g, t)
            }
            fn listed(&self, t: &str) -> Result<bool, crate::runner::DoorError> {
                self.0.listed(t)
            }
            fn claude(&self, t: &str) -> crate::act::doors::Claude {
                self.0.claude(t)
            }
            fn sleep_ms(&self, _: u64) {}
            fn now_unix(&self) -> i64 {
                1
            }
        }
        let d = BreaksJournal(&p, &j);
        let r = ResidueRun {
            doors: &d,
            lease: &Granting,
            journal: &j,
        }
        .recover(T, "r");
        match &r {
            Recovery::Failed { reason } => {
                assert!(reason.contains("cleared and read back empty"), "{reason}")
            }
            o => panic!("the clear happened; {o:?} claims it did not"),
        }
        assert_eq!(*p.composer.borrow(), Composer::Clear, "the DELs landed");
    }

    #[test]
    fn an_unreadable_composer_is_left_in_place() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43d");
        killed_between_exit_and_cr(&j, &p);
        *p.composer.borrow_mut() = Composer::Unreadable;
        let w = p.written().len();
        assert!(matches!(
            run(&p, &j).recover(T, "r"),
            Recovery::LeftInPlace { .. }
        ));
        assert_eq!(p.written().len(), w);
    }

    #[test]
    fn a_composer_that_is_already_clear_resolves_the_debt_without_a_write() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43e");
        killed_between_exit_and_cr(&j, &p);
        *p.composer.borrow_mut() = Composer::Clear;
        let w = p.written().len();
        assert!(matches!(
            run(&p, &j).recover(T, "r"),
            Recovery::Absent { .. }
        ));
        assert_eq!(p.written().len(), w);
        assert_eq!(run(&p, &j).recover(T, "r2"), Recovery::NothingOwed);
    }

    #[test]
    fn a_composer_holding_exit_with_no_journal_record_is_the_users() {
        let p = Pane::new(Composer::Text("/exit".into()));
        let j = journal("t43f");
        assert_eq!(run(&p, &j).recover(T, "r"), Recovery::NothingOwed);
        assert!(p.written().is_empty());
    }

    #[test]
    fn a_clear_that_does_not_read_back_empty_is_a_failure_and_stays_owed() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43g");
        killed_between_exit_and_cr(&j, &p);
        // the pane ignores the DELs
        struct Deaf<'a>(&'a Pane);
        impl PaneDoors for Deaf<'_> {
            fn read_pane(&self, t: &str) -> crate::witness::PaneReading {
                self.0.read_pane(t)
            }
            fn write(
                &self,
                g: &crate::act::doors::Grant,
                t: &str,
                _: &[u8],
            ) -> Result<(), crate::runner::DoorError> {
                g.covers(t, self.now_unix())
            }
            fn delete(
                &self,
                g: &crate::act::doors::Grant,
                t: &str,
            ) -> Result<(), crate::runner::DoorError> {
                self.0.delete(g, t)
            }
            fn listed(&self, t: &str) -> Result<bool, crate::runner::DoorError> {
                self.0.listed(t)
            }
            fn claude(&self, t: &str) -> crate::act::doors::Claude {
                self.0.claude(t)
            }
            fn sleep_ms(&self, _: u64) {}
            fn now_unix(&self) -> i64 {
                1
            }
        }
        let d = Deaf(&p);
        let r = ResidueRun {
            doors: &d,
            lease: &Granting,
            journal: &j,
        }
        .recover(T, "r");
        assert!(matches!(r, Recovery::Failed { .. }), "{r:?}");
        // still owed: the next relaunch tries again
        assert_eq!(open_typings(&j.read().expect("read").entries, T).len(), 1);
    }

    #[test]
    fn the_lease_gates_the_clear_after_the_intent_is_journaled() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43h");
        killed_between_exit_and_cr(&j, &p);
        let w = p.written().len();
        for lease_refusal in ["held", "absent"] {
            let r = if lease_refusal == "held" {
                ResidueRun {
                    doors: &p,
                    lease: &Held,
                    journal: &j,
                }
                .recover(T, "r")
            } else {
                ResidueRun {
                    doors: &p,
                    lease: &AbsentDoors,
                    journal: &j,
                }
                .recover(T, "r")
            };
            assert!(
                matches!(r, Recovery::Refused { ref by, .. } if by == "lease"),
                "{r:?}"
            );
        }
        assert_eq!(p.written().len(), w, "a refused lease writes nothing");
        let kinds: Vec<String> = j
            .read()
            .expect("read")
            .entries
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert!(
            kinds.iter().filter(|k| *k == "residue.intent").count() == 2,
            "{kinds:?}"
        );
    }

    #[test]
    fn an_expired_grant_clears_nothing() {
        use crate::act::doors::fake::GrantingUntil;
        let p = Pane::new(Composer::Clear);
        let j = journal("t43exp");
        killed_between_exit_and_cr(&j, &p);
        let w = p.written().len();
        // the pane's clock reads 1_000: the grant has expired by then
        let r = ResidueRun {
            doors: &p,
            lease: &GrantingUntil(1_000),
            journal: &j,
        }
        .recover(T, "r");
        assert!(
            matches!(r, Recovery::Refused { ref by, ref reason } if by == "lease" && reason.contains("expired")),
            "{r:?}"
        );
        assert_eq!(p.written().len(), w, "no DEL was written");
        assert_eq!(open_typings(&j.read().expect("read").entries, T).len(), 1);
    }

    #[test]
    fn a_pane_another_actuator_holds_is_never_cleared() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43lock");
        killed_between_exit_and_cr(&j, &p);
        let w = p.written().len();
        let held = crate::act::pane_lock::PaneLock::acquire(j.dir(), T).expect("held");
        let r = run(&p, &j).recover(T, "r");
        assert!(
            matches!(r, Recovery::Refused { ref by, .. } if by == "lock"),
            "{r:?}"
        );
        assert_eq!(p.written().len(), w);
        drop(held);
        assert!(matches!(
            run(&p, &j).recover(T, "r2"),
            Recovery::Cleared { .. }
        ));
    }

    #[test]
    fn a_closed_exit_leaves_nothing_owed() {
        let p = Pane::new(Composer::Clear);
        let j = journal("t43i");
        let i1 = Admission {
            admitted: true,
            reason: "r".into(),
            evidence: None,
        };
        let a = admit_exit(T, &i1, &p.read_pane(T).reading).expect("admit");
        let out = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        }
        .typed_exit(a, "ok-op");
        assert!(matches!(out, Outcome::Closed { .. }));
        assert!(open_typings(&j.read().expect("read").entries, T).is_empty());
    }

    #[test]
    fn a_corrupt_journal_refuses_rather_than_guessing_what_is_owed() {
        let p = Pane::new(Composer::Text("/exit".into()));
        let d = tmp("t43j");
        let j = Journal::at(&d, "dev-1").expect("journal");
        std::fs::write(j.path(), "garbage\n{\"seq\":2}\n").expect("write");
        let r = run(&p, &j).recover(T, "r");
        assert!(
            matches!(r, Recovery::Refused { ref by, .. } if by == "journal"),
            "{r:?}"
        );
        assert!(p.written().is_empty());
    }
}
