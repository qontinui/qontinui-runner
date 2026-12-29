//! `GET /operator-touches/idle-at-prompt` — per terminal, the `idle_at_prompt`
//! operator touches this runner emitted, and the key of the one still open for
//! the wait the terminal is in now (plan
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
//! [`IDLE_TOUCH_HISTORY`]), and `currentEpisodeTouchKey`: the key of the
//! `idle_at_prompt` touch still open for the wait the terminal is in NOW, read
//! from the runner's open-touch store
//! ([`OpenTouchStore::live_idle_open_key`]). It is not matched against
//! `idleSinceMs`: one wait is one touch, and a repaint restarts the grid's idle
//! window while the pane still waits without emitting a second touch, so the
//! open the wait began with stays its touch. It is null:
//!
//! - when the terminal is not idle;
//! - when no touch is open for its wait: the wait has not lasted the 60
//!   seconds that emit one, or none was opened for it (a pane not proven to
//!   host `claude`, one with no coord mirror, a remote pane, a failed
//!   enqueue);
//! - once a path took the open: an input, the end of the wait or the
//!   terminal's death. A close that then fails to be recorded is put back for
//!   a retry, but its wait is over, so it is not named;
//! - when the emitter is disarmed (`QONTINUI_OPERATOR_TOUCH_HOOK=0`): a
//!   disarmed runner closes nothing, yet still reloads the opens an armed one
//!   persisted, so naming them would serve one stop's key for every later
//!   wait on the pane ([`served_open_key`]);
//! - when the runner has no session registry yet (it is still starting).
//!
//! **An empty list is UNKNOWN, never "no touch was raised".** The `touches`
//! history is kept in memory only, so a runner restart forgets it, and a
//! disarmed emitter (reported as `armed: false`) records none. The open-touch
//! store is persisted, so a pane the runner adopted across a restart still
//! names the open it held. The runner cannot see a wait end while it is down,
//! though: a pane that worked and stopped again during the restart is named
//! the earlier wait's open. So is a pane that worked for less than the two
//! consecutive busy scan ticks that end a wait.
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
use crate::session::operator_touch_close::OpenTouchStore;
use crate::terminal::operator_touch_watch::{
    emitted_idle_touches, EmittedIdleTouch, IDLE_TOUCH_HISTORY,
};
use crate::terminal::TerminalManager;
use qontinui_runner_lib::wind_down::GridIdle;

#[derive(Debug, Deserialize)]
pub struct IdleTouchQuery {
    /// Only the terminals whose pinned harness session id is this one. Absent
    /// or blank: every terminal that has emitted a touch or holds an open the
    /// route would name ([`served_open_key`]).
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
    // The open-touch store names each pane's current touch. With no session
    // registry (a runner still starting) every key reads null: UNKNOWN to a
    // reader, never "no touch".
    let open_touches = state
        .app_handle
        .try_state::<Arc<crate::session::SessionRegistry>>()
        .map(|registry| registry.coord_sync().open_touches());
    // The grid observations take each pane's grid lock: keep them off the
    // async workers, as the touch watcher's own tick does.
    let view = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        idle_touch_view(&manager, open_touches.as_deref(), filter.as_deref())
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("idle-touch read did not complete: {e}"))),
        )
    })?;
    Ok(Json(ApiResponse::success(view)))
}

/// The open `currentEpisodeTouchKey` names for `terminal_id`: its live idle
/// open ([`OpenTouchStore::live_idle_open_key`]), while the emitter is armed.
/// A disarmed runner closes no touch (every close path returns early), yet it
/// still reloads the opens an armed process persisted, so such an open would
/// be named for every later wait on the pane: disarmed, it names none. `None`
/// too without a store (no session registry yet).
pub(crate) fn served_open_key(
    open_touches: Option<&OpenTouchStore>,
    armed: bool,
    terminal_id: &str,
) -> Option<String> {
    if !armed {
        return None;
    }
    open_touches.and_then(|store| store.live_idle_open_key(terminal_id))
}

