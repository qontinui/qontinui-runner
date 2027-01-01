//! The one counter every session run number comes from.
//!
//! Coord keys a run on `(tenant, device, claude_code_session_id, run_seq)` and
//! keeps the first start and end it is told. Two planes report runs of the same
//! session id (the terminal registry's rows and the headless ledger), and a row
//! can be pruned and come back, so a number kept only on a row is used twice.
//! Every number is drawn here instead, and no number is given out twice for one
//! session.
//!
//! The file is append-only, one line per number given out. The line is
//! written before the run is reported: it survives a stop of the runner, while a
//! power cut can lose it. At boot it is rewritten with one line per
//! session, and a session is dropped when its last number is older than
//! [`KEPT_FOR_MS`].
//!
//! The lock is a leaf: it is taken under the registry store's or the headless
//! ledger's lock, and nothing is locked while it is held.

use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// How long a session's last number is kept: past the time coord keeps runs.
const KEPT_FOR_MS: i64 = 430 * 24 * 60 * 60 * 1000;

/// One line of the file: `seq` was given out for `session` at `at`.
#[derive(Debug, Serialize, Deserialize)]
struct Line {
    session: String,
    seq: u32,
    at: i64,
}

#[derive(Debug, Clone, Copy)]
struct Last {
    seq: u32,
    at: i64,
}

#[derive(Debug, Default)]
struct State {
    /// `None` counts in memory only.
    path: Option<PathBuf>,
    last: HashMap<String, Last>,
    /// The file may end in half a line, so the next one starts on a new line.
    cut_off: bool,
}

/// See the module doc.
#[derive(Debug)]
pub struct RunSeqCounter {
    state: Mutex<State>,
}

/// Where the production counter lives: beside the session outbox.
pub fn run_seq_counter_path() -> PathBuf {
    crate::instance::scope_path(&qontinui_runner_lib::ambient::runner_dir_or_cwd())
        .join("session-run-numbers.jsonl")
}

impl RunSeqCounter {
    /// The durable counter in the file at `path`. Never fails: what cannot be
    /// read is logged and skipped, and both planes raise it again at boot.
    pub fn open(path: PathBuf) -> Self {
        Self::open_at(path, Utc::now().timestamp_millis())
    }

    fn open_at(path: PathBuf, now: i64) -> Self {
        let mut state = State::default();
        match std::fs::read(&path) {
            Ok(bytes) => state.load(&path, &bytes, now),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                warn!(path = %path.display(), error = %e, "run numbers: file not read");
                state.cut_off = true;
            }
        }
        state.path = Some(path);
        Self {
            state: Mutex::new(state),
        }
    }

    /// A counter without a file, for a store or a ledger that reports no runs.
    pub fn in_memory() -> Self {
        Self {
            state: Mutex::default(),
        }
    }

    /// The next number of `session`: above every number given out for it, and
    /// above `own`, the number its row or ledger entry holds.
    pub fn next(&self, session: &str, own: u32) -> u32 {
        let mut state = self.lock();
        let seq = state.known(session).max(own).saturating_add(1);
        state.put([(session, seq)], Utc::now().timestamp_millis());
        seq
    }

    /// Learn numbers that were given out without this counter: by an older
    /// build, or before the file was lost.
    pub fn raise<'a>(&self, numbers: impl IntoIterator<Item = (&'a str, u32)>) {
        let mut state = self.lock();
        let higher: Vec<_> = numbers
            .into_iter()
            .filter(|(session, seq)| *seq > state.known(session))
            .collect();
        state.put(higher, Utc::now().timestamp_millis());
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn known(&self, session: &str) -> u32 {
        self.last.get(session).map_or(0, |last| last.seq)
    }

    fn load(&mut self, path: &Path, bytes: &[u8], now: i64) {
        let (mut lines, mut unread) = (0usize, 0usize);
        for raw in bytes.split(|b| *b == b'\n').filter(|raw| !raw.is_empty()) {
            lines += 1;
            match serde_json::from_slice::<Line>(raw) {
                Ok(line) => self.note(&line.session, line.seq, line.at),
                Err(_) => unread += 1,
            }
        }
        if unread > 0 {
            warn!(path = %path.display(), unread, "run numbers: skipped lines that cannot be read");
        }
        self.last.retain(|_, last| now - last.at <= KEPT_FOR_MS);
        self.cut_off = bytes.last().is_some_and(|b| *b != b'\n');
        if lines == self.last.len() && !self.cut_off {
            return;
        }
        let all: Vec<u8> = self
            .last
            .iter()
            .flat_map(|(session, last)| line(session, last.seq, last.at))
            .collect();
        match crate::fs_atomic::atomic_write(path, &all) {
            Ok(()) => self.cut_off = false,
            Err(e) => warn!(path = %path.display(), error = %e, "run numbers: file not compacted"),
        }
    }

    fn note(&mut self, session: &str, seq: u32, at: i64) {
        let last = self
            .last
            .entry(session.to_string())
            .or_insert(Last { seq, at });
        last.seq = last.seq.max(seq);
        last.at = last.at.max(at);
    }

    /// Take `numbers` in and write their lines. A failed write is logged: the
    /// count goes on in memory, and the next boot learns it from the planes.
    fn put<'a>(&mut self, numbers: impl IntoIterator<Item = (&'a str, u32)>, at: i64) {
        let mut text = Vec::new();
        for (session, seq) in numbers {
            self.note(session, seq, at);
            text.extend(line(session, seq, at));
        }
        let Some(path) = self.path.as_deref().filter(|_| !text.is_empty()) else {
            return;
        };
        if self.cut_off {
            text.insert(0, b'\n');
        }
        let written = append(path, &text);
        self.cut_off = written.is_err();
        if let Err(e) = written {
            warn!(path = %path.display(), error = %e, "run numbers: line not written");
        }
    }
}

fn line(session: &str, seq: u32, at: i64) -> Vec<u8> {
    let session = session.to_string();
    let mut text = serde_json::to_vec(&Line { session, seq, at }).unwrap_or_default();
    text.push(b'\n');
    text
}

fn append(path: &Path, text: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    // Not synced: this runs under the registry lock. A written line outlives the
    // runner, and after a power cut the rows raise the count again at the boot.
    file.write_all(text)
}

#[cfg(test)]
#[path = "run_seq_counter_tests.rs"]
mod tests;
