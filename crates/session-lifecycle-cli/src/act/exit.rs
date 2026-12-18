//! The typed exit (architecture §4.3 steps 0-5), the interim host's close.
//!
//! The only door that ends a session cleanly on a running build is the user's
//! own: type `/exit` and press Enter. E-CL1 measured that sequence; this is it
//! as a state machine whose every step is journaled and re-read:
//!
//! 0. **Admit**: I1 admits `close` for this build and cell, and the composer
//!    reads `Clear` ([`admit_exit`] builds the only proof [`typed_exit`]
//!    accepts).
//! 1. **Lock, journal, then lease**: the per-pane lock
//!    ([`super::pane_lock`]) is taken and held to the release; the intent is fsynced to the journal BEFORE the
//!    lease is asked for, so a host killed at any later point leaves a record
//!    of what it was about to do. A refused lease ends the operation; the
//!    intent stays journaled.
//! 2. **Same-instant re-read**: the composer reads `Clear` again, and the
//!    pane's `claude` is the same process, immediately before the first byte.
//! 3. **Type `/exit` WITHOUT the CR** (`POST /terminals/{id}/write`), journal
//!    it, then read the echo through `GET /terminals/{id}/buffer`: exactly one
//!    composer holding exactly `/exit`.
//! 4. **Re-read, then CR**: the echo is read a second time and the identity
//!    re-checked; only then is the CR written. Anything but two confirming
//!    reads leaves the residue for [`super::residue`] to clear, and the CR
//!    unsent.
//! 5. **Read-backs**: the pane's `claude` is gone, and the residual shell is
//!    removed with `DELETE /terminals/{id}` in BOTH launch shapes (E-CL1 C1: a
//!    direct pane's PTY dies with `claude`, a bash pane keeps its shell), then
//!    the pane reads not-listed.
//!
//! No step proceeds on an UNKNOWN reading.

use serde::Serialize;
use serde_json::json;

use super::doors::{Claude, Grant, Identity, Lease, PaneDoors};
use super::journal::{Journal, JournalError};
use super::pane_lock::PaneLock;
use crate::build_id::Admission;
use crate::runner::check_terminal_id;
use crate::witness::classify::State;
use crate::witness::{echo_confirmed, Reading};

/// The exact bytes of step 3 and step 4.
pub const EXIT_TEXT: &[u8] = b"/exit";
pub const CR: &[u8] = b"\r";

const ECHO_POLLS: usize = 10;
const ECHO_POLL_MS: u64 = 100;
const GONE_POLLS: usize = 40;
const GONE_POLL_MS: u64 = 250;

