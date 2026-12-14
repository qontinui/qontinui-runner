//! The remedies: undoing a close that should not have happened.
//!
//! **Revival** is gated before its journal intent on the running build being
//! on the I1 list and the session being provably not live (absent from
//! `GET /control/sessions/info`'s open records and from every live terminal),
//! then is two doors in order: the finish door's undo
//! (`POST /sessions/{id}/finish {"finished": false}`, so the session is no
//! longer recorded as done) and `POST /control/sessions/resume {ids}`. The
//! resume door carries no prompt, effort or ultracode on the running build
//! (O8-3), so every revival reports `effort` and `ultracode` as `not_applied`
//! and never claims the revived session runs at the profile it had
//! [policy: production-and-cost/spawn-effort-profiles]. The remedy's message
//! to the revived session goes through lane L-c AFTER the resume, as the
//! caller-supplied `deliver` step: it carries its own admission, so a refusal
//! there is reported, never worked around.
//!
//! **Draft rescue.** A close that found a draft in the composer keeps the
//! text: a 0600 snapshot under `<dir>/drafts/`, deleted only past a 14-day
//! retention gate ([`sweep_drafts`]).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::json;

use super::doors::{Lease, PaneDoors};
use super::journal::Journal;
use super::pane_lock::PaneLock;
use crate::adapters::files::{config_dir, read_registry};
use crate::adapters::proc::Proc;
use crate::build_id::{build_match, Allowlist, BuildMatch, Provenance};
use crate::runner::{check_terminal_id, DoorError, ResumeOutcome, ResumeVerdict, Runner};

/// 14 days.
pub const DRAFT_RETENTION_SECS: i64 = 14 * 24 * 3600;
/// A rescued draft over this is refused rather than truncated.
pub const MAX_DRAFT_BYTES: usize = 256 * 1024;

/// Whether a session is live anywhere this runner can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    /// Proved absent from the open records and from every live terminal.
    Absent,
    /// Live: where it was found.
    Live(String),
    /// Not provable either way: why.
    Unknown(String),
}

/// The doors a revival calls.
pub trait SessionDoors {
    /// Whether `session_id` is absent from `GET /control/sessions/info`'s open
    /// records AND from every live terminal's `claude`.
    fn liveness(&self, session_id: &str) -> Liveness;
    /// The build half of I1 for the running build (revival has no pane, so
    /// no cell: the build must be listed, `build_match(..).is_listed()`).
    fn build(&self) -> BuildMatch;
    fn undo_finish(&self, session_id: &str) -> Result<(), DoorError>;
    /// Each id's own verdict, read inside the door's success envelope.
    fn resume(&self, ids: &[String]) -> Result<Vec<ResumeVerdict>, DoorError>;
}

/// The production [`SessionDoors`]: the runner's loopback plus this host's
/// `/proc` and the Claude registry records of the panes' `claude`s.
pub struct HostSessions<'a> {
    pub runner: &'a Runner,
    pub proc: &'a Proc,
    /// The CLI's own `$HOME`, used only when a `claude`'s own is unreadable.
    pub home: Option<&'a str>,
}

impl HostSessions<'_> {
    /// The Claude session id the pane rooted at `root_pid` runs: `Ok(None)`
    /// when the pane runs no `claude`, `Err` when that is not provable.
    fn pane_session(&self, root_pid: u32) -> Result<Option<String>, String> {
        let p = match self.proc.pane_claude(root_pid) {
            Ok(p) => p,
            // A terminal the runner reports live whose pid this host cannot
            // see is a contradiction, not proof of absence: `not_running`
            // stays an error, so `liveness` reads it as Unknown.
            Err(e) if e.contains(":0_claude_in_pane") => return Ok(None),
            Err(e) => return Err(e),
        };
        let start = self
            .proc
            .stat(p.claude_pid)
            .map(|s| s.start_ticks)
            .ok_or("the claude start time is unreadable")?;
        let proc_home = self.proc.env_var(p.claude_pid, "HOME");
        let cfg = config_dir(
            self.proc.env_var(p.claude_pid, "CLAUDE_CONFIG_DIR"),
            proc_home.as_deref().or(self.home),
        )
        .ok_or("the claude config dir is unknown")?;
        let reg = read_registry(&cfg, p.claude_pid, Some(start))
            .ok_or("the claude registry record is unreadable")?;
        reg.session_id
            .map(Some)
            .ok_or_else(|| "the claude registry record names no session (or is stale)".into())
    }
}

