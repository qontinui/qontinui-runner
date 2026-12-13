//! `GET /operator-touches/idle-at-prompt` — the `idle_at_prompt` operator
//! touches this runner emitted, per terminal, and which of them belongs to the
//! idle episode each terminal is in now (plan
//! `2026-10-01-overlord-session-supervisor-classifies-stops-and-absorbs-avoidable-escalations`
//! Phase 4, runner half).
//!
//! # Why it exists
//!
//! The overlord absorbs a class-A stop by classifying the touch that stop
//! raised: `coord_operator_touch_classify` with reason
//! `question_policy_already_answers`. For a session idle at its prompt, that
//! touch is the `idle_at_prompt` row this runner emitted
//! ([`crate::terminal::operator_touch_watch`]). Coord can address it in only
//! two ways:
//!
//! - by `kind`, which finds the most recent touch of that kind within 15
//!   minutes for the CALLER's own session. The overlord is not that session,
//!   and it looks at stops at least 30 minutes old.
//! - by the caller-form idempotency key
//!   (`<coord_session_id>:idle_at_prompt:<bucket>`), and only from the device
//!   that emitted it (coord's key-arm ownership rule).
//!
//! Coord's agent read of the touch store returns neither the session nor the
//! key, so the emitting runner is the only place the key can be read. This
//! route serves it to a reader on the same device.
//!
//! # What it answers
//!
//! One entry per terminal: its ids, whether its process is alive, the grid
//! verdict of a fresh observation (`idle` with `idleSinceMs`, `busy`,
//! `unknown`, or `exited`), the touches emitted for it (newest first, at most
//! [`IDLE_TOUCH_HISTORY`]), and `currentEpisodeTouchKey`: the key of the touch
//! emitted for the idle episode the terminal is in NOW, matched exactly on the
//! episode's start. It is null when the terminal is not idle, when its episode
//! has not lasted the 60 seconds that emit a touch, or when this runner did not
//! record one.
//!
//! **An empty list is UNKNOWN, never "no touch was raised".** The keys are kept
//! in memory only, so a runner restart forgets every one, and a disarmed
//! emitter (`QONTINUI_OPERATOR_TOUCH_HOOK=0`, reported as `armed: false`)
//! records none.
//!
//! # Posture
//!
//! Read-only: the one side effect is a grid observation, the same one the
//! touch watcher and the wind-down observer make on every tick. Not a door: it
//! returns no secret, reads no caller-named path, makes no server-side request
//! and drives no process. Not on the relay allowlist, so the `http_request`
//! relay arm refuses it.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::Manager;

use crate::mcp::types::{api_error, ApiResponse, ApiState};
use crate::terminal::operator_touch_watch::{
    emitted_idle_touches, touch_for_episode, EmittedIdleTouch, IDLE_TOUCH_HISTORY,
};
use crate::terminal::TerminalManager;
use qontinui_runner_lib::wind_down::GridIdle;

#[derive(Debug, Deserialize)]
pub struct IdleTouchQuery {
    /// Only the terminals whose pinned harness session id is this one. Absent
    /// or blank: every terminal that has emitted a touch.
    pub claude_session_id: Option<String>,
}

type HandlerError = (StatusCode, Json<ApiResponse<()>>);

/// `GET /operator-touches/idle-at-prompt` — see the module docs.
pub async fn idle_at_prompt_touches_handler(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<IdleTouchQuery>,
) -> Result<Json<ApiResponse<Value>>, HandlerError> {
    let manager = state
        .app_handle
        .try_state::<Arc<TerminalManager>>()
        .map(|s| s.inner().clone())
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(api_error("TerminalManager is not available")),
            )
        })?;
    let filter = query
        .claude_session_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // The grid observations take each pane's grid lock: keep them off the
    // async workers, as the touch watcher's own tick does.
    let view = tokio::task::spawn_blocking(move || idle_touch_view(&manager, filter.as_deref()))
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("idle-touch read did not complete: {e}"))),
            )
        })?;
    Ok(Json(ApiResponse::success(view)))
}