/// The handler's body against a bare [`TerminalManager`] and the session
/// registry's open-touch store (`None` when there is no registry).
///
/// With a `claude_session_id`, every terminal pinned to that harness session is
/// listed, touches or not, so a reader can tell "this runner hosts it and
/// recorded nothing" from "this runner does not host it" (an empty
/// `terminals`). Without one, only terminals that have emitted a touch or hold
/// an open the route would name are listed (after a restart a pane can hold an
/// open the in-memory history never saw).
pub(crate) fn idle_touch_view(
    manager: &TerminalManager,
    open_touches: Option<&OpenTouchStore>,
    claude_session_id: Option<&str>,
) -> Value {
    // Read once: the `armed` the view reports is the one its keys obey.
    let armed = crate::session::operator_touch::armed();
    let mut terminals = Vec::new();
    for (terminal_id, session) in manager.sessions_snapshot() {
        let pinned = session.pinned_session_id();
        if let Some(want) = claude_session_id {
            if pinned != want {
                continue;
            }
        }
        if claude_session_id.is_none()
            && emitted_idle_touches(&terminal_id).is_empty()
            && served_open_key(open_touches, armed, &terminal_id).is_none()
        {
            continue;
        }
        let alive = session.is_alive();
        let grid = if alive {
            Some(session.observe_grid_idle())
        } else {
            None
        };
        // Read the open and the touches AFTER observing the grid: a touch the
        // watcher opens between the two reads is then named for the wait just
        // observed, instead of leaving `currentEpisodeTouchKey` null for a wait
        // that has one.
        let current = served_open_key(open_touches, armed, &terminal_id);
        let touches = emitted_idle_touches(&terminal_id);
        terminals.push(terminal_entry(
            &terminal_id,
            pinned,
            session.coord_session_id(),
            grid,
            current,
            touches,
        ));
    }
    json!({
        "armed": armed,
        "claudeSessionId": claude_session_id,
        "historyPerTerminal": IDLE_TOUCH_HISTORY,
        "terminals": terminals,
    })
}

