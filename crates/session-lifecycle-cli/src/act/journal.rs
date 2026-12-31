//! The append-only journal `~/.qontinui/lifecycle/journal-<device>.jsonl`.
//!
//! Every actuator writes its INTENT here, fsynced, before it asks for a lease
//! or touches a pane (journal-then-lease), and every step after it. The
//! journal is what lets a relaunched host tell the residue of its own
//! interrupted typed exit (T43) from a user's draft.
//!
//! Hardening carried from the PR 2 review (flock, shell metacharacters,
//! TOCTOU):
//!
//! - one exclusive advisory lock (`File::lock`) spans the sequence read, the
//!   write and the fsync, so two hosts never interleave or reuse a `seq`;
//! - the file and its directory are created owner-only (0600 / 0700);
//! - the file is opened through [`open_regular`]: `O_NOFOLLOW | O_NONBLOCK`
//!   on unix with the HANDLE judged (`fstat`) and its device and inode
//!   re-checked against the path, so a symlink or FIFO planted or swapped in
//!   is refused and never blocks the open; elsewhere a symlink or reparse
//!   point is refused by name;
//! - `<device>` is an allow-list of `[A-Za-z0-9._-]` (no leading dot, no
//!   separator, no shell or path metacharacter), never sanitised-and-used;
//! - a torn final line (a crash mid-append) is cut off by the next append and
//!   reported on read; a corrupt line anywhere
//!   else makes the whole read an error (UNKNOWN), never a shorter history.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapters::files::{open_regular, OpenRefused};

/// A journal line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Strictly increasing within one journal, assigned under the lock.
    pub seq: u64,
    pub at_unix: i64,
    /// What happened, e.g. `exit.intent`, `exit.typed`, `residue.cleared`.
    pub kind: String,
    /// One typed exit or remedy: every entry of it carries the same id.
    pub op_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub detail: Value,
}

#[derive(Debug)]
pub enum JournalError {
    Io(String),
    /// A line other than a torn tail did not parse: the history is unknown.
    Corrupt {
        line: usize,
        why: String,
    },
    /// The path is not a regular file we may use.
    Unsafe(String),
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JournalError::Io(e) => write!(f, "journal io: {e}"),
            JournalError::Corrupt { line, why } => {
                write!(f, "journal corrupt at line {line}: {why}")
            }
            JournalError::Unsafe(e) => write!(f, "path refused: {e}"),
        }
    }
}

impl From<io::Error> for JournalError {
    fn from(e: io::Error) -> Self {
        JournalError::Io(e.to_string())
    }
}

/// What a read found.
#[derive(Debug, Clone, PartialEq)]
pub struct History {
    pub entries: Vec<Entry>,
    /// The final line was unterminated or unparseable (a crashed append). It
    /// is not an entry; the next append repairs it.
    pub torn_tail: bool,
}

/// How [`Journal::open`] opens the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    /// Read-only: no directory or file is created, no write access asked.
    Read,
    /// Read+write, creating the directory and the file as needed.
    Append,
}

#[derive(Debug, Clone)]
pub struct Journal {
    path: PathBuf,
    lock_wait: LockWait,
}

/// How a journal waits for its lock: how long a waiter gives a holder that
/// makes NO progress (the journal's size does not change), and the longest
/// pause between two `try_lock` polls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LockWait {
    pub(crate) stall: std::time::Duration,
    pub(crate) max_poll: std::time::Duration,
}

impl Default for LockWait {
    fn default() -> Self {
        LockWait {
            stall: LOCK_STALL,
            max_poll: std::time::Duration::from_millis(20),
        }
    }
}

/// `<device>` allow-list: 1..=64 of `[A-Za-z0-9._-]`, no leading `.` or `-`.
pub fn check_device(device: &str) -> Result<(), JournalError> {
    let ok = !device.is_empty()
        && device.len() <= 64
        && !device.starts_with('.')
        && !device.starts_with('-')
        && device
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(JournalError::Unsafe(format!(
            "not a device name: {device:?}"
        )))
    }
}

