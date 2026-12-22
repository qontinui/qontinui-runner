//! Session RUN records: the facts and the counter each lifecycle record carries.
//! Plan `2026-10-23-session-duration-by-work-type-and-per-device-session-load`,
//! Phase 4 (runner side).
//!
//! A run is one open→close interval of one `SessionLifecycleStore` record (plan
//! D1). This module holds only the two persisted types so far; nothing sets or
//! reads them yet, so every record carries `spawn: None` and an empty counter,
//! and neither is written to disk.

use serde::{Deserialize, Serialize};

use crate::coord_drain_state::SpawnOrigin;

// ---------------------------------------------------------------------------
// Spawn facts
// ---------------------------------------------------------------------------

/// Why a session was launched, as the LAUNCHER knew it (plan D2's raw facts).
/// Carried on [`TerminalSessionRecord::spawn`] for the terminal plane and handed
/// to the run emitter for the agentic plane. Coord enriches
/// the rest (the gate's `registered_by`, the worktree's `dispatch_source`) at
/// ingest from rows it already owns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnFacts {
    /// [`SpawnOrigin`] — serialized as its wire name (`gate_continuation`, …).
    pub spawn_origin: SpawnOrigin,
    /// The coord gate whose continuation launched this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_id: Option<String>,
    /// The coord agent id the session's worktree allocation minted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// A finer launcher-side kind (`condition_check`, `remote_create`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_kind: Option<String>,
    /// The skill / slash command the launcher asked the session to run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    /// The coord spawn-request id, when the launcher holds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_request_id: Option<String>,
}

fn non_blank(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

impl SpawnFacts {
    pub fn new(spawn_origin: SpawnOrigin) -> Self {
        Self {
            spawn_origin,
            gate_id: None,
            agent_id: None,
            spawn_kind: None,
            skill: None,
            spawn_request_id: None,
        }
    }

    pub fn gate_id(mut self, v: Option<String>) -> Self {
        self.gate_id = non_blank(v);
        self
    }

    pub fn agent_id(mut self, v: Option<String>) -> Self {
        self.agent_id = non_blank(v);
        self
    }

    pub fn spawn_kind(mut self, v: &str) -> Self {
        self.spawn_kind = non_blank(Some(v.to_string()));
        self
    }

    pub fn skill(mut self, v: Option<String>) -> Self {
        self.skill = non_blank(v);
        self
    }

    pub fn spawn_request_id(mut self, v: Option<String>) -> Self {
        self.spawn_request_id = non_blank(v);
        self
    }
}

// ---------------------------------------------------------------------------
// Per-record run accounting (persisted on the record)
// ---------------------------------------------------------------------------

/// The run counter a [`TerminalSessionRecord`] carries. Persisted through the
/// store's WAL so `seq` survives a restart; `#[serde(default)]` on the record
/// field makes every record written before this existed load as "no run yet".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunAccounting {
    /// The current (or last) run's `run_seq`; 0 = no run counted yet.
    #[serde(default)]
    pub seq: u32,
    /// Unix millis the record's CURRENT open interval began — set when the
    /// store inserts the record or re-opens a closed one. `None` on a record
    /// that predates the field (the record's `opened_at` stands in).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_at: Option<i64>,
    /// The current open interval has been counted as run `seq`.
    #[serde(default)]
    pub started: bool,
    /// Run `seq`'s END has been emitted — so a later close of the same record
    /// (a terminal-only tile closed long after the runner restart ended its
    /// run) can never emit a second, later end for it.
    #[serde(default)]
    pub ended: bool,
    /// Run `seq`'s START has been emitted. A run that begins before its
    /// launcher's facts land (the launch site stamps them right AFTER its
    /// terminal exists) HOLDS its start until the stamp arrives — or until the
    /// first liveness touch, so a run no launcher ever stamps is still visible
    /// while it runs. See `SessionLifecycleStore::emit_start_or_hold`.
    #[serde(default)]
    pub start_emitted: bool,
    /// The session's first slash command, read from its transcript (plan D3).
    /// Already validated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_command: Option<String>,
}

impl RunAccounting {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The record entered `open` (inserted, or re-opened after a close): a new
    /// open interval begins, not yet counted.
    pub fn note_opened(&mut self, now_ms: i64) {
        self.opened_at = Some(now_ms);
        self.started = false;
        self.ended = false;
        self.start_emitted = false;
    }
}
