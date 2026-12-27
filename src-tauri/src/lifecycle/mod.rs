//! `POST /lifecycle/hook/{event}`: Claude Code's own lifecycle hooks, from the
//! `type: "http"` entries of the runner's `--settings` carrier
//! ([`crate::session::claude_hook`]).
//!
//! Plan
//! `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`,
//! Phase 3, serving the route plan `2026-10-28-one-session-lifecycle-authority`
//! names in Phase 83. This is the ONE ingest of those hooks; whatever else that
//! plan derives from them reads them here.
//!
//! ## Who may say what a terminal is doing
//!
//! The `X-Qontinui-Terminal` header is a claim: every process in a pane
//! inherits `$QONTINUI_TERMINAL_ID`, a nested `claude -p` included, and any
//! local program can send a header. So an event moves a terminal's state only
//! when the process on the other end of the connection
//! ([`PeerConn::resolve`]) is one the pane's OWN `claude`
//! ([`PaneLook::own_claudes`]) is. Anything unproven is counted by reason and
//! changes nothing.
//!
//! ## It always answers `200 {}`
//!
//! A hook's non-2xx is an error line in the user's pane, once per tool call.
//! A refusal is therefore visible in the counters on `/health`
//! ([`health_json`]), never in the answer, and the work outlives the
//! connection: the CLI gives a hook a short timeout and hangs up.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Path};
use axum::http::HeaderMap;
use axum::{Extension, Json, Router};
use tracing::debug;

use qontinui_runner_lib::lifecycle_hook::{
    known_event, project, HookPayload, Meaning, ProjectionError, MAX_BODY_BYTES,
};
use qontinui_runner_lib::peer_user_guard::peer_process::{PeerConn, PeerProcess};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use session_lifecycle::state::Timestamp;
use session_lifecycle::verdict::{FailureWord, HookSignal};

use crate::terminal::agent_state;
use crate::terminal::graceful_exit::{PaneLook, ProcIdentity};
use crate::terminal::session::TerminalSession;
use crate::terminal::TerminalManager;

/// Names the terminal the hook claims to run in.
pub const TERMINAL_HEADER: &str = "x-qontinui-terminal";

/// How long an answer waits for the event to be applied. The CLI's own hook
/// timeout is longer. An event that outlives its answer is still applied,
/// unless a later one overtook it (`AgentStateSlot::observe_event`).
const ANSWER_WITHIN: Duration = Duration::from_millis(700);

/// Every way an event can end. Each is a counter on `/health`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// It moved, or confirmed, the terminal's state.
    Applied,
    /// Authentic, and says nothing about the top-level turn.
    DeliveryOnly,
    BrowserOrigin,
    UnknownEvent,
    Oversize,
    Malformed,
    /// No terminal header, or no such live terminal.
    UnknownTerminal,
    /// The peer process could not be established.
    PeerUnresolved,
    /// The peer is a process, and not the pane's own `claude`.
    NotTheOwnClaude,
}

impl Outcome {
    const ALL: [(Outcome, &'static str); 9] = [
        (Outcome::Applied, "applied"),
        (Outcome::DeliveryOnly, "deliveryOnly"),
        (Outcome::BrowserOrigin, "browserOrigin"),
        (Outcome::UnknownEvent, "unknownEvent"),
        (Outcome::Oversize, "oversize"),
        (Outcome::Malformed, "malformed"),
        (Outcome::UnknownTerminal, "unknownTerminal"),
        (Outcome::PeerUnresolved, "peerUnresolved"),
        (Outcome::NotTheOwnClaude, "notTheOwnClaude"),
    ];

    fn label(self) -> &'static str {
        Self::ALL[self as usize].1
    }
}

static COUNTS: [AtomicU64; Outcome::ALL.len()] = [const { AtomicU64::new(0) }; Outcome::ALL.len()];

fn count(outcome: Outcome) {
    COUNTS[outcome as usize].fetch_add(1, Ordering::Relaxed);
}