impl Journal {
    /// `<dir>/journal-<device>.jsonl`.
    pub fn at(dir: &Path, device: &str) -> Result<Journal, JournalError> {
        check_device(device)?;
        Ok(Journal {
            path: dir.join(format!("journal-{device}.jsonl")),
            lock_wait: LockWait::default(),
        })
    }

    /// The same journal under another lock-wait policy (tests only).
    #[cfg(test)]
    pub(crate) fn with_lock_wait(mut self, lock_wait: LockWait) -> Journal {
        self.lock_wait = lock_wait;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one entry: lock, read the last `seq`, repair a torn tail, write
    /// one line, fsync, unlock. The entry is on disk when this returns `Ok`.
    pub fn append(
        &self,
        now_unix: i64,
        kind: &str,
        op_id: &str,
        terminal_id: Option<&str>,
        session_id: Option<&str>,
        detail: Value,
    ) -> Result<Entry, JournalError> {
        let mut f = self.open(Access::Append)?;
        wait_for_lock(&f, self.lock_wait, File::try_lock)?;
        let result = (|| {
            let mut raw = Vec::new();
            f.read_to_end(&mut raw)?;
            let parsed = parse(&raw)?;
            let entry = Entry {
                seq: parsed.entries.last().map_or(1, |e| e.seq + 1),
                at_unix: now_unix,
                kind: kind.to_string(),
                op_id: op_id.to_string(),
                terminal_id: terminal_id.map(str::to_string),
                session_id: session_id.map(str::to_string),
                detail,
            };
            let mut line =
                serde_json::to_vec(&entry).map_err(|e| JournalError::Io(e.to_string()))?;
            line.push(b'\n');
            // An unterminated final line is either a torn append (not an
            // entry: cut back to the last newline, under the lock, so it
            // never sits mid-file as a corrupt line) or a COMPLETE entry that
            // only lost its newline (kept: the missing newline is added).
            let mut out = Vec::with_capacity(line.len() + 1);
            if !raw.is_empty() && raw.last() != Some(&b'\n') {
                if parsed.torn_tail {
                    let keep = raw.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                    f.set_len(u64::try_from(keep).map_err(|e| JournalError::Io(e.to_string()))?)?;
                } else {
                    out.push(b'\n');
                }
            }
            out.extend_from_slice(&line);
            // The handle is not opened in append mode (see `open`), so the
            // write lands at the cursor: put it at the (possibly just cut)
            // end. The exclusive lock makes this as atomic as O_APPEND.
            f.seek(SeekFrom::End(0))?;
            f.write_all(&out)?;
            f.sync_all()?;
            Ok(entry)
        })();
        let _ = f.unlock();
        result
    }

    /// Read the whole journal under a shared lock. An absent file is an empty
    /// history (nothing was ever journaled); an unreadable or corrupt one is
    /// an error.
    pub fn read(&self) -> Result<History, JournalError> {
        match fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(History {
                    entries: Vec::new(),
                    torn_tail: false,
                })
            }
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        let mut f = self.open(Access::Read)?;
        wait_for_lock(&f, self.lock_wait, File::try_lock_shared)?;
        let mut raw = Vec::new();
        let r = f.read_to_end(&mut raw);
        let _ = f.unlock();
        r?;
        parse(&raw)
    }

    fn open(&self, access: Access) -> Result<File, JournalError> {
        let append = access == Access::Append;
        if append {
            if let Some(dir) = self.path.parent() {
                create_private_dir(dir)?;
            }
        }
        let mut o = OpenOptions::new();
        // read+write, NOT append: on Windows an append-mode handle lacks
        // FILE_WRITE_DATA, so the torn-tail repair's `set_len` fails with
        // "Access is denied" (os error 5). Every write seeks to the end under
        // the exclusive lock instead. A read opens read-only: it never
        // creates the file and needs no write access to it.
        o.read(true).write(append).create(append);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        open_regular(&self.path, &mut o).map_err(open_error)
    }

    /// The lifecycle directory the journal lives in: the per-pane locks live
    /// beside it ([`super::pane_lock`]).
    pub fn dir(&self) -> &Path {
        self.path.parent().unwrap_or_else(|| Path::new(""))
    }
}