/// Proof that step 0 passed for one pane. Only [`admit_exit`] builds one.
#[derive(Debug)]
pub struct ExitAdmitted {
    terminal_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refused {
    /// `i1`, `composer`, `input`, `lock`, `journal`, `lease` or `reread`.
    pub by: String,
    pub reason: String,
}

fn refused(by: &str, reason: impl Into<String>) -> Refused {
    Refused {
        by: by.into(),
        reason: reason.into(),
    }
}

/// Step 0.
pub fn admit_exit(
    terminal_id: &str,
    i1: &Admission,
    composer: &Reading,
) -> Result<ExitAdmitted, Refused> {
    if check_terminal_id(terminal_id).is_err() {
        return Err(refused("input", "not a terminal id"));
    }
    if !i1.admitted {
        return Err(refused("i1", i1.reason.clone()));
    }
    if composer.state != State::Clear {
        return Err(refused(
            "composer",
            format!(
                "the composer reads {} ({}), never Clear: a close would type over it",
                composer.state.as_str(),
                composer.reason
            ),
        ));
    }
    Ok(ExitAdmitted {
        terminal_id: terminal_id.to_string(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// The pane's claude is gone, the shell deleted, the pane not listed.
    Closed { shell_deleted: bool },
    /// Nothing was written to the pane.
    Refused(Refused),
    /// A step failed after the pane was touched; `residue` says whether the
    /// composer may still hold `/exit` (clear it with `residue`).
    Failed {
        step: u8,
        reason: String,
        cr_possibly_sent: bool,
        residue_possible: bool,
    },
}

pub struct ExitRun<'a, D: PaneDoors, L: Lease> {
    pub doors: &'a D,
    pub lease: &'a L,
    pub journal: &'a Journal,
}

fn jerr(e: JournalError) -> Refused {
    refused("journal", e.to_string())
}

impl<D: PaneDoors, L: Lease> ExitRun<'_, D, L> {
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

    /// Run steps 1-5 for an admitted pane.
    pub fn typed_exit(&self, admitted: ExitAdmitted, op_id: &str) -> Outcome {
        let t = admitted.terminal_id.as_str();

        // The per-pane lock spans the journal intent to the release: no
        // other actuator of this host acts on the pane meanwhile.
        let _lock = match PaneLock::acquire(self.journal.dir(), t) {
            Ok(l) => l,
            Err(r) => return Outcome::Refused(refused("lock", r.reason)),
        };
        // Step 1: journal, THEN lease.
        if let Err(e) = self.log("exit.intent", op_id, t, json!({})) {
            return Outcome::Refused(jerr(e));
        }
        let grant = match self.lease.acquire(t, op_id) {
            Ok(g) => g,
            Err(r) => {
                let _ = self.log(
                    "exit.refused",
                    op_id,
                    t,
                    json!({"by": "lease", "reason": r.reason}),
                );
                return Outcome::Refused(refused("lease", r.reason));
            }
        };
        let out = self.steps(&grant, t, op_id);
        self.lease.release(grant);
        out
    }

    fn steps(&self, grant: &Grant, t: &str, op_id: &str) -> Outcome {
        // Step 2: the same-instant re-read, before the first byte.
        let Claude::Running(id) = self.doors.claude(t) else {
            let _ = self.log(
                "exit.refused",
                op_id,
                t,
                json!({"by": "reread", "reason": "claude not running"}),
            );
            return Outcome::Refused(refused(
                "reread",
                "the pane's claude is not provably running",
            ));
        };
        for n in 1..=2 {
            let r = self.doors.read_pane(t);
            if r.reading.state != State::Clear {
                let why = format!("re-read {n}: composer reads {}", r.reading.state.as_str());
                let _ = self.log(
                    "exit.refused",
                    op_id,
                    t,
                    json!({"by": "reread", "reason": why}),
                );
                return Outcome::Refused(refused("reread", why));
            }
        }
        if self.doors.claude(t) != Claude::Running(id.clone()) {
            let _ = self.log(
                "exit.refused",
                op_id,
                t,
                json!({"by": "reread", "reason": "identity changed"}),
            );
            return Outcome::Refused(refused("reread", "the pane's claude changed between reads"));
        }

        // The grant must still cover this pane: one past its `expires_at`
        // (or for another pane) refuses here, before the first byte.
        if let Err(e) = grant.covers(t, self.doors.now_unix()) {
            let why = e.to_string();
            let _ = self.log(
                "exit.refused",
                op_id,
                t,
                json!({"by": "lease", "reason": why}),
            );
            return Outcome::Refused(refused("lease", why));
        }

        // Step 3: type `/exit`, journaled BEFORE the write so a kill during
        // it leaves a record, and WITHOUT the CR.
        if let Err(e) = self.log("exit.typed", op_id, t, json!({"identity": id})) {
            return Outcome::Refused(jerr(e));
        }
        if let Err(e) = self.doors.write(grant, t, EXIT_TEXT) {
            // The write may have landed before the failure surfaced.
            return self.fail(op_id, t, 3, format!("write /exit: {e}"), false, true);
        }
        if !self.echo(t) {
            return self.fail(
                op_id,
                t,
                3,
                "the composer never read exactly `/exit`".into(),
                false,
                true,
            );
        }

        // Step 4: journal the intent to submit FIRST (a blocking disk write
        // must not sit between the last read and the CR), then re-read the
        // echo and the identity, then the CR immediately.
        if let Err(e) = self.log("exit.submitting", op_id, t, json!({})) {
            return self.fail(op_id, t, 4, e.to_string(), false, true);
        }
        if !self.echo(t) || self.doors.claude(t) != Claude::Running(id.clone()) {
            return self.fail(
                op_id,
                t,
                4,
                "the echo or the claude identity changed before the CR".into(),
                false,
                true,
            );
        }
        if let Err(e) = self.doors.write(grant, t, CR) {
            // The door may have delivered before the failure surfaced.
            return self.fail(op_id, t, 4, format!("write CR: {e}"), true, true);
        }

        // Step 5: read-backs, then the residual shell.
        self.read_backs(grant, t, op_id)
    }

    /// Step 3's echo read: up to `ECHO_POLLS` reads until one confirms.
    fn echo(&self, t: &str) -> bool {
        for i in 0..ECHO_POLLS {
            if echo_confirmed(&self.doors.read_pane(t).reading).confirmed {
                return true;
            }
            if i + 1 < ECHO_POLLS {
                self.doors.sleep_ms(ECHO_POLL_MS);
            }
        }
        false
    }

    /// Two same-instant reads that both find the composer `Clear`.
    fn composer_reads_clear_twice(&self, t: &str) -> bool {
        (0..2).all(|_| self.doors.read_pane(t).reading.state == State::Clear)
    }

    fn read_backs(&self, grant: &Grant, t: &str, op_id: &str) -> Outcome {
        let mut gone = false;
        for i in 0..GONE_POLLS {
            match self.doors.claude(t) {
                Claude::Gone => {
                    gone = true;
                    break;
                }
                Claude::Running(_) | Claude::Unknown(_) => {}
            }
            if i + 1 < GONE_POLLS {
                self.doors.sleep_ms(GONE_POLL_MS);
            }
        }
        if !gone {
            // A surviving claude does NOT prove the CR took: `/exit` may still
            // sit in the composer. Only two agreeing `Clear` reads clear the
            // debt; anything else stays owed for `residue` to resolve.
            let residue_possible = !self.composer_reads_clear_twice(t);
            return self.fail(
                op_id,
                t,
                5,
                "the pane's claude is still running or unreadable after the CR".into(),
                true,
                residue_possible,
            );
        }
        let _ = self.log("exit.claude_gone", op_id, t, json!({}));
        let listed = match self.doors.listed(t) {
            Ok(l) => l,
            Err(e) => return self.fail(op_id, t, 5, format!("listing the pane: {e}"), true, false),
        };
        let mut shell_deleted = false;
        if listed {
            if let Err(e) = self.doors.delete(grant, t) {
                return self.fail(
                    op_id,
                    t,
                    5,
                    format!("DELETE the residual shell: {e}"),
                    true,
                    false,
                );
            }
            shell_deleted = true;
        }
        match self.doors.listed(t) {
            Ok(false) => {
                let _ = self.log(
                    "exit.closed",
                    op_id,
                    t,
                    json!({"shell_deleted": shell_deleted}),
                );
                Outcome::Closed { shell_deleted }
            }
            Ok(true) => self.fail(
                op_id,
                t,
                5,
                "the pane is still listed after the delete".into(),
                true,
                false,
            ),
            Err(e) => self.fail(op_id, t, 5, format!("listing the pane: {e}"), true, false),
        }
    }

    fn fail(
        &self,
        op_id: &str,
        t: &str,
        step: u8,
        reason: String,
        cr_possibly_sent: bool,
        residue_possible: bool,
    ) -> Outcome {
        let _ = self.log(
            "exit.failed",
            op_id,
            t,
            json!({"step": step, "reason": reason, "cr_possibly_sent": cr_possibly_sent, "residue_possible": residue_possible}),
        );
        Outcome::Failed {
            step,
            reason,
            cr_possibly_sent,
            residue_possible,
        }
    }
}

/// `Identity` re-exported for the report.
pub type PaneIdentity = Identity;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::act::doors::fake::{Composer, Granting, Held, Pane};
    use crate::act::doors::AbsentDoors;
    use crate::act::journal::tests::tmp;

    const T: &str = "e5ca254f-4f70-41f2-be1a-e4c5184f749a";

    fn i1(admitted: bool) -> Admission {
        Admission {
            admitted,
            reason: "r".into(),
            evidence: None,
        }
    }

    fn journal(tag: &str) -> Journal {
        Journal::at(&tmp(tag), "dev-1").expect("journal")
    }

    fn admit(p: &Pane) -> ExitAdmitted {
        admit_exit(T, &i1(true), &p.read_pane(T).reading).expect("admitted")
    }

    fn kinds(j: &Journal) -> Vec<String> {
        j.read()
            .expect("read")
            .entries
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    #[test]
    fn the_happy_path_types_without_cr_then_cr_then_deletes_the_shell() {
        let p = Pane::new(Composer::Clear);
        let j = journal("happy");
        let run = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        };
        let out = run.typed_exit(admit(&p), "op1");
        assert_eq!(
            out,
            Outcome::Closed {
                shell_deleted: true
            }
        );
        // `/exit` is written alone, and the CR is a separate, later write
        assert_eq!(p.written(), ["/exit", "\r"]);
        assert_eq!(*p.deletes.borrow(), 1);
        assert_eq!(
            kinds(&j),
            [
                "exit.intent",
                "exit.typed",
                "exit.submitting",
                "exit.claude_gone",
                "exit.closed"
            ]
        );
    }

    #[test]
    fn the_intent_is_journaled_before_the_lease_is_asked() {
        // the lease is absent: the intent is on disk, nothing touched the pane
        let p = Pane::new(Composer::Clear);
        let j = journal("absent");
        let run = ExitRun {
            doors: &p,
            lease: &AbsentDoors,
            journal: &j,
        };
        match run.typed_exit(admit(&p), "op1") {
            Outcome::Refused(r) => {
                assert_eq!(r.by, "lease");
                assert!(r.reason.contains("door_absent"), "{}", r.reason);
            }
            o => panic!("{o:?}"),
        }
        assert!(p.written().is_empty(), "no byte reached the pane");
        assert_eq!(kinds(&j), ["exit.intent", "exit.refused"]);
    }

    #[test]
    fn an_expired_or_foreign_grant_refuses_before_any_byte() {
        use crate::act::doors::fake::{Foreign, GrantingUntil};
        // the pane's clock reads 1_000: a grant expiring at 1_000 covers nothing
        let p = Pane::new(Composer::Clear);
        let j = journal("expired");
        let out = ExitRun {
            doors: &p,
            lease: &GrantingUntil(1_000),
            journal: &j,
        }
        .typed_exit(admit(&p), "op1");
        match out {
            Outcome::Refused(r) => {
                assert_eq!(r.by, "lease");
                assert!(r.reason.contains("expired"), "{}", r.reason);
            }
            o => panic!("{o:?}"),
        }
        assert!(p.written().is_empty(), "no byte reached the pane");

        let p = Pane::new(Composer::Clear);
        let j = journal("foreign");
        let out = ExitRun {
            doors: &p,
            lease: &Foreign,
            journal: &j,
        }
        .typed_exit(admit(&p), "op1");
        match out {
            Outcome::Refused(r) => {
                assert_eq!(r.by, "lease");
                assert!(r.reason.contains("some-other-pane"), "{}", r.reason);
            }
            o => panic!("{o:?}"),
        }
        assert!(p.written().is_empty(), "no byte reached the pane");
    }

    #[test]
    fn a_pane_another_actuator_holds_is_refused_before_the_intent() {
        let p = Pane::new(Composer::Clear);
        let j = journal("locked");
        let held = crate::act::pane_lock::PaneLock::acquire(j.dir(), T).expect("first holder");
        let out = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        }
        .typed_exit(admit(&p), "op1");
        match out {
            Outcome::Refused(r) => assert_eq!(r.by, "lock"),
            o => panic!("{o:?}"),
        }
        assert!(p.written().is_empty());
        assert!(kinds(&j).is_empty(), "nothing was journaled");
        drop(held);
    }