/// `/health`'s `lifecycleHooks` block. Process-local: a zero right after a
/// start is UNKNOWN, never evidence that nothing was refused before it.
pub fn health_json() -> serde_json::Value {
    Outcome::ALL
        .into_iter()
        .map(|(o, name)| {
            let n = COUNTS[o as usize].load(Ordering::Relaxed);
            (name.to_string(), serde_json::Value::from(n))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new().route("/lifecycle/hook/{event}", axum::routing::post(receive))
}

async fn receive(
    Path(event): Path<String>,
    conn: Option<Extension<ConnectInfo<PeerConn>>>,
    headers: HeaderMap,
    body: Body,
) -> Json<serde_json::Value> {
    match accept(&event, &headers, body).await {
        Ok((payload, terminal)) => {
            let received = agent_state::now();
            let conn = conn.map(|Extension(ConnectInfo(c))| c);
            let work = tokio::spawn(async move {
                let outcome = ingest(payload, &terminal, conn, received).await;
                count(outcome);
                debug!(event = %event, outcome = outcome.label(), "lifecycle hook");
            });
            let _ = tokio::time::timeout(ANSWER_WITHIN, work).await;
        }
        Err(refused) => count(refused),
    }
    Json(serde_json::json!({}))
}

/// The checks that need no terminal. The parsed payload is projected here and
/// nothing else of the body survives.
async fn accept(
    event: &str,
    headers: &HeaderMap,
    body: Body,
) -> Result<(HookPayload, String), Outcome> {
    // The CLI sends no `Origin`; a browser always does.
    if headers.contains_key(axum::http::header::ORIGIN) {
        return Err(Outcome::BrowserOrigin);
    }
    let event = known_event(event).ok_or(Outcome::UnknownEvent)?;
    let terminal = headers
        .get(TERMINAL_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .ok_or(Outcome::UnknownTerminal)?
        .to_string();
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| Outcome::Oversize)?;
    let payload = project(event, &bytes).map_err(|e| match e {
        ProjectionError::Oversize => Outcome::Oversize,
        ProjectionError::Malformed => Outcome::Malformed,
    })?;
    Ok((payload, terminal))
}

async fn ingest(
    payload: HookPayload,
    terminal: &str,
    conn: Option<PeerConn>,
    received: Timestamp,
) -> Outcome {
    use tauri::Manager;
    let session = crate::tauri_app_handle::current()
        .and_then(|app| {
            app.try_state::<Arc<TerminalManager>>()
                .map(|tm| tm.inner().clone())
        })
        .and_then(|tm| tm.get(terminal));
    let Some(session) = session else {
        return Outcome::UnknownTerminal;
    };
    let claude = match authenticate(&session, conn).await {
        Ok(claude) => claude,
        Err(refused) => return refused,
    };
    let meaning = payload.meaning();
    let at_limit =
        matches!(&meaning, Meaning::Failed { error } if error.as_deref() == Some("rate_limit"));
    let signal = signal_of(meaning);
    let moved = session.with_agent_state(|slot| {
        let moved = slot.note_event_from(claude, payload.session_id.as_deref(), received);
        if let Some(signal) = signal {
            slot.observe_event(signal, received);
        }
        moved
    });
    if moved == Some(true) || payload.event == "SessionEnd" {
        // Another conversation in the same pane (`/clear`, `/resume`): what the
        // last one's transcript measured is not about this one.
        crate::terminal::agent_metrics::forget_transcript_context(terminal);
    }
    agent_state::publish(terminal, &session);
    if at_limit {
        tokio::spawn(crate::terminal::usage_limit::on_rate_limit_stop(
            terminal.to_string(),
        ));
    }
    if signal.is_some() {
        Outcome::Applied
    } else {
        Outcome::DeliveryOnly
    }
}

/// `StopFailure`'s error goes through the runner's one classifier; a word it
/// does not know is an unknown failure, never a success.
fn signal_of(meaning: Meaning) -> Option<HookSignal> {
    use crate::session::failure::{kind_for_error_type, kind_word};
    use qontinui_types::cli_session::FailureKind;
    match meaning {
        Meaning::Signal(signal) => Some(signal),
        Meaning::Failed { error } => {
            let kind = error
                .as_deref()
                .and_then(kind_for_error_type)
                .unwrap_or(FailureKind::Unknown);
            Some(HookSignal::TurnFailed(FailureWord(kind_word(kind))))
        }
        Meaning::DeliveryOnly => None,
    }
}

/// The pane's own `claude` on the other end of `conn`.
async fn authenticate(
    session: &TerminalSession,
    conn: Option<PeerConn>,
) -> Result<ProcIdentity, Outcome> {
    let conn = conn.ok_or(Outcome::PeerUnresolved)?;
    let root = session.child_pid().ok_or(Outcome::PeerUnresolved)?;
    let known = session.with_agent_state(|slot| slot.own_claude()).flatten();
    let peer = spawn_blocking_tracked(move || conn.resolve())
        .await
        .map_err(|_| Outcome::PeerUnresolved)?
        .map_err(|_| Outcome::PeerUnresolved)?;
    // The process admitted last time: the start time below pins the pid, so
    // only the socket has to be asked about.
    if let Some(claude) = known {
        if held_by(peer, vec![claude]).await == Some(claude) && still_runs(claude).await {
            return Ok(claude);
        }
    }
    // The shared table can predate a `claude` started a moment ago, so a miss
    // is confirmed on a fresh one.
    let mut refused = Outcome::PeerUnresolved;
    for fresh in [false, true] {
        let look = if fresh {
            PaneLook::take_fresh(&[root]).await
        } else {
            PaneLook::take(&[root]).await
        };
        refused = match look.own_claudes(root) {
            Ok(own) => match held_by(peer, own).await {
                Some(claude) => return Ok(claude),
                None => Outcome::NotTheOwnClaude,
            },
            Err(_) => Outcome::PeerUnresolved,
        };
    }
    Err(refused)
}

async fn held_by(peer: PeerProcess, candidates: Vec<ProcIdentity>) -> Option<ProcIdentity> {
    spawn_blocking_tracked(move || candidates.into_iter().find(|c| peer.is_held_by(c.pid)))
        .await
        .ok()
        .flatten()
}

/// Is `claude` still the process it was, rather than a reuse of its pid? An
/// unread start time proves nothing.
async fn still_runs(claude: ProcIdentity) -> bool {
    let table = crate::process_capture::process_tree::snapshot_process_table_public().await;
    claude.started_at > 0
        && !table.stale
        && table.creation_times.get(&claude.pid) == Some(&claude.started_at)
}

#[cfg(test)]
mod tests;