/// The handler's body against a bare [`TerminalManager`].
///
/// With a `claude_session_id`, every terminal pinned to that harness session is
/// listed, touches or not, so a reader can tell "this runner hosts it and
/// recorded nothing" from "this runner does not host it" (an empty
/// `terminals`). Without one, only terminals that have emitted a touch are
/// listed.
pub(crate) fn idle_touch_view(manager: &TerminalManager, claude_session_id: Option<&str>) -> Value {
    let mut terminals = Vec::new();
    for (terminal_id, session) in manager.sessions_snapshot() {
        let pinned = session.pinned_session_id();
        if let Some(want) = claude_session_id {
            if pinned != want {
                continue;
            }
        }
        if claude_session_id.is_none() && emitted_idle_touches(&terminal_id).is_empty() {
            continue;
        }
        let alive = session.is_alive();
        let grid = if alive {
            Some(session.observe_grid_idle())
        } else {
            None
        };
        // Read the touches AFTER observing the grid: a touch the watcher
        // records between the two reads is then listed for the episode just
        // observed, instead of leaving `currentEpisodeTouchKey` null for an
        // episode that has one.
        let touches = emitted_idle_touches(&terminal_id);
        terminals.push(terminal_entry(
            &terminal_id,
            pinned,
            session.coord_session_id(),
            grid,
            touches,
        ));
    }
    json!({
        "armed": crate::session::operator_touch::armed(),
        "claudeSessionId": claude_session_id,
        "historyPerTerminal": IDLE_TOUCH_HISTORY,
        "terminals": terminals,
    })
}

/// PURE: one terminal's entry. `grid` is `None` for a pane whose process has
/// exited: its frozen last frame is not a prompt anyone is waiting at, so it
/// has no current episode.
pub(crate) fn terminal_entry(
    terminal_id: &str,
    claude_session_id: &str,
    coord_session_id: Option<uuid::Uuid>,
    grid: Option<GridIdle>,
    touches: Vec<EmittedIdleTouch>,
) -> Value {
    let (grid_word, idle_since_ms) = match grid {
        None => ("exited", None),
        Some(GridIdle::Idle { since_ms }) => ("idle", Some(since_ms)),
        Some(GridIdle::Busy) => ("busy", None),
        Some(GridIdle::Unknown) => ("unknown", None),
    };
    let current = idle_since_ms
        .and_then(|since| touch_for_episode(&touches, since))
        .map(|t| t.key.clone());
    json!({
        "terminalId": terminal_id,
        "claudeSessionId": (!claude_session_id.is_empty()).then_some(claude_session_id),
        "coordSessionId": coord_session_id.map(|u| u.to_string()),
        "alive": grid.is_some(),
        "grid": grid_word,
        "idleSinceMs": idle_since_ms,
        "currentEpisodeTouchKey": current,
        "touches": touches,
    })
}