impl SessionDoors for HostSessions<'_> {
    fn liveness(&self, session_id: &str) -> Liveness {
        match self.runner.open_sessions() {
            Err(e) => return Liveness::Unknown(format!("sessions/info: {e}")),
            Ok(open) => {
                if let Some(o) = open.iter().find(|o| o.claude_session_id == session_id) {
                    return Liveness::Live(format!("open record on terminal {}", o.terminal_id));
                }
            }
        }
        let rows = match self.runner.terminals() {
            Ok(r) => r,
            Err(e) => return Liveness::Unknown(format!("terminals: {e}")),
        };
        for row in rows.iter().filter(|r| r.is_alive) {
            let Some(pid) = row.pid else {
                return Liveness::Unknown(format!("live terminal {} has no pid", row.id));
            };
            match self.pane_session(pid) {
                Ok(Some(s)) if s == session_id => {
                    return Liveness::Live(format!("running in live terminal {}", row.id))
                }
                Ok(_) => {}
                Err(e) => return Liveness::Unknown(format!("live terminal {}: {e}", row.id)),
            }
        }
        Liveness::Absent
    }

    fn build(&self) -> BuildMatch {
        let prov = self
            .runner
            .health()
            .ok()
            .and_then(|h| Provenance::from_health(&h));
        build_match(prov.as_ref(), &Allowlist::compiled())
    }

    fn undo_finish(&self, session_id: &str) -> Result<(), DoorError> {
        self.runner.set_finished(session_id, false)
    }

    fn resume(&self, ids: &[String]) -> Result<Vec<ResumeVerdict>, DoorError> {
        self.runner.resume_sessions(ids)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Revival {
    pub session_id: String,
    pub finish_undone: bool,
    /// True only when the resume door's verdict for this id reads `resumed`.
    pub resumed: bool,
    /// The resume door's own verdict for this id, when it gave one.
    pub resume_verdict: Option<String>,
    /// The running build's resume door carries neither (O8-3).
    pub effort: &'static str,
    pub ultracode: &'static str,
    /// `delivered`, `refused: <why>` or `not_attempted`.
    pub message: String,
    pub failure: Option<String>,
}

fn base(session_id: &str) -> Revival {
    Revival {
        session_id: session_id.to_string(),
        finish_undone: false,
        resumed: false,
        resume_verdict: None,
        effort: "not_applied",
        ultracode: "not_applied",
        message: "not_attempted".into(),
        failure: None,
    }
}

/// Revive one session. Before anything is journaled the running build must
/// be on the I1 list and the session provably not live (absent from the open
/// records and from every live terminal), both read under the per-id lock (a
/// revival has no pane, so its lock is named by the session id); then the intent
/// journaled, the lease taken, the finish undone, the session resumed, and
/// the message handed to `deliver` (lane L-c, its own admission). The resume
/// is attempted only after the undo is confirmed by the door, and counts only
/// when the door's verdict for this id reads `resumed`; a failed step stops
/// the remedy and reports exactly what was done.
pub fn revive<S: SessionDoors, D: PaneDoors, L: Lease>(
    doors: &S,
    panes: &D,
    lease: &L,
    journal: &Journal,
    session_id: &str,
    op_id: &str,
    deliver: impl FnOnce() -> Result<(), String>,
) -> Revival {
    let mut r = base(session_id);
    if check_terminal_id(session_id).is_err() {
        r.failure = Some("refused: not a session id".into());
        return r;
    }
    // The lock is taken BEFORE the build and liveness readings, so a
    // revival never acts on a reading taken while another held the id.
    let _lock = match PaneLock::acquire(journal.dir(), session_id) {
        Ok(l) => l,
        Err(e) => {
            r.failure = Some(format!("refused: lock: {}", e.reason));
            return r;
        }
    };
    let build = doors.build();
    if !build.is_listed() {
        r.failure = Some(format!(
            "refused: i1: the running build is not listed ({build:?})"
        ));
        return r;
    }
    match doors.liveness(session_id) {
        Liveness::Absent => {}
        Liveness::Live(at) => {
            r.failure = Some(format!("refused: live: the session is {at}"));
            return r;
        }
        Liveness::Unknown(why) => {
            r.failure = Some(format!("refused: liveness unknown: {why}"));
            return r;
        }
    }
    let log = |kind: &str, detail: serde_json::Value| {
        journal.append(
            panes.now_unix(),
            kind,
            op_id,
            None,
            Some(session_id),
            detail,
        )
    };
    if let Err(e) = log("revive.intent", json!({})) {
        r.failure = Some(format!("refused: journal: {e}"));
        return r;
    }
    let grant = match lease.acquire(session_id, op_id) {
        Ok(g) => g,
        Err(refusal) => {
            let _ = log(
                "revive.refused",
                json!({"by": "lease", "reason": refusal.reason}),
            );
            r.failure = Some(format!("refused: lease: {}", refusal.reason));
            return r;
        }
    };
    if let Err(e) = grant.covers(session_id, panes.now_unix()) {
        let _ = log(
            "revive.refused",
            json!({"by": "lease", "reason": e.to_string()}),
        );
        r.failure = Some(format!("refused: lease: {e}"));
        lease.release(grant);
        return r;
    }
    match doors.undo_finish(session_id) {
        Ok(()) => r.finish_undone = true,
        Err(e) => {
            let _ = log(
                "revive.failed",
                json!({"step": "undo_finish", "reason": e.to_string()}),
            );
            r.failure = Some(format!("undo finish: {e}"));
            lease.release(grant);
            return r;
        }
    }
    if let Err(e) = grant.covers(session_id, panes.now_unix()) {
        let _ = log(
            "revive.failed",
            json!({"step": "resume", "reason": e.to_string()}),
        );
        r.failure = Some(format!("resume: refused: lease: {e}"));
        lease.release(grant);
        return r;
    }
    let verdict = doors
        .resume(&[session_id.to_string()])
        .map_err(|e| e.to_string())
        .and_then(|rows| {
            rows.into_iter()
                .find(|v| v.id == session_id)
                .ok_or_else(|| "the door returned no verdict for this id".to_string())
        });
    match verdict {
        Ok(v) if v.outcome == ResumeOutcome::Resumed => {
            r.resumed = true;
            r.resume_verdict = Some(v.verdict);
        }
        Ok(v) => {
            let _ = log(
                "revive.failed",
                json!({"step": "resume", "verdict": v.verdict}),
            );
            r.failure = Some(format!("resume: {}", v.verdict));
            r.resume_verdict = Some(v.verdict);
            lease.release(grant);
            return r;
        }
        Err(e) => {
            let _ = log("revive.failed", json!({"step": "resume", "reason": e}));
            r.failure = Some(format!("resume: {e}"));
            lease.release(grant);
            return r;
        }
    }
    let _ = log(
        "revive.resumed",
        json!({"effort": r.effort, "ultracode": r.ultracode}),
    );
    r.message = match deliver() {
        Ok(()) => "delivered".into(),
        Err(why) => format!("refused: {why}"),
    };
    let _ = log("revive.message", json!({"message": r.message}));
    lease.release(grant);
    r
}

/// Where rescued drafts live.
pub fn drafts_dir(lifecycle_dir: &Path) -> PathBuf {
    lifecycle_dir.join("drafts")
}

/// Snapshot a draft owner-only. The file name is built from checked parts
/// only (`draft-<session>-<unix>.txt`); an existing file is never overwritten.
pub fn rescue_draft(
    lifecycle_dir: &Path,
    session_id: &str,
    text: &str,
    now_unix: i64,
) -> Result<PathBuf, String> {
    if check_terminal_id(session_id).is_err() {
        return Err("not a session id".into());
    }
    if text.len() > MAX_DRAFT_BYTES {
        return Err(format!(
            "draft over {MAX_DRAFT_BYTES} bytes: refused, never truncated"
        ));
    }
    let dir = drafts_dir(lifecycle_dir);
    // Same link/owner/mode judgement as the journal dir: a planted
    // `drafts` link would otherwise carry the user's composer text away.
    super::journal::create_private_dir(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("draft-{session_id}-{now_unix}.txt"));
    let mut o = fs::OpenOptions::new();
    // create_new: fails on an existing file or a planted link
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(&path).map_err(|e| e.to_string())?;
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    Ok(path)
}

/// Delete rescued drafts strictly older than the retention. Only regular files
/// named `draft-*.txt` are considered (never a link, never anything else), and
/// a file whose age cannot be read is kept.
pub fn sweep_drafts(lifecycle_dir: &Path, now_unix: i64) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let Ok(rd) = fs::read_dir(drafts_dir(lifecycle_dir)) else {
        return removed;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if !(name.starts_with("draft-") && name.ends_with(".txt")) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Some(age) = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .map(|m| now_unix - m)
        else {
            continue;
        };
        if age > DRAFT_RETENTION_SECS && fs::remove_file(e.path()).is_ok() {
            removed.push(e.path());
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::act::doors::fake::{Composer, Granting, Held, Pane};
    use crate::act::doors::AbsentDoors;
    use crate::act::journal::tests::tmp;

    struct Doors {
        calls: RefCell<Vec<String>>,
        fail_undo: bool,
        fail_resume: bool,
        liveness: Liveness,
        listed: bool,
        /// The resume door's outcome for the asked id.
        outcome: ResumeOutcome,
    }
    impl Default for Doors {
        fn default() -> Doors {
            Doors {
                calls: RefCell::new(Vec::new()),
                fail_undo: false,
                fail_resume: false,
                liveness: Liveness::Absent,
                listed: true,
                outcome: ResumeOutcome::Resumed,
            }
        }
    }
    impl SessionDoors for Doors {
        fn liveness(&self, _id: &str) -> Liveness {
            self.liveness.clone()
        }
        fn build(&self) -> BuildMatch {
            if self.listed {
                BuildMatch::Listed {
                    git_sha12: "0123456789ab".into(),
                    tree_hash: "t".into(),
                }
            } else {
                BuildMatch::NotListed {
                    git_sha12: "0123456789ab".into(),
                    tree_hash: "t".into(),
                }
            }
        }
        fn undo_finish(&self, id: &str) -> Result<(), DoorError> {
            self.calls.borrow_mut().push(format!("undo:{id}"));
            if self.fail_undo {
                Err(DoorError::Status(500))
            } else {
                Ok(())
            }
        }
        fn resume(&self, ids: &[String]) -> Result<Vec<ResumeVerdict>, DoorError> {
            self.calls
                .borrow_mut()
                .push(format!("resume:{}", ids.join(",")));
            if self.fail_resume {
                return Err(DoorError::Status(500));
            }
            Ok(ids
                .iter()
                .map(|id| ResumeVerdict {
                    id: id.clone(),
                    outcome: self.outcome,
                    verdict: match self.outcome {
                        ResumeOutcome::Resumed => "resumed".into(),
                        ResumeOutcome::Failed => "failed(no claude process)".into(),
                        ResumeOutcome::Skipped => "skipped(already open)".into(),
                    },
                })
                .collect())
        }
    }

    const S: &str = "0c1d2e3f-0000-4000-8000-000000000001";

    fn j(tag: &str) -> Journal {
        Journal::at(&tmp(tag), "dev-1").expect("journal")
    }

    #[test]
    fn revival_undoes_the_finish_then_resumes_then_messages_and_says_what_it_did_not_apply() {
        let d = Doors::default();
        let p = Pane::new(Composer::Clear);
        let sent = RefCell::new(false);
        let r = revive(&d, &p, &Granting, &j("rv"), S, "op", || {
            *sent.borrow_mut() = true;
            Ok(())
        });
        assert_eq!(
            *d.calls.borrow(),
            [format!("undo:{S}"), format!("resume:{S}")]
        );
        assert!(r.finish_undone && r.resumed && r.failure.is_none());
        assert_eq!((r.effort, r.ultracode), ("not_applied", "not_applied"));
        assert_eq!(r.message, "delivered");
        assert!(*sent.borrow());
    }

    #[test]
    fn a_failed_undo_never_resumes_and_a_failed_resume_never_messages() {
        let p = Pane::new(Composer::Clear);
        let d = Doors {
            fail_undo: true,
            ..Doors::default()
        };
        let r = revive(&d, &p, &Granting, &j("rv2"), S, "op", || {
            panic!("no message")
        });
        assert!(!r.resumed && r.failure.is_some());
        assert_eq!(d.calls.borrow().len(), 1, "no resume after a failed undo");

        let d = Doors {
            fail_resume: true,
            ..Doors::default()
        };
        let r = revive(&d, &p, &Granting, &j("rv3"), S, "op", || {
            panic!("no message")
        });
        assert!(r.finish_undone && !r.resumed && r.failure.is_some());
        assert_eq!(r.message, "not_attempted");
    }

    #[test]
    fn a_skipped_or_failed_resume_is_the_remedys_failure_carrying_the_doors_verdict() {
        let p = Pane::new(Composer::Clear);
        for (outcome, want) in [
            (ResumeOutcome::Skipped, "skipped(already open)"),
            (ResumeOutcome::Failed, "failed(no claude process)"),
        ] {
            let d = Doors {
                outcome,
                ..Doors::default()
            };
            let r = revive(&d, &p, &Granting, &j("rv7"), S, "op", || {
                panic!("no message after a resume that did not resume")
            });
            assert!(r.finish_undone && !r.resumed, "{r:?}");
            assert_eq!(r.resume_verdict.as_deref(), Some(want));
            assert_eq!(
                r.failure.as_deref(),
                Some(format!("resume: {want}").as_str())
            );
            assert_eq!(r.message, "not_attempted");
        }
    }

    #[test]
    fn a_live_or_unprovable_session_is_refused_before_the_intent_and_before_undo_finish() {
        let p = Pane::new(Composer::Clear);
        for live in [
            Liveness::Live("open record on terminal t1".into()),
            Liveness::Live("running in live terminal t2".into()),
            Liveness::Unknown("sessions/info: http 500".into()),
        ] {
            let d = Doors {
                liveness: live.clone(),
                ..Doors::default()
            };
            let jj = j("rv8");
            let r = revive(&d, &p, &Granting, &jj, S, "op", || panic!("no"));
            assert!(
                r.failure
                    .as_deref()
                    .is_some_and(|f| f.starts_with("refused:")),
                "{live:?}: {r:?}"
            );
            assert!(d.calls.borrow().is_empty(), "undo_finish was never called");
            assert!(jj.read().expect("read").entries.is_empty(), "no intent");
        }
    }

    #[test]
    fn an_unlisted_build_refuses_a_revival_before_the_intent() {
        let p = Pane::new(Composer::Clear);
        let d = Doors {
            listed: false,
            ..Doors::default()
        };
        let jj = j("rv9");
        let r = revive(&d, &p, &Granting, &jj, S, "op", || panic!("no"));
        assert!(
            r.failure
                .as_deref()
                .is_some_and(|f| f.starts_with("refused: i1")),
            "{r:?}"
        );
        assert!(d.calls.borrow().is_empty());
        assert!(jj.read().expect("read").entries.is_empty());
    }

    #[test]
    fn a_second_revival_of_the_same_session_is_refused_while_the_first_holds_the_lock() {
        let p = Pane::new(Composer::Clear);
        let d = Doors::default();
        let jj = j("rv10");
        let held = PaneLock::acquire(jj.dir(), S).expect("first");
        let r = revive(&d, &p, &Granting, &jj, S, "op", || panic!("no"));
        assert!(
            r.failure
                .as_deref()
                .is_some_and(|f| f.starts_with("refused: lock")),
            "{r:?}"
        );
        assert!(d.calls.borrow().is_empty());
        drop(held);
    }

    #[test]
    fn an_expired_or_foreign_grant_drives_neither_undo_finish_nor_resume() {
        use crate::act::doors::fake::{Foreign, GrantingUntil};
        let p = Pane::new(Composer::Clear); // now = 1_000
        for (tag, expired) in [("rv11", true), ("rv12", false)] {
            let d = Doors::default();
            let jj = j(tag);
            let r = if expired {
                revive(&d, &p, &GrantingUntil(1_000), &jj, S, "op", || panic!("no"))
            } else {
                revive(&d, &p, &Foreign, &jj, S, "op", || panic!("no"))
            };
            assert!(
                r.failure
                    .as_deref()
                    .is_some_and(|f| f.starts_with("refused: lease")),
                "{r:?}"
            );
            assert!(!r.finish_undone);
            assert!(d.calls.borrow().is_empty(), "no state-changing door");
        }
    }

    /// The grant is judged again right before the resume: one that lapsed
    /// while the finish was being undone drives no resume.
    #[test]
    fn a_grant_that_lapses_after_the_undo_drives_no_resume() {
        use crate::act::doors::fake::GrantingUntil;
        struct Ticks<'a> {
            inner: Doors,
            pane: &'a Pane,
        }
        impl SessionDoors for Ticks<'_> {
            fn liveness(&self, id: &str) -> Liveness {
                self.inner.liveness(id)
            }
            fn build(&self) -> BuildMatch {
                self.inner.build()
            }
            fn undo_finish(&self, id: &str) -> Result<(), DoorError> {
                *self.pane.now.borrow_mut() = 2_000;
                self.inner.undo_finish(id)
            }
            fn resume(&self, ids: &[String]) -> Result<Vec<ResumeVerdict>, DoorError> {
                self.inner.resume(ids)
            }
        }
        let p = Pane::new(Composer::Clear); // now = 1_000
        let d = Ticks {
            inner: Doors::default(),
            pane: &p,
        };
        let r = revive(&d, &p, &GrantingUntil(1_500), &j("rv14"), S, "op", || {
            panic!("no")
        });
        assert!(r.finish_undone);
        assert!(!r.resumed);
        assert!(
            r.failure
                .as_deref()
                .is_some_and(|f| f.starts_with("resume: refused: lease")),
            "{r:?}"
        );
        assert_eq!(*d.inner.calls.borrow(), [format!("undo:{S}")]);
    }

    /// A terminal the runner calls live whose pid this host cannot see is
    /// UNKNOWN, never "runs no claude".
    #[test]
    fn an_invisible_pane_pid_is_unknown_not_no_claude() {
        let root = crate::adapters::proc::fake::tmp("invisible");
        let runner = Runner::new(1);
        let proc = Proc::at(root);
        let hs = HostSessions {
            runner: &runner,
            proc: &proc,
            home: None,
        };
        assert!(
            hs.pane_session(4242).is_err(),
            "{:?}",
            hs.pane_session(4242)
        );
    }

    /// Liveness is read under the lock: a holder that resumed the session
    /// and let go leaves a revival that reads `Live`, never a stale `Absent`.
    #[test]
    fn liveness_is_read_only_after_the_lock_is_taken() {
        struct Flips<'a> {
            inner: Doors,
            dir: &'a Path,
        }
        impl SessionDoors for Flips<'_> {
            fn liveness(&self, id: &str) -> Liveness {
                // A peer holding the lock now would make this acquire fail:
                // the lock is ours while liveness is read.
                assert!(PaneLock::acquire(self.dir, id).is_err(), "lock held");
                self.inner.liveness(id)
            }
            fn build(&self) -> BuildMatch {
                self.inner.build()
            }
            fn undo_finish(&self, id: &str) -> Result<(), DoorError> {
                self.inner.undo_finish(id)
            }
            fn resume(&self, ids: &[String]) -> Result<Vec<ResumeVerdict>, DoorError> {
                self.inner.resume(ids)
            }
        }
        let p = Pane::new(Composer::Clear);
        let jj = j("rv13");
        let d = Flips {
            inner: Doors {
                liveness: Liveness::Live("resumed by the previous holder".into()),
                ..Doors::default()
            },
            dir: jj.dir(),
        };
        let r = revive(&d, &p, &Granting, &jj, S, "op", || panic!("no"));
        assert!(
            r.failure
                .as_deref()
                .is_some_and(|f| f.starts_with("refused: live")),
            "{r:?}"
        );
        assert!(d.inner.calls.borrow().is_empty());
    }

    #[test]
    fn a_refused_message_is_reported_never_worked_around() {
        let p = Pane::new(Composer::Clear);
        let r = revive(&Doors::default(), &p, &Granting, &j("rv4"), S, "op", || {
            Err("conjunct:composer: a draft".into())
        });
        assert!(r.resumed);
        assert!(r.message.starts_with("refused: conjunct:composer"));
    }

    #[test]
    fn the_lease_gates_the_whole_remedy_after_the_intent_is_journaled() {
        let p = Pane::new(Composer::Clear);
        for held in [true, false] {
            let d = Doors::default();
            let jj = j("rv5");
            let r = if held {
                revive(&d, &p, &Held, &jj, S, "op", || panic!("no"))
            } else {
                revive(&d, &p, &AbsentDoors, &jj, S, "op", || panic!("no"))
            };
            assert!(
                r.failure
                    .as_deref()
                    .is_some_and(|f| f.starts_with("refused: lease")),
                "{r:?}"
            );
            assert!(d.calls.borrow().is_empty(), "no door was called");
            let kinds: Vec<String> = jj
                .read()
                .expect("read")
                .entries
                .into_iter()
                .map(|e| e.kind)
                .collect();
            assert_eq!(kinds, ["revive.intent", "revive.refused"]);
        }
    }

    #[test]
    fn a_session_id_cannot_change_a_path() {
        let p = Pane::new(Composer::Clear);
        let r = revive(
            &Doors::default(),
            &p,
            &Granting,
            &j("rv6"),
            "../x",
            "op",
            || Ok(()),
        );
        assert!(r.failure.is_some() && !r.resumed);
        assert!(rescue_draft(&tmp("dr0"), "../x", "t", 1).is_err());
    }

    #[test]
    fn a_rescued_draft_is_owner_only_never_overwritten_and_never_truncated() {
        let d = tmp("dr1");
        let p = rescue_draft(&d, S, "my half-written thought", 1_000).expect("rescue");
        assert_eq!(
            fs::read_to_string(&p).expect("read"),
            "my half-written thought"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&p).expect("m").permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(drafts_dir(&d))
                    .expect("m")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        assert!(
            rescue_draft(&d, S, "other", 1_000).is_err(),
            "same name is never overwritten"
        );
        assert!(rescue_draft(&d, S, &"x".repeat(MAX_DRAFT_BYTES + 1), 2_000).is_err());
    }

    #[test]
    fn the_sweep_deletes_only_past_fourteen_days_and_only_our_files() {
        let d = tmp("dr2");
        let p = rescue_draft(&d, S, "t", 1).expect("rescue");
        let mtime = fs::metadata(&p)
            .expect("m")
            .modified()
            .expect("mtime")
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_secs() as i64;
        // an unrelated file and a directory in the drafts dir
        fs::write(drafts_dir(&d).join("notes.txt"), "keep").expect("w");
        fs::create_dir(drafts_dir(&d).join("draft-dir.txt")).expect("dir");
        // exactly at the retention: kept (strictly older only)
        assert!(sweep_drafts(&d, mtime + DRAFT_RETENTION_SECS).is_empty());
        assert!(p.exists());
        // a second past it: removed
        assert_eq!(
            sweep_drafts(&d, mtime + DRAFT_RETENTION_SECS + 1),
            vec![p.clone()]
        );
        assert!(!p.exists());
        assert!(drafts_dir(&d).join("notes.txt").exists());
        assert!(drafts_dir(&d).join("draft-dir.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_sweep_never_follows_a_link() {
        use std::os::unix::fs::symlink;
        let d = tmp("dr3");
        fs::create_dir_all(drafts_dir(&d)).expect("dir");
        let victim = d.join("victim.txt");
        fs::write(&victim, "keep").expect("w");
        symlink(&victim, drafts_dir(&d).join("draft-x-1.txt")).expect("link");
        assert!(sweep_drafts(&d, i64::MAX / 2).is_empty());
        assert!(victim.exists());
    }
}
