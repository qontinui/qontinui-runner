//! Per-pane exclusion: an exclusive lock on
//! `<lifecycle-dir>/locks/<terminal_id>.lock`, held from an actuator's journal
//! intent to its release.
//!
//! **Why local.** Coord's session lease is a non-exclusive message withhold (a
//! holder on the same device renews it), so it cannot keep two actuators of
//! this host off one pane. This lock can: a typed exit and a residue clear of
//! the same pane never overlap (both lock the terminal id), two revivals of
//! the same session never overlap (a revival has no pane, so it locks the
//! session id and excludes only other revivals), and a second acquirer is REFUSED at
//! once rather than queued (an actuator that waits on a pane would act on a
//! reading taken before the wait).
//!
//! The lock file is created owner-only (0600, in a 0700 directory) and opened
//! through the same hardened open as the journal ([`open_regular`]), so a
//! planted symlink or FIFO is refused. The lock is the OS's own advisory file
//! lock (`flock` on unix, `LockFileEx` on Windows, via `File::try_lock`), so a
//! host that dies holding it releases it with its process. The file itself is
//! never deleted: deleting a lock file another process may be about to open
//! would let two holders lock two different inodes.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::journal::create_private_dir;
use crate::adapters::files::open_regular;
use crate::runner::check_terminal_id;

/// Why the lock was not taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LockRefused {
    pub reason: String,
}

/// A held per-pane lock; dropping it releases it.
#[derive(Debug)]
pub struct PaneLock {
    file: File,
    path: PathBuf,
}

impl PaneLock {
    /// `<lifecycle_dir>/locks/<id>.lock`, taken exclusively without waiting.
    /// `id` is a terminal id (or, for a revival, which has no pane, the
    /// session id it revives); either is checked before it names a path.
    pub fn acquire(lifecycle_dir: &Path, id: &str) -> Result<PaneLock, LockRefused> {
        let refuse = |reason: String| LockRefused { reason };
        check_terminal_id(id).map_err(|e| refuse(e.to_string()))?;
        let dir = lifecycle_dir.join("locks");
        create_private_dir(&dir).map_err(|e| refuse(format!("lock dir: {e}")))?;
        let path = dir.join(format!("{id}.lock"));
        let mut o = OpenOptions::new();
        o.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let file = open_regular(&path, &mut o).map_err(|e| refuse(format!("lock file: {e}")))?;
        match file.try_lock() {
            Ok(()) => Ok(PaneLock { file, path }),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(refuse(format!("another actuator holds the lock on {id}")))
            }
            Err(std::fs::TryLockError::Error(e)) => Err(refuse(format!("lock: {e}"))),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PaneLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::act::journal::tests::tmp;

    const T: &str = "e5ca254f-4f70-41f2-be1a-e4c5184f749a";

    #[test]
    fn a_second_acquirer_on_the_same_pane_is_refused_while_the_first_holds() {
        let d = tmp("lock1");
        let first = PaneLock::acquire(&d, T).expect("first");
        let second = PaneLock::acquire(&d, T).expect_err("second is refused");
        assert!(second.reason.contains("holds the lock"), "{second:?}");
        // another pane is not excluded
        let other = PaneLock::acquire(&d, "other-pane").expect("other pane");
        drop(other);
        drop(first);
        PaneLock::acquire(&d, T).expect("free again after release");
    }

    #[test]
    fn a_lock_id_cannot_change_a_path() {
        let d = tmp("lock2");
        for bad in ["", "../x", "a/b", "a b"] {
            assert!(PaneLock::acquire(&d, bad).is_err(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_file_is_owner_only_and_a_planted_link_is_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let d = tmp("lock3");
        let l = PaneLock::acquire(&d, T).expect("lock");
        let mode = std::fs::metadata(l.path()).expect("m").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = std::fs::metadata(d.join("locks"))
            .expect("m")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dmode, 0o700);
        let victim = d.join("victim");
        std::fs::write(&victim, "").expect("w");
        symlink(&victim, d.join("locks/planted.lock")).expect("link");
        let r = PaneLock::acquire(&d, "planted").expect_err("a link is refused");
        assert!(r.reason.contains("symlink"), "{r:?}");
    }
}