    #[test]
    fn a_held_lease_refuses_with_nothing_written() {
        let p = Pane::new(Composer::Clear);
        let j = journal("held");
        let run = ExitRun {
            doors: &p,
            lease: &Held,
            journal: &j,
        };
        assert!(matches!(run.typed_exit(admit(&p), "op"), Outcome::Refused(r) if r.by == "lease"));
        assert!(p.written().is_empty());
    }

    #[test]
    fn step_zero_refuses_a_draft_an_unreadable_composer_and_an_unlisted_build() {
        let draft = Pane::new(Composer::Text("half a thought".into()));
        let r = admit_exit(T, &i1(true), &draft.read_pane(T).reading).expect_err("draft");
        assert_eq!(r.by, "composer");
        let unk = Pane::new(Composer::Unreadable);
        assert_eq!(
            admit_exit(T, &i1(true), &unk.read_pane(T).reading)
                .expect_err("unk")
                .by,
            "composer"
        );
        let clear = Pane::new(Composer::Clear);
        assert_eq!(
            admit_exit(T, &i1(false), &clear.read_pane(T).reading)
                .expect_err("i1")
                .by,
            "i1"
        );
        assert_eq!(
            admit_exit("../x", &i1(true), &clear.read_pane(T).reading)
                .expect_err("id")
                .by,
            "input"
        );
    }