fn open_error(e: OpenRefused) -> JournalError {
    match e {
        OpenRefused::Io(e) => JournalError::Io(e.to_string()),
        OpenRefused::Unsafe(why) => JournalError::Unsafe(why.to_string()),
    }
}

/// How long a waiter gives a lock holder that has stopped advancing the
/// journal: a stuck live holder must fail an actuator closed, never hang it
/// mid-operation. A DEAD holder needs no bound: the lock is the OS advisory
/// lock (`flock` / `LockFileEx`), released with the process.
const LOCK_STALL: std::time::Duration = std::time::Duration::from_secs(5);

/// Poll `try_lock` (exclusive for an append, shared for a read) until it is
/// granted. The bound is per hold, not total: every poll reads the file's
/// size through the waiter's own handle, and a change resets the deadline, so
/// a waiter behind a queue of writers that keep appending waits for them. It
/// fails with the named error only after `wait.stall` with no advance. The
/// size is metadata: the file's bytes are never read while waiting, because
/// on Windows a read through another handle fails under a held `LockFileEx`
/// range lock (see `crates/pty-holder/src/lock.rs`).
fn wait_for_lock(
    f: &File,
    wait: LockWait,
    try_lock: fn(&File) -> Result<(), std::fs::TryLockError>,
) -> Result<(), JournalError> {
    let size = || f.metadata().ok().map(|m| m.len());
    let mut seen = size();
    let mut deadline = std::time::Instant::now() + wait.stall;
    let mut poll = std::time::Duration::from_millis(1);
    loop {
        match try_lock(f) {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                let now = size();
                if now != seen {
                    seen = now;
                    deadline = std::time::Instant::now() + wait.stall;
                } else if std::time::Instant::now() >= deadline {
                    return Err(JournalError::Io(
                        "journal lock held by another writer".into(),
                    ));
                }
                std::thread::sleep(poll);
                poll = (poll * 2).min(wait.max_poll);
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

pub(crate) fn create_private_dir(dir: &Path) -> Result<(), JournalError> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    match fs::symlink_metadata(dir) {
        Ok(m) => return judge_existing_dir(dir, &m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)?;
    // A recursive create answers Ok for a leaf that appeared meanwhile (a
    // planted link to a dir among them), so judge what is there now.
    judge_existing_dir(dir, &fs::symlink_metadata(dir)?)
}

/// An existing state directory must be a real directory (never a link to
/// one) and, on unix, owned by this user with no group or other write bit,
/// because the files inside it are opened by name.
fn judge_existing_dir(dir: &Path, m: &fs::Metadata) -> Result<(), JournalError> {
    if !m.file_type().is_dir() {
        return Err(JournalError::Unsafe(format!(
            "{} is not a real directory (a link or a file)",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        if m.uid() != me {
            return Err(JournalError::Unsafe(format!(
                "{} is owned by uid {}, not this user ({me})",
                dir.display(),
                m.uid()
            )));
        }
        if m.mode() & 0o022 != 0 {
            return Err(JournalError::Unsafe(format!(
                "{} is group- or other-writable (mode {:o})",
                dir.display(),
                m.mode() & 0o7777
            )));
        }
    }
    Ok(())
}

fn parse(raw: &[u8]) -> Result<History, JournalError> {
    let text = String::from_utf8_lossy(raw);
    let terminated = raw.is_empty() || raw.last() == Some(&b'\n');
    let lines: Vec<&str> = text.split('\n').collect();
    // `split` leaves a trailing empty piece after a final newline.
    let body: Vec<&str> = if terminated {
        lines[..lines.len().saturating_sub(1)].to_vec()
    } else {
        lines
    };
    let mut entries = Vec::new();
    let mut torn_tail = false;
    let last = body.len().saturating_sub(1);
    for (i, line) in body.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Entry>(line) {
            Ok(e) => {
                if let Some(prev) = entries.last().map(|p: &Entry| p.seq) {
                    if e.seq <= prev {
                        return Err(JournalError::Corrupt {
                            line: i + 1,
                            why: format!("seq {} does not follow {prev}", e.seq),
                        });
                    }
                }
                entries.push(e);
            }
            // Only the final, unterminated line may be torn.
            Err(_) if i == last && !terminated => torn_tail = true,
            Err(e) => {
                return Err(JournalError::Corrupt {
                    line: i + 1,
                    why: e.to_string(),
                })
            }
        }
    }
    Ok(History { entries, torn_tail })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "qlc-journal-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        // Private, as a real state dir must be: under a 0002 umask a plain
        // `create_dir_all` leaves it group-writable and the journal refuses it.
        create_private_dir(&d).expect("tmp dir");
        d
    }

    fn j(tag: &str) -> Journal {
        Journal::at(&tmp(tag), "dev-1").expect("journal")
    }

    #[test]
    fn appends_are_numbered_and_read_back_in_order() {
        let j = j("order");
        for (i, k) in ["a", "b", "c"].iter().enumerate() {
            let e = j
                .append(100 + i as i64, k, "op1", Some("t"), None, json!({}))
                .expect("append");
            assert_eq!(e.seq, i as u64 + 1);
        }
        let r = j.read().expect("read");
        assert!(!r.torn_tail);
        assert_eq!(
            r.entries
                .iter()
                .map(|e| e.kind.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
    }

    #[test]
    fn an_absent_journal_is_an_empty_history_not_an_error() {
        let r = j("absent").read().expect("read");
        assert!(r.entries.is_empty() && !r.torn_tail);
    }

    #[test]
    fn a_read_opens_read_only_and_works_on_a_read_only_journal() {
        let j = j("ro");
        j.append(1, "a", "o", None, None, json!({})).expect("a");
        let before = fs::read(j.path()).expect("bytes");
        let mut perms = fs::metadata(j.path()).expect("meta").permissions();
        perms.set_readonly(true);
        fs::set_permissions(j.path(), perms).expect("chmod");
        // a read asks for no write access, so a read-only journal still reads
        let r = j.read().expect("a read-only journal is readable");
        assert_eq!(r.entries.len(), 1);
        assert_eq!(
            fs::read(j.path()).expect("bytes"),
            before,
            "the read mutated nothing"
        );
    }

    #[test]
    fn a_torn_tail_is_reported_and_repaired_by_the_next_append() {
        let j = j("torn");
        j.append(1, "a", "o", None, None, json!({})).expect("a");
        // a crash mid-append: half a line, no newline
        let mut f = OpenOptions::new()
            .append(true)
            .open(j.path())
            .expect("open");
        f.write_all(b"{\"seq\":2,\"at_un").expect("write");
        drop(f);
        let r = j.read().expect("read");
        assert!(r.torn_tail);
        assert_eq!(r.entries.len(), 1);
        let e = j.append(2, "b", "o", None, None, json!({})).expect("b");
        assert_eq!(e.seq, 2, "the torn line never counted as an entry");
        let r = j.read().expect("read");
        assert!(!r.torn_tail);
        assert_eq!(r.entries.len(), 2);
    }

    #[test]
    fn a_complete_entry_that_lost_only_its_newline_is_never_cut() {
        let j = j("nonl");
        j.append(1, "a", "o", None, None, json!({})).expect("a");
        j.append(2, "b", "o", None, None, json!({})).expect("b");
        // strip the final newline: the last line is still a whole entry
        let raw = fs::read(j.path()).expect("read");
        fs::write(j.path(), &raw[..raw.len() - 1]).expect("write");
        let e = j.append(3, "c", "o", None, None, json!({})).expect("c");
        assert_eq!(e.seq, 3, "the unterminated entry kept its seq");
        let kinds: Vec<String> = j
            .read()
            .expect("read")
            .entries
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(kinds, ["a", "b", "c"], "no journaled record was deleted");
    }

    #[test]
    fn a_corrupt_middle_line_is_unknown_never_a_shorter_history() {
        let j = j("corrupt");
        j.append(1, "a", "o", None, None, json!({})).expect("a");
        let mut f = OpenOptions::new()
            .append(true)
            .open(j.path())
            .expect("open");
        f.write_all(b"not json\n").expect("write");
        drop(f);
        j.append(3, "c", "o", None, None, json!({}))
            .expect_err("append refuses a corrupt journal");
        assert!(matches!(
            j.read(),
            Err(JournalError::Corrupt { line: 2, .. })
        ));
    }

    #[test]
    fn device_names_cannot_carry_a_path_or_shell_metacharacter() {
        let d = tmp("dev");
        for ok in ["spaceship", "dev-1", "a.b_c", "0"] {
            assert!(Journal::at(&d, ok).is_ok(), "{ok}");
        }
        for bad in [
            "", ".hidden", "-rf", "a/b", "..", "a b", "a;b", "a$(x)", "a`x`", "a|b", "a&b", "a\nb",
            "a'b", "a\"b", "a*b", "a\\b", "ü",
        ] {
            assert!(Journal::at(&d, bad).is_err(), "{bad:?}");
        }
        assert!(Journal::at(&d, &"x".repeat(65)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_state_dir_that_is_a_link_or_writable_by_others_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let base = tmp("dirjudge");
        let real = base.join("real");
        fs::create_dir(&real).expect("mkdir");
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        assert!(
            matches!(create_private_dir(&link), Err(JournalError::Unsafe(_))),
            "a link to a dir"
        );
        fs::set_permissions(&real, fs::Permissions::from_mode(0o777)).expect("chmod");
        assert!(create_private_dir(&real).is_err(), "world-writable");
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).expect("chmod");
        assert!(create_private_dir(&real).is_ok(), "a private dir");
        assert!(create_private_dir(&base.join("new/sub")).is_ok(), "created");
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_owner_only_and_a_symlink_is_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let d = tmp("perm");
        let j = Journal::at(&d.join("sub"), "dev-1").expect("journal");
        j.append(1, "a", "o", None, None, json!({})).expect("a");
        let mode = fs::metadata(j.path()).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = fs::metadata(d.join("sub"))
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dmode, 0o700);

        // a planted link where the journal should be
        let victim = d.join("victim");
        fs::write(&victim, "").expect("victim");
        let k = Journal::at(&d.join("sub2"), "dev-1").expect("journal");
        create_private_dir(&d.join("sub2")).expect("dir");
        symlink(&victim, k.path()).expect("link");
        assert!(matches!(
            k.append(1, "a", "o", None, None, json!({})),
            Err(JournalError::Unsafe(_))
        ));
        assert!(matches!(k.read(), Err(JournalError::Unsafe(_))));
        assert_eq!(
            fs::read(&victim).expect("read"),
            b"",
            "nothing was written through the link"
        );
    }

    /// Run `op` on its own thread and give it `limit`: a hang reds the test
    /// instead of stalling the suite.
    fn within<T: Send + 'static>(
        limit: std::time::Duration,
        op: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(op());
        });
        match rx.recv_timeout(limit) {
            Ok(v) => v,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("the journal call did not return within {limit:?}")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the journal call panicked")
            }
        }
    }

    /// What a [`hold_lock`] holder does while it holds the lock.
    enum Hold {
        /// Append a well-formed entry every 100 ms for this long, then unlock.
        Advancing(std::time::Duration),
        /// Write nothing, and unlock only when the returned sender fires (or
        /// after 10 s), so the waiter's verdict never races the release.
        Stalled,
    }

    /// A second writer on its own handle: takes the exclusive lock, signals,
    /// then holds it as `hold` says, and unlocks.
    fn hold_lock(
        path: PathBuf,
        hold: Hold,
    ) -> (std::thread::JoinHandle<()>, std::sync::mpsc::Sender<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let h = std::thread::spawn(move || {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .expect("holder open");
            f.lock().expect("holder lock");
            tx.send(()).expect("signal");
            let write_for = match hold {
                Hold::Advancing(d) => d,
                Hold::Stalled => {
                    let _ = released.recv_timeout(std::time::Duration::from_secs(10));
                    std::time::Duration::ZERO
                }
            };
            let start = std::time::Instant::now();
            let mut seq = 0u64;
            while start.elapsed() < write_for {
                std::thread::sleep(std::time::Duration::from_millis(100));
                seq += 1;
                let e = Entry {
                    seq,
                    at_unix: 0,
                    kind: "held".into(),
                    op_id: "holder".into(),
                    terminal_id: None,
                    session_id: None,
                    detail: json!({}),
                };
                let mut line = serde_json::to_vec(&e).expect("encode");
                line.push(b'\n');
                f.seek(SeekFrom::End(0)).expect("seek");
                f.write_all(&line).expect("holder write");
                f.sync_all().expect("holder sync");
            }
            f.unlock().expect("holder unlock");
        });
        rx.recv().expect("the holder took the lock");
        (h, release)
    }

    fn short_stall() -> LockWait {
        LockWait {
            stall: std::time::Duration::from_millis(300),
            ..LockWait::default()
        }
    }

    #[test]
    fn an_append_waits_while_the_holder_keeps_advancing_the_journal() {
        // The holder writes for longer than one stall window, so only a
        // deadline that moves with its writes lets this append through. The
        // window itself is wide: each write is flushed to disk, and one slow
        // flush on a busy machine must not read as a stall.
        let j = j("advancing").with_lock_wait(LockWait {
            stall: std::time::Duration::from_secs(2),
            ..LockWait::default()
        });
        let (holder, _release) = hold_lock(
            j.path().to_path_buf(),
            Hold::Advancing(std::time::Duration::from_secs(4)),
        );
        let jj = j.clone();
        let e = within(std::time::Duration::from_secs(20), move || {
            jj.append(1, "late", "waiter", None, None, json!({}))
        })
        .expect("an append whose holder keeps writing waits for it");
        holder.join().expect("holder");
        let r = j.read().expect("read");
        let held = r.entries.iter().filter(|e| e.kind == "held").count() as u64;
        assert!(
            held >= 2,
            "the holder advanced the journal ({held} entries)"
        );
        assert_eq!(e.seq, held + 1, "the waiter got the next seq");
        assert_eq!(r.entries.last().map(|e| e.seq), Some(e.seq));
    }

    #[test]
    fn an_append_fails_closed_when_the_holder_stalls() {
        let j = j("append-stall").with_lock_wait(short_stall());
        let (holder, release) = hold_lock(j.path().to_path_buf(), Hold::Stalled);
        let jj = j.clone();
        let started = std::time::Instant::now();
        let r = within(std::time::Duration::from_secs(5), move || {
            jj.append(1, "late", "waiter", None, None, json!({}))
        });
        let took = started.elapsed();
        let _ = release.send(());
        holder.join().expect("holder");
        assert!(
            matches!(&r, Err(JournalError::Io(m)) if m == "journal lock held by another writer"),
            "an append behind a stalled holder fails closed, got {r:?}"
        );
        assert!(
            took < std::time::Duration::from_secs(4),
            "it failed in {took:?}"
        );
    }

    #[test]
    fn a_read_fails_closed_when_the_holder_stalls() {
        let j = j("read-stall").with_lock_wait(short_stall());
        j.append(1, "a", "o", None, None, json!({})).expect("a");
        let (holder, release) = hold_lock(j.path().to_path_buf(), Hold::Stalled);
        let jj = j.clone();
        let started = std::time::Instant::now();
        let r = within(std::time::Duration::from_secs(5), move || jj.read());
        let took = started.elapsed();
        let _ = release.send(());
        holder.join().expect("holder");
        assert!(
            matches!(&r, Err(JournalError::Io(m)) if m == "journal lock held by another writer"),
            "a reader behind a stalled holder fails closed, got {r:?}"
        );
        assert!(
            took < std::time::Duration::from_secs(4),
            "it failed in {took:?}"
        );
    }

    #[test]
    fn concurrent_appenders_never_reuse_a_seq_or_tear_a_line() {
        let d = tmp("conc");
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let d = d.clone();
                std::thread::spawn(move || {
                    let j = Journal::at(&d, "dev-1").expect("journal");
                    for i in 0..10 {
                        j.append(0, "k", &format!("t{t}"), None, None, json!({"i": i}))
                            .expect("append");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("thread");
        }
        let r = Journal::at(&d, "dev-1")
            .expect("journal")
            .read()
            .expect("read");
        assert_eq!(r.entries.len(), 80);
        let seqs: Vec<u64> = r.entries.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=80).collect::<Vec<_>>());
    }
}
