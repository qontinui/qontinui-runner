//! Lane L-c's admission predicate for the registry-gated paste
//! (`POST /terminals/{id}/submit-prompt`), measured by E-PT1 (lifecycle plan
//! Phase 6) and made the interim host's paste gate by Phase 40.
//!
//! ADMIT only when ALL five conjuncts hold ([`conjuncts::CONJUNCTS`]); every
//! input that cannot be read fails its conjunct closed. This module only
//! READS: the door call itself is [`crate::act::paste`], which refuses
//! anything but an admitted, undropped decision.

pub mod conjuncts;
pub mod countdown;
pub mod iso;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::adapters::files::{config_dir, last_stop, read_registry, transcript_of};
use crate::adapters::proc::Proc;
use crate::build_id::{Hosting, Launch};
use crate::runner::Runner;
use crate::witness::read_pane;
use conjuncts::{
    c_activity, c_composer, c_countdown, c_queued, c_registry, decide, Decision, Mutations,
};

/// What one gather saw, beside the decision, for the report and for the
/// allow-list's cell key.
#[derive(Debug, Clone, Serialize)]
pub struct PaneFacts {
    pub terminal_id: String,
    pub claude_pid: Option<u32>,
    pub launch: Option<Launch>,
    pub hosting: Option<Hosting>,
    pub pane_shape: String,
    pub session_id: Option<String>,
    pub cc_version: Option<String>,
    pub registry_status: Option<String>,
    pub transcript: Option<String>,
    pub proc_start_ms: Option<i64>,
    pub now_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    #[serde(flatten)]
    pub decision: Decision,
    #[serde(flatten)]
    pub facts: PaneFacts,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Gather every conjunct's input for one pane and decide. `drop` removes one
/// conjunct from the conjunction (the mutation runs): it is for measurement,
/// and the actuator will not act on a decision that carries one.
pub fn check(
    runner: &Runner,
    terminal_id: &str,
    proc: &Proc,
    stopcap: &Path,
    home: Option<&str>,
    drop: Option<&str>,
) -> Result<Check, String> {
    let m = Mutations::NONE;

    let root_pid = match runner.terminals() {
        Ok(rows) => rows
            .iter()
            .find(|r| r.id == terminal_id)
            .and_then(|r| r.pid),
        Err(_) => None,
    };
    let pane = match root_pid {
        Some(p) => proc.pane_claude(p),
        None => Err("unknown:no_terminal_pid".to_string()),
    };
    let (claude_pid, launch, hosting, pane_shape) = match &pane {
        Ok(p) => (
            Some(p.claude_pid),
            p.launch,
            p.hosting,
            format!(
                "{}(root={})",
                p.launch.map_or("unknown", |l| match l {
                    Launch::Direct => "direct",
                    Launch::Bash => "hosted",
                }),
                p.root_pid
            ),
        ),
        Err(e) => (None, None, None, e.clone()),
    };

    let start_ticks = claude_pid.and_then(|p| proc.stat(p)).map(|s| s.start_ticks);
    let cfg = claude_pid.and_then(|p| {
        let proc_home = proc.env_var(p, "HOME");
        config_dir(
            proc.env_var(p, "CLAUDE_CONFIG_DIR"),
            proc_home.as_deref().or(home),
        )
    });
    let registry = match (&cfg, claude_pid) {
        (Some(c), Some(p)) => read_registry(c, p, start_ticks),
        _ => None,
    };
    let session_id = registry.as_ref().and_then(|r| r.session_id.clone());
    let transcript = match (&cfg, &session_id) {
        (Some(c), Some(s)) => transcript_of(c, s),
        _ => None,
    };
    let start_ms = claude_pid.and_then(|p| proc.start_ms(p));
    let stop = session_id.as_deref().and_then(|s| last_stop(stopcap, s));
    let reading = read_pane(runner, terminal_id).reading;

    // Stamped after the process, HTTP and pane reads, just before the
    // transcript files are read, so a record written during them is not cut
    // off by the as-of time.
    let now = now_ms();
    let results = [
        c_registry(registry.as_ref().map(|r| &r.row), m),
        c_composer(Some(reading.state), &reading.reason, m),
        c_countdown(transcript.as_deref(), now, m),
        c_queued(transcript.as_deref(), start_ms, now, m),
        c_activity(stop.as_ref(), transcript.as_deref(), now, m),
    ];
    let decision = decide(results, drop)?;
    Ok(Check {
        decision,
        facts: PaneFacts {
            terminal_id: terminal_id.to_string(),
            claude_pid,
            launch,
            hosting,
            pane_shape,
            session_id,
            cc_version: registry.as_ref().and_then(|r| r.version.clone()),
            registry_status: registry.and_then(|r| r.row.status),
            transcript: transcript.map(|p| p.display().to_string()),
            proc_start_ms: start_ms,
            now_ms: now,
        },
    })
}
