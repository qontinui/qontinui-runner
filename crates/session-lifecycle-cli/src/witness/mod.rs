//! The composer witness (lifecycle plan Phase 5's E-DR1 instrument, made the
//! interim host's G6 source by Phases 52 and 54): the VT rendering of
//! `GET /terminals/{id}/buffer`, reduced to the composer row's state.
//!
//! - [`screen`] — the VT screen (a port of the pyte 0.8.2 screen E-DR1 used).
//! - [`classify`] — the 1:1 port of `witness.py` `classify_bytes`.
//! - [`echo`] — the typed exit's `/exit` echo read.

pub mod classify;
pub mod echo;
pub mod screen;

#[cfg(test)]
mod tests;

use serde::Serialize;

pub use classify::{classify_bytes, Reading, Rules, State};
pub use echo::{echo_confirmed, Echo};

use crate::runner::Runner;

/// One pane's witness read, as the CLI reports it.
#[derive(Debug, Clone, Serialize)]
pub struct PaneReading {
    pub terminal_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<usize>,
    pub reading: Reading,
}

fn unknown(terminal_id: &str, reason: String) -> PaneReading {
    PaneReading {
        terminal_id: terminal_id.to_string(),
        cols: None,
        rows: None,
        bytes: None,
        reading: Reading {
            state: State::Unknown,
            reason,
            text: String::new(),
            input_text: String::new(),
            detail: classify::Detail::default(),
        },
    }
}

/// Read one pane: its geometry from `GET /terminals`, its bytes from
/// `GET /terminals/{id}/buffer`. Every transport, status, shape or decode
/// failure, and a pane the runner does not list, reads Unknown.
pub fn read_pane(runner: &Runner, terminal_id: &str) -> PaneReading {
    let rows = match runner.terminals() {
        Ok(r) => r,
        Err(e) => return unknown(terminal_id, format!("terminals:{e}")),
    };
    let Some(row) = rows.iter().find(|r| r.id == terminal_id) else {
        return unknown(terminal_id, "terminal_not_listed".into());
    };
    // LIMIT (A5, inherited from witness.py, follow-up): the geometry comes
    // from `GET /terminals` and the bytes from a SEPARATE
    // `GET /terminals/{id}/buffer`; a resize between the two reads, or one
    // earlier in the retained bytes, renders the stream at a size it was not
    // drawn for. The buffer route carries no geometry to cross-check.
    let buf = match runner.buffer(terminal_id) {
        Ok(b) => b,
        Err(e) => return unknown(terminal_id, format!("buffer:{e}")),
    };
    let mut reading = classify_bytes(
        &buf.data,
        usize::from(row.cols),
        usize::from(row.rows),
        buf.start_offset,
        Rules::SHIPPED,
    );
    reading.detail.start_offset = Some(buf.start_offset);
    PaneReading {
        terminal_id: terminal_id.to_string(),
        cols: Some(row.cols),
        rows: Some(row.rows),
        bytes: Some(buf.data.len()),
        reading,
    }
}
