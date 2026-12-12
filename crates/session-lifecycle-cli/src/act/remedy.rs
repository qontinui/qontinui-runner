//! The remedies: undoing a close that should not have happened.
//!
//! **Revival** is two doors in order: the finish door's undo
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
use crate::runner::{check_terminal_id, DoorError, Runner};

/// 14 days.
pub const DRAFT_RETENTION_SECS: i64 = 14 * 24 * 3600;
/// A rescued draft over this is refused rather than truncated.
pub const MAX_DRAFT_BYTES: usize = 256 * 1024;

/// The doors a revival calls.
pub trait SessionDoors {
    fn undo_finish(&self, session_id: &str) -> Result<(), DoorError>;
    fn resume(&self, ids: &[String]) -> Result<(), DoorError>;
}

impl SessionDoors for Runner {
    fn undo_finish(&self, session_id: &str) -> Result<(), DoorError> {
        self.set_finished(session_id, false)
    }
    fn resume(&self, ids: &[String]) -> Result<(), DoorError> {
        self.resume_sessions(ids)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Revival {
    pub session_id: String,
    pub finish_undone: bool,
    pub resumed: bool,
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
        effort: "not_applied",
        ultracode: "not_applied",
        message: "not_attempted".into(),
        failure: None,
    }
}

/// Revive one session: journal the intent, take the lease, undo the finish,
/// resume, then hand the message to `deliver` (lane L-c, its own admission).
/// The resume is attempted only after the undo is confirmed by the door; a
/// failed step stops the remedy and reports exactly what was done.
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
    match doors.resume(&[session_id.to_string()]) {
        Ok(()) => r.resumed = true,
        Err(e) => {
            let _ = log(
                "revive.failed",
                json!({"step": "resume", "reason": e.to_string()}),
            );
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
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(&dir).map_err(|e| e.to_string())?;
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

    #[derive(Default)]
    struct Doors {
        calls: RefCell<Vec<String>>,
        fail_undo: bool,
        fail_resume: bool,
    }
    impl SessionDoors for Doors {
        fn undo_finish(&self, id: &str) -> Result<(), DoorError> {
            self.calls.borrow_mut().push(format!("undo:{id}"));
            if self.fail_undo {
                Err(DoorError::Status(500))
            } else {
                Ok(())
            }
        }
        fn resume(&self, ids: &[String]) -> Result<(), DoorError> {
            self.calls
                .borrow_mut()
                .push(format!("resume:{}", ids.join(",")));
            if self.fail_resume {
                Err(DoorError::Status(500))
            } else {
                Ok(())
            }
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