    #[test]
    fn a_draft_that_appears_between_admission_and_the_first_byte_is_never_typed_over() {
        let p = Pane::new(Composer::Clear);
        let admitted = admit(&p);
        *p.composer.borrow_mut() = Composer::Text("the user started typing".into());
        let j = journal("race");
        let run = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        };
        assert!(matches!(run.typed_exit(admitted, "op"), Outcome::Refused(r) if r.by == "reread"));
        assert!(p.written().is_empty());
    }

    #[test]
    fn a_swapped_claude_between_reads_refuses_before_any_byte() {
        let p = Pane::new(Composer::Clear);
        let admitted = admit(&p);
        // reads: admit(1) + re-read(2) + ... the swap fires on the 2nd claude() after reads >= 3
        *p.swap_identity_after_reads.borrow_mut() = Some(3);
        let j = journal("swap");
        let run = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        };
        assert!(matches!(run.typed_exit(admitted, "op"), Outcome::Refused(r) if r.by == "reread"));
        assert!(p.written().is_empty());
    }

    #[test]
    fn an_echo_that_never_confirms_leaves_the_cr_unsent_and_names_the_residue() {
        let p = Pane::new(Composer::Clear);
        let admitted = admit(&p);
        // the pane swallows the text: composer stays Clear after `/exit`
        *p.fail_write.borrow_mut() = None;
        // script: make the write a no-op by marking the composer unreadable afterwards
        let j = journal("noecho");
        // typing lands as an Unreadable composer
        struct Swallow<'a>(&'a Pane);
        impl PaneDoors for Swallow<'_> {
            fn read_pane(&self, t: &str) -> crate::witness::PaneReading {
                self.0.read_pane(t)
            }
            fn write(
                &self,
                g: &crate::act::doors::Grant,
                t: &str,
                b: &[u8],
            ) -> Result<(), crate::runner::DoorError> {
                g.covers(t, self.now_unix())?;
                self.0.writes.borrow_mut().push(b.to_vec());
                Ok(())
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
            fn claude(&self, t: &str) -> Claude {
                self.0.claude(t)
            }
            fn sleep_ms(&self, _: u64) {}
            fn now_unix(&self) -> i64 {
                1
            }
        }
        let s = Swallow(&p);
        let run = ExitRun {
            doors: &s,
            lease: &Granting,
            journal: &j,
        };
        match run.typed_exit(admitted, "op") {
            Outcome::Failed {
                step: 3,
                cr_possibly_sent: false,
                residue_possible: true,
                ..
            } => {}
            o => panic!("{o:?}"),
        }
        assert_eq!(p.written(), ["/exit"], "the CR was never sent");
    }

    #[test]
    fn the_intent_is_on_disk_before_the_lease_is_asked() {
        // a lease that reads the journal from inside `acquire`
        struct Probe<'a>(&'a Journal, std::cell::RefCell<Vec<String>>);
        impl Lease for Probe<'_> {
            fn acquire(
                &self,
                t: &str,
                op: &str,
            ) -> Result<crate::act::doors::Grant, crate::act::doors::Refusal> {
                *self.1.borrow_mut() = self
                    .0
                    .read()
                    .expect("read")
                    .entries
                    .into_iter()
                    .map(|e| e.kind)
                    .collect();
                Ok(crate::act::doors::Grant::new(op, t, i64::MAX))
            }
            fn release(&self, _g: crate::act::doors::Grant) {}
        }
        let p = Pane::new(Composer::Clear);
        let j = journal("order");
        let probe = Probe(&j, Default::default());
        let _ = ExitRun {
            doors: &p,
            lease: &probe,
            journal: &j,
        }
        .typed_exit(admit(&p), "op");
        assert_eq!(
            *probe.1.borrow(),
            ["exit.intent"],
            "the intent was on disk when the lease was asked"
        );
    }

    #[test]
    fn a_failed_cr_write_may_have_been_delivered_and_says_so() {
        let p = Pane::new(Composer::Clear);
        *p.fail_write.borrow_mut() = Some(2);
        let j = journal("crfail");
        let out = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        }
        .typed_exit(admit(&p), "op");
        assert!(
            matches!(
                out,
                Outcome::Failed {
                    step: 4,
                    cr_possibly_sent: true,
                    residue_possible: true,
                    ..
                }
            ),
            "{out:?}"
        );
    }

    #[test]
    fn a_failed_type_write_is_journaled_as_possible_residue() {
        let p = Pane::new(Composer::Clear);
        *p.fail_write.borrow_mut() = Some(1);
        let j = journal("wfail");
        let run = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        };
        let out = run.typed_exit(admit(&p), "op");
        assert!(
            matches!(
                out,
                Outcome::Failed {
                    step: 3,
                    residue_possible: true,
                    cr_possibly_sent: false,
                    ..
                }
            ),
            "{out:?}"
        );
        let k = kinds(&j);
        assert!(
            k.contains(&"exit.typed".to_string()) && k.contains(&"exit.failed".to_string()),
            "{k:?}"
        );
    }

    #[test]
    fn a_claude_that_survives_the_cr_is_a_failure_not_a_close() {
        let p = Pane::new(Composer::Clear);
        *p.cr_exits.borrow_mut() = false;
        let j = journal("stays");
        let run = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        };
        let out = run.typed_exit(admit(&p), "op");
        assert!(
            matches!(
                out,
                Outcome::Failed {
                    step: 5,
                    cr_possibly_sent: true,
                    ..
                }
            ),
            "{out:?}"
        );
        assert_eq!(
            *p.deletes.borrow(),
            0,
            "a live claude's pane is never deleted"
        );
    }

    fn failed_detail_residue_possible(j: &Journal) -> Option<bool> {
        j.read()
            .expect("read")
            .entries
            .into_iter()
            .find(|e| e.kind == "exit.failed")
            .and_then(|e| e.detail.get("residue_possible").and_then(|v| v.as_bool()))
    }

    #[test]
    fn a_cr_that_did_not_take_leaves_the_residue_owed() {
        // the CR is written but claude ignores it: `/exit` still sits in the
        // composer and claude is still running
        let p = Pane::new(Composer::Clear);
        *p.cr_exits.borrow_mut() = false;
        let j = journal("crnottaken");
        let out = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        }
        .typed_exit(admit(&p), "op");
        assert!(
            matches!(
                out,
                Outcome::Failed {
                    step: 5,
                    cr_possibly_sent: true,
                    residue_possible: true,
                    ..
                }
            ),
            "{out:?}"
        );
        assert_eq!(*p.composer.borrow(), Composer::Text("/exit".into()));
        assert_eq!(
            failed_detail_residue_possible(&j),
            Some(true),
            "the journal must not under-report the residue"
        );
    }

    #[test]
    fn a_cr_that_took_while_claude_survived_owes_no_residue() {
        // the CR empties the composer but claude stays: nothing to clear
        let p = Pane::new(Composer::Clear);
        *p.cr_exits.borrow_mut() = false;
        let admitted = admit(&p);
        // reads before the CR: 2 re-reads + the step-3 echo + the step-4 echo
        *p.change_after_reads.borrow_mut() = Some((*p.reads.borrow() + 4, Composer::Clear));
        let j = journal("crtook");
        let out = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        }
        .typed_exit(admitted, "op");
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
        assert_eq!(failed_detail_residue_possible(&j), Some(false));
    }

    #[test]
    fn a_direct_pane_with_no_residual_shell_is_closed_without_a_delete() {
        let p = Pane::new(Composer::Clear);
        *p.shell_left.borrow_mut() = false; // the PTY died with claude
        let j = journal("direct");
        let run = ExitRun {
            doors: &p,
            lease: &Granting,
            journal: &j,
        };
        assert_eq!(
            run.typed_exit(admit(&p), "op"),
            Outcome::Closed {
                shell_deleted: false
            }
        );
        assert_eq!(*p.deletes.borrow(), 0);
    }
}