/// PURE: one terminal's entry. `grid` is `None` for a pane whose process has
/// exited: its frozen last frame is not a prompt anyone is waiting at, so it
/// has no current episode. `open_key` is the open the route names for the
/// terminal ([`served_open_key`]: its live idle open, and `None` while the
/// emitter is disarmed or there is no store). It is named only while the pane
/// reads idle, and never looked up in `touches`, whose `idleSinceMs` a
/// repaint outdates.
pub(crate) fn terminal_entry(
    terminal_id: &str,
    claude_session_id: &str,
    coord_session_id: Option<uuid::Uuid>,
    grid: Option<GridIdle>,
    open_key: Option<String>,
    touches: Vec<EmittedIdleTouch>,
) -> Value {
    let (grid_word, idle_since_ms) = match grid {
        None => ("exited", None),
        Some(GridIdle::Idle { since_ms }) => ("idle", Some(since_ms)),
        Some(GridIdle::Busy { .. }) => ("busy", None),
        Some(GridIdle::Unknown) => ("unknown", None),
    };
    let current = idle_since_ms.and(open_key);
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
    use crate::session::operator_touch::{self, KIND_IDLE_AT_PROMPT};
    use crate::session::operator_touch_close::OpenTouch;
    use qontinui_runner_lib::wind_down::GridBusyEvidence;

    const BUSY: GridIdle = GridIdle::Busy {
        evidence: GridBusyEvidence::GenerationMoved,
    };

    fn touch(key: &str, since: i64, at: i64) -> EmittedIdleTouch {
        EmittedIdleTouch {
            key: key.to_string(),
            idle_since_ms: since,
            emitted_at_ms: at,
        }
    }

    /// A confirmed `idle_at_prompt` open on `terminal_id`, as the touch
    /// watcher records one; `reloaded` as a later process loads it from disk.
    fn idle_open(terminal_id: &str, reloaded: bool) -> OpenTouch {
        let sid = uuid::Uuid::from_u128(0x5eed);
        OpenTouch {
            terminal_id: terminal_id.to_string(),
            kind: KIND_IDLE_AT_PROMPT.to_string(),
            coord_session_id: sid,
            idempotency_key: operator_touch::idempotency_key(sid, KIND_IDLE_AT_PROMPT, 120),
            open_payload: operator_touch::touch_payload(
                KIND_IDLE_AT_PROMPT,
                sid,
                Some("claude-1"),
                120,
            ),
            open_recorded_at: chrono::Utc::now(),
            open_confirmed: true,
            failed_close: None,
            tenant_id: None,
            reloaded,
        }
    }

    /// The overlord's question: which touch did THIS stop raise? An idle pane
    /// answers its live idle open, not the newest touch it emitted.
    #[test]
    fn an_idle_pane_names_its_live_open_not_its_newest_touch() {
        let touches = vec![
            touch("c:idle_at_prompt:300", 200_000, 300_000),
            touch("c:idle_at_prompt:120", 50_000, 120_000),
        ];
        let entry = terminal_entry(
            "t1",
            "claude-1",
            None,
            Some(GridIdle::Idle { since_ms: 50_000 }),
            Some("c:idle_at_prompt:120".to_string()),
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

    /// One wait is one touch. The touch was emitted for the episode that
    /// began at T0; a repaint restarted the grid's idle window at T1 while the
    /// pane still waits, and the watcher emitted nothing for T1 because the
    /// T0 open is held. The key is still the T0 touch's: no recorded touch
    /// starts at T1, so matching on the window's start would name none.
    #[test]
    fn a_repainted_wait_still_names_the_touch_it_opened() {
        let entry = terminal_entry(
            "t1",
            "claude-1",
            None,
            Some(GridIdle::Idle { since_ms: 999_000 }),
            Some("c:idle_at_prompt:120".to_string()),
            vec![touch("c:idle_at_prompt:120", 50_000, 120_000)],
        );
        assert_eq!(entry["idleSinceMs"], 999_000);
        assert_eq!(entry["currentEpisodeTouchKey"], "c:idle_at_prompt:120");
    }

    /// A touch no open is held for any more (an input closed it, or its wait
    /// ended) is not named, even when its episode start matches the grid's
    /// window exactly: a closed touch is not this stop's.
    #[test]
    fn an_idle_pane_with_no_live_open_names_none() {
        let entry = terminal_entry(
            "t1",
            "claude-1",
            None,
            Some(GridIdle::Idle { since_ms: 50_000 }),
            None,
            vec![touch("c:idle_at_prompt:120", 50_000, 120_000)],
        );
        assert_eq!(entry["currentEpisodeTouchKey"], Value::Null);
        assert_eq!(entry["touches"].as_array().map(Vec::len), Some(1));
    }

    /// Busy, unknown and exited panes have no current episode, whatever they
    /// emitted before and whatever open is still held.
    #[test]
    fn a_pane_that_is_not_idle_has_no_current_episode() {
        for (grid, word, alive) in [
            (Some(BUSY), "busy", true),
            (Some(GridIdle::Unknown), "unknown", true),
            (None, "exited", false),
        ] {
            let entry = terminal_entry(
                "t1",
                "claude-1",
                None,
                grid,
                Some("c:idle_at_prompt:120".to_string()),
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
        let entry = terminal_entry("t9", "claude-9", Some(coord), Some(BUSY), None, vec![]);
        assert_eq!(entry["terminalId"], "t9");
        assert_eq!(entry["claudeSessionId"], "claude-9");
        assert_eq!(entry["coordSessionId"], coord.to_string());
        let unpinned = terminal_entry("t9", "", None, Some(BUSY), None, vec![]);
        assert_eq!(unpinned["claudeSessionId"], Value::Null);
        assert_eq!(unpinned["coordSessionId"], Value::Null);
    }

    /// The route names an open only while the emitter is armed. A disarmed
    /// runner closes no touch, yet it reloads the opens an armed one
    /// persisted: naming one would serve that stop's key for every later wait
    /// on the pane. Without a store (no session registry yet) nothing is named.
    #[test]
    fn a_disarmed_runner_names_no_open_not_even_one_it_reloaded() {
        let store = OpenTouchStore::in_memory();
        let open = idle_open("t1", true);
        let key = open.idempotency_key.clone();
        store.remember(open).unwrap();
        assert_eq!(served_open_key(Some(&store), true, "t1"), Some(key));
        assert_eq!(served_open_key(Some(&store), false, "t1"), None, "disarmed");
        assert_eq!(served_open_key(None, true, "t1"), None, "no store");
        assert_eq!(
            served_open_key(Some(&store), true, "t2"),
            None,
            "another pane"
        );
    }

    /// With a session filter, a runner that hosts no such terminal answers an
    /// empty list (not an error), and says whether the emitter is armed.
    #[test]
    fn a_filter_naming_no_hosted_session_answers_an_empty_list() {
        let tm = TerminalManager::new();
        let store = OpenTouchStore::in_memory();
        for open_touches in [None, Some(&store)] {
            let view = idle_touch_view(&tm, open_touches, Some("no-such-session"));
            assert_eq!(view["terminals"], json!([]));
            assert_eq!(view["claudeSessionId"], "no-such-session");
            assert!(view["armed"].is_boolean());
            assert_eq!(view["historyPerTerminal"], IDLE_TOUCH_HISTORY);
        }
    }

    /// The view end to end, on two live panes idle at a prompt: the scripted
    /// panes the graceful-exit tests drive, which need no PTY. Neither has
    /// emitted a touch, and only one holds an open.
    ///
    /// - Unfiltered, only the holding pane is listed, and the wait it is in
    ///   names that open's key.
    /// - Without a store there is nothing to name, so nothing is listed.
    /// - Filtered to the panes' harness session, both are listed, and only the
    ///   holding pane names a key.
    #[test]
    fn the_view_lists_and_names_a_live_idle_panes_open() {
        assert!(
            operator_touch::armed(),
            "QONTINUI_OPERATOR_TOUCH_HOOK=0 is set in the test env — this test would be vacuous"
        );
        let holding = crate::terminal::session::tests::live_claude_pane();
        let bare = crate::terminal::session::tests::live_claude_pane();
        let (holding_id, bare_id) = (
            "operator-touches-view-holding",
            "operator-touches-view-bare",
        );
        let tm = TerminalManager::new();
        tm.insert_for_test(holding_id, holding.session.clone());
        tm.insert_for_test(bare_id, bare.session.clone());
        for id in [holding_id, bare_id] {
            assert!(
                emitted_idle_touches(id).is_empty(),
                "{id} has emitted no touch"
            );
        }
        let store = OpenTouchStore::in_memory();
        let open = idle_open(holding_id, false);
        let key = open.idempotency_key.clone();
        store.remember(open).unwrap();

        let view = idle_touch_view(&tm, Some(&store), None);
        assert_eq!(view["armed"], true);
        let listed = view["terminals"].as_array().expect("a list");
        assert_eq!(listed.len(), 1, "only the pane holding an open: {view}");
        assert_eq!(listed[0]["terminalId"], holding_id);
        assert_eq!(listed[0]["alive"], true);
        assert_eq!(listed[0]["grid"], "idle");
        assert_eq!(listed[0]["currentEpisodeTouchKey"], key);

        assert_eq!(
            idle_touch_view(&tm, None, None)["terminals"],
            json!([]),
            "no store: nothing to name, so nothing is listed"
        );

        let pinned = holding.session.pinned_session_id();
        assert_eq!(pinned, bare.session.pinned_session_id());
        let filtered = idle_touch_view(&tm, Some(&store), Some(pinned));
        let listed = filtered["terminals"].as_array().expect("a list");
        assert_eq!(listed.len(), 2, "both panes of the session: {filtered}");
        let key_of = |id: &str| {
            listed
                .iter()
                .find(|t| t["terminalId"] == id)
                .map(|t| t["currentEpisodeTouchKey"].clone())
                .expect("listed")
        };
        assert_eq!(key_of(holding_id), json!(key));
        assert_eq!(key_of(bare_id), Value::Null);
    }

    /// SOURCE GUARD for what no test here can drive.
    ///
    /// - The handler needs an `ApiState`, so the store it hands the view is
    ///   pinned by its text.
    /// - The test process is always armed, so a disarmed read is reached only
    ///   by [`served_open_key`]'s own test. The view must read `armed` once,
    ///   reach an open only through [`served_open_key`] under that `armed`,
    ///   and build the pane's entry from the key it read. A call that ignored
    ///   `armed` would pass every test here while a disarmed runner named an
    ///   open again, and the crate allows unused variables, so an entry built
    ///   from another expression compiles too.
    /// - The key is read after the grid observation. Only a race between the
    ///   two reads could show the order.
    ///
    /// `the_view_lists_and_names_a_live_idle_panes_open` drives the rest.
    #[test]
    fn the_view_names_each_panes_live_open_after_observing_its_grid() {
        let src =
            crate::terminal::operator_touch_watch::code_only(include_str!("operator_touches.rs"));
        let handler = src
            .split_once("pub async fn idle_at_prompt_touches_handler(")
            .expect("the handler exists")
            .1
            .split_once("\n}\n")
            .expect("the handler body")
            .0;
        // The whole statement: a wrapped store (an appended `.filter(..)`)
        // fails it.
        assert!(handler.contains(".map(|registry| registry.coord_sync().open_touches());"));
        assert!(handler
            .contains("idle_touch_view(&manager, open_touches.as_deref(), filter.as_deref())"));

        let key_fn = src
            .split_once("pub(crate) fn served_open_key(")
            .expect("the key function exists")
            .1
            .split_once("\n}\n")
            .expect("the key function's body")
            .0;
        assert!(
            !key_fn.contains("armed()"),
            "the key obeys the `armed` it is handed and reads no other"
        );

        let view = src
            .split_once("pub(crate) fn idle_touch_view(")
            .expect("the view exists")
            .1
            .split_once("\npub(crate) fn terminal_entry(")
            .expect("the view ends before the entry")
            .0;
        assert_eq!(view.matches("armed()").count(), 1, "armed is read once");
        let armed = view
            .find("let armed = crate::session::operator_touch::armed();")
            .expect("the one read");
        assert!(view.contains("\"armed\": armed,"), "the armed it reports");
        assert!(
            !view.contains("live_idle_open_key"),
            "every open is reached through served_open_key"
        );
        assert_eq!(
            view.matches("served_open_key(").count(),
            view.matches("served_open_key(open_touches, armed, &terminal_id)")
                .count(),
            "every served_open_key call passes the one armed read"
        );
        // The unfiltered listing keeps a pane that holds an open it would
        // name, which after a restart can be a pane with no touch history.
        assert!(view.contains("&& served_open_key(open_touches, armed, &terminal_id).is_none()"));
        let observe = view
            .find("session.observe_grid_idle()")
            .expect("the grid observation");
        let current = view
            .find("let current = served_open_key(open_touches, armed, &terminal_id);")
            .expect("the key read");
        assert!(
            armed < observe && observe < current,
            "the key is read after the grid"
        );
        let args: String = view
            .get(current..)
            .expect("`find` returns a char boundary")
            .split_once("terminal_entry(")
            .expect("the entry is built after the key read")
            .1
            .split_once(");")
            .expect("the entry's arguments")
            .0
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            args.contains(",grid,current,touches"),
            "the entry carries the key just read: {args}"
        );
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
