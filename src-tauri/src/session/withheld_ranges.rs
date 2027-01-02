//! The transcript byte ranges a user withheld (sync was off when they were
//! written) whose file mark is not durable yet.
//!
//! [`super::session_transcript_tailer`] keeps such a range out of every later
//! send by moving the session's file mark past it. That write can wait for a long
//! time behind others, and a runner that ends meanwhile forgets it: the next one
//! finds the old mark and would send the range as a gap. So the ranges that wait
//! are written to this file of their own, which needs neither the mark log nor its
//! lock, and the next start moves the marks before anything is sent.
//!
//! The file holds what waits NOW, as one JSON array, replaced as a whole. When it
//! cannot be written it is removed, which a full disk still allows: a start that
//! misses a file it once had ([`Found::Unknown`]) holds back everything that is
//! not sent yet. If the removal fails as well, only this process still knows the
//! range; the error is logged.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// `[file_start, file_start + len)` of `path`, the transcript of `session_key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WithheldRange {
    pub session_key: String,
    pub path: PathBuf,
    pub file_start: u64,
    pub len: u64,
}

impl WithheldRange {
    pub fn end(&self) -> u64 {
        self.file_start + self.len
    }

    /// Take `next` in when it continues this range; `false` when it does not.
    pub fn extend(&mut self, next: &Self) -> bool {
        let follows = self.end() == next.file_start
            && self.session_key == next.session_key
            && self.path == next.path;
        if follows {
            self.len += next.len;
        }
        follows
    }
}

/// What a start finds.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Found {
    Ranges(Vec<WithheldRange>),
    /// No file.
    Missing,
    /// A file that cannot be read.
    Unknown,
}

pub(super) struct WithheldFile {
    path: PathBuf,
    /// What the file holds, `None` when that is not known. Held across a write,
    /// so that there is one at a time.
    written: Mutex<Option<Vec<WithheldRange>>>,
    /// Somebody waits for `written` already, and will save what waits by then.
    queued: AtomicBool,
}

impl WithheldFile {
    pub fn open(path: PathBuf) -> (Self, Found) {
        let found = match std::fs::read(&path) {
            Ok(body) => {
                let torn = if crate::window_thread::fault("p5-24") {
                    Found::Ranges(Vec::new())
                } else {
                    Found::Unknown
                };
                serde_json::from_slice(&body).map_or(torn, Found::Ranges)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Found::Missing,
            Err(_) => Found::Unknown,
        };
        let written = match &found {
            Found::Ranges(r) => Some(r.clone()),
            _ => None,
        };
        let file = Self {
            path,
            written: Mutex::new(written),
            queued: AtomicBool::new(false),
        };
        (file, found)
    }

    /// Whether the caller has to call [`Self::save`]. `false`: another call that
    /// has not looked at the ranges yet will save them.
    pub fn claim_save(&self) -> bool {
        !self.queued.swap(true, Ordering::SeqCst)
    }

    /// Make the file hold what `now` answers. Blocking; `false` when it does not.
    pub fn save(&self, now: impl FnOnce() -> Vec<WithheldRange>) -> bool {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        // Before `now`: a range added from here on is not in its answer.
        self.queued.store(false, Ordering::SeqCst);
        let ranges = now();
        if written.as_ref() == Some(&ranges) {
            return true;
        }
        match replace(&self.path, &ranges) {
            Ok(()) => {
                *written = Some(ranges);
                true
            }
            Err(e) => {
                *written = None;
                let gone = if crate::window_thread::fault("p5-23") {
                    std::fs::metadata(&self.path).map(drop)
                } else {
                    std::fs::remove_file(&self.path)
                };
                let removed = match gone {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                    _ => sync_dir(&self.path),
                };
                match removed {
                    Ok(()) => tracing::warn!(
                        path = %self.path.display(),
                        error = %e,
                        "withheld_ranges: could not record the transcript ranges written while \
                         sync was off — the record is removed, so if the runner ends before their \
                         marks are written, the next start holds back everything not sent yet"
                    ),
                    Err(removal) => tracing::error!(
                        path = %self.path.display(),
                        error = %e,
                        removal = %removal,
                        "withheld_ranges: could not record the transcript ranges written while \
                         sync was off, nor remove the old record — if the runner ends before \
                         their marks are written, the next start can send them"
                    ),
                }
                false
            }
        }
    }
}

/// Write beside, fsync, rename: a crash leaves the old content or the new one.
fn replace(path: &Path, ranges: &[WithheldRange]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_vec(ranges).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.new");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&body)?;
        f.sync_data()?;
    }
    let mut retries = RENAME_RETRIES;
    while let Err(e) = std::fs::rename(&tmp, path) {
        if retries == 0 {
            return Err(e);
        }
        retries -= 1;
        std::thread::sleep(RENAME_RETRY_AFTER);
    }
    sync_dir(path)
}

/// Windows refuses to replace a file that another program has open, as a virus
/// scanner does for a moment after each write.
const RENAME_RETRIES: u32 = if cfg!(windows) { 5 } else { 0 };
const RENAME_RETRY_AFTER: Duration = Duration::from_millis(20);

/// Make the directory entry of `path` durable. Windows has no such call, and
/// needs none for a rename.
fn sync_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(n: u64) -> WithheldRange {
        WithheldRange {
            session_key: "s".into(),
            path: PathBuf::from("/t/s.jsonl"),
            file_start: n,
            len: 8,
        }
    }

    /// What was saved is what the next start finds; a file that is not a whole
    /// record is UNKNOWN. Fault: a torn record that reads as "nothing waits".
    #[test]
    fn a_start_finds_what_was_saved_and_does_not_guess() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.json");
        let (file, found) = WithheldFile::open(path.clone());
        assert_eq!(found, Found::Missing);
        assert!(file.save(|| vec![range(1), range(9)]));
        let found = WithheldFile::open(path.clone()).1;
        assert_eq!(found, Found::Ranges(vec![range(1), range(9)]));
        std::fs::write(&path, "[{\"session_key\":\"s\"").unwrap();
        assert_eq!(WithheldFile::open(path).1, Found::Unknown);
    }

    /// A record that cannot be replaced is removed. Fault: the old record stays,
    /// and the next start trusts it although a range is missing.
    #[test]
    fn a_record_that_cannot_be_written_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.json");
        let (file, _) = WithheldFile::open(path.clone());
        assert!(file.save(|| vec![range(1)]));
        let blocker = path.with_extension("json.new");
        std::fs::create_dir(&blocker).unwrap();
        assert!(!file.save(|| vec![range(1), range(9)]));
        assert_eq!(WithheldFile::open(path.clone()).1, Found::Missing);
        // And it comes back with the disk, even for what was written before.
        std::fs::remove_dir(&blocker).unwrap();
        assert!(file.save(|| vec![range(1)]));
        let found = WithheldFile::open(path).1;
        assert_eq!(found, Found::Ranges(vec![range(1)]));
    }
}