pub fn routes() -> axum::Router<Arc<ApiState>> {
    axum::Router::new().route(
        "/operator-touches/idle-at-prompt",
        axum::routing::get(idle_at_prompt_touches_handler),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(key: &str, since: i64, at: i64) -> EmittedIdleTouch {
        EmittedIdleTouch {
            key: key.to_string(),
            idle_since_ms: since,
            emitted_at_ms: at,
        }
    }

    /// The overlord's question: which touch did THIS stop raise? An idle pane
    /// answers the touch emitted for the episode it is in now, matched on the
    /// episode's start, not the newest touch.
    #[test]
    fn an_idle_pane_names_the_touch_of_its_current_episode() {
        let touches = vec![
            touch("c:idle_at_prompt:300", 200_000, 300_000),
            touch("c:idle_at_prompt:120", 50_000, 120_000),
        ];
        let entry = terminal_entry(
            "t1",
            "claude-1",
            None,
            Some(GridIdle::Idle { since_ms: 50_000 }),
            touches,
        );
        assert_eq!(entry["grid"], "idle");
        assert_eq!(entry["idleSinceMs"], 50_000);
        assert_eq!(entry["currentEpisodeTouchKey"], "c:idle_at_prompt:120");
        assert_eq!(entry["touches"].as_array().map(Vec::len), Some(2));
        assert_eq!(entry["touches"][0]["key"], "c:idle_at_prompt:300");
        assert_eq!(entry["touches"][0]["idleSinceMs"], 200_000);
        assert_eq!(entry["touches"][0]["emittedAtMs"], 300_000);
    }

    /// An episode with no touch recorded for it (younger than 60 s, or
    /// emitted before a runner restart) names none, even when older touches
    /// exist: a key from another episode is not this stop's.
    #[test]
    fn an_episode_with_no_recorded_touch_names_none() {
        let entry = terminal_entry(
            "t1",
            "claude-1",
            None,
            Some(GridIdle::Idle { since_ms: 999 }),
            vec![touch("c:idle_at_prompt:120", 50_000, 120_000)],
        );
        assert_eq!(entry["currentEpisodeTouchKey"], Value::Null);
        assert_eq!(entry["touches"].as_array().map(Vec::len), Some(1));
    }

    /// Busy, unknown and exited panes have no current episode, whatever they
    /// emitted before.
    #[test]
    fn a_pane_that_is_not_idle_has_no_current_episode() {
        for (grid, word, alive) in [
            (Some(GridIdle::Busy), "busy", true),
            (Some(GridIdle::Unknown), "unknown", true),
            (None, "exited", false),
        ] {
            let entry = terminal_entry(
                "t1",
                "claude-1",
                None,
                grid,
                vec![touch("c:idle_at_prompt:120", 50_000, 120_000)],
            );
            assert_eq!(entry["grid"], word);
            assert_eq!(entry["alive"], alive, "{word}");
            assert_eq!(entry["idleSinceMs"], Value::Null, "{word}");
            assert_eq!(entry["currentEpisodeTouchKey"], Value::Null, "{word}");
        }
    }

    /// Ids are explicit fields: an unpinned pane reports a null harness id
    /// rather than an empty string, and an unbound one a null coord id.
    #[test]
    fn ids_are_reported_or_null() {
        let coord = uuid::Uuid::new_v4();
        let entry = terminal_entry("t9", "claude-9", Some(coord), Some(GridIdle::Busy), vec![]);
        assert_eq!(entry["terminalId"], "t9");
        assert_eq!(entry["claudeSessionId"], "claude-9");
        assert_eq!(entry["coordSessionId"], coord.to_string());
        let unpinned = terminal_entry("t9", "", None, Some(GridIdle::Busy), vec![]);
        assert_eq!(unpinned["claudeSessionId"], Value::Null);
        assert_eq!(unpinned["coordSessionId"], Value::Null);
    }

    /// With a session filter, a runner that hosts no such terminal answers an
    /// empty list (not an error), and says whether the emitter is armed.
    #[test]
    fn a_filter_naming_no_hosted_session_answers_an_empty_list() {
        let tm = TerminalManager::new();
        let view = idle_touch_view(&tm, Some("no-such-session"));
        assert_eq!(view["terminals"], json!([]));
        assert_eq!(view["claudeSessionId"], "no-such-session");
        assert!(view["armed"].is_boolean());
        assert_eq!(view["historyPerTerminal"], IDLE_TOUCH_HISTORY);
    }

    /// The overlord's playbook reads this route by the path `routes()`
    /// registers: a rename on either side fails here.
    #[test]
    fn the_route_path_is_the_one_the_playbook_names() {
        let path = "/operator-touches/idle-at-prompt";
        let registered = crate::mcp::relay_path_policy::tests::registered_routes();
        assert!(
            registered.contains(&("GET".to_string(), path.to_string())),
            "GET {path} is not registered"
        );
        assert!(qontinui_runner_lib::looping_agent::playbook::OVERLORD_PLAYBOOK.contains(path));
    }
}
