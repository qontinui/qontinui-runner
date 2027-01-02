//! The record of a run: the answer it assembles, the CHECKs its row must pass,
//! and the write of that row to `project.journey_explorations`.

use std::collections::BTreeMap;
use std::time::Duration;

use qontinui_types::journey::JourneyNode;
use serde::Serialize;
use serde_json::{json, Value};

use super::{ExploreBudget, ExploreRequest, LoopOutcome, NotActivated, StopReason, Unsettled};
use crate::journey::capture::{self, RUNNER_BUILD_ID};

/// What the run spent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExploreSpent {
    pub actions: u32,
    pub depth: u32,
    pub wall_clock_ms: u64,
}

/// Whether the run's row reached `project.journey_explorations`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistenceState {
    Written,
    /// The row was written WITHOUT its `stop_detail`: the run is not
    /// `frontier_unsettled` and its [`Unsettled`] block records something,
    /// but this database still has qontinui-web `journey_03`'s CHECK, which
    /// allows `stop_detail` only on a `frontier_unsettled` row
    /// (`journey_04_explorations_stop_detail_any_stop` is not applied). The
    /// insert never fails on it; the block is in this answer only, and the
    /// `detail` says so.
    WrittenWithoutStopDetail,
    /// The table does not exist in this database (an embedded database
    /// predating it never receives it — plan Phase 0 decision 4).
    SchemaAbsent,
    /// The probe, the validation or the INSERT failed.
    WriteFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Persistence {
    pub state: PersistenceState,
    pub detail: String,
}

/// The answer of `POST /journey/explore`, and the row persisted from it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExplorationResult {
    pub run_id: String,
    pub app_id: String,
    pub budget: ExploreBudget,
    pub spent: ExploreSpent,
    pub stopped_because: StopReason,
    /// Why the run stopped, in prose, for a reader. Not stored: the stored,
    /// machine-readable breakdown is [`Self::unsettled`], persisted as the
    /// `stop_detail` column ([`stop_detail_column`]).
    pub stop_explanation: String,
    pub stop_node: Option<JourneyNode>,
    /// The run's ACTION EVENTS the journey producer's queue accepted —
    /// activations, route replays and start-URL navigations alike. Each
    /// closes into exactly one `journey_edge_observations` row with this
    /// `runId` (outcome `to_node_unobserved` included), so this equals that
    /// row count UNLESS a row's write then failed (counted on
    /// `/journey/health`) or the row has since aged out of the 90-day
    /// window. It is not "new graph edges": a replay re-observes an existing
    /// edge. Persisted as `edges_added`.
    pub edges_added: u32,
    /// Distinct frontier entries the run saw at the nodes it stood on.
    pub affordances_seen: u32,
    /// Of those, the ones it activated and the app acted on.
    /// `affordancesActivated + Σ frontierRemainingByReason = affordancesSeen`.
    pub affordances_activated: u32,
    /// Every entry the run saw and did not activate, by reason (all six
    /// reasons, zeros included). `budget_exhausted` = an activatable entry
    /// only a budget kept from this run.
    pub frontier_remaining_by_reason: BTreeMap<String, u32>,
    /// Entries the selection passed over, by why.
    pub not_activated: NotActivated,
    /// What kept (or would have kept) the run from claiming an exhausted
    /// frontier. All zero / false under `frontier_exhausted`; under
    /// `frontier_unsettled` it says why. Under any other stop it is what was
    /// measured on the way — unknowns the run carried, not why it stopped.
    /// Persisted as `stop_detail` whenever it records anything
    /// ([`stop_detail_column`]).
    ///
    /// The run's dropped action events are reported HERE, as
    /// `unsettled.edgeEventsDropped`, and nowhere else in this answer: this
    /// block is what the row keeps, so the count survives the answer, and
    /// one field cannot disagree with a copy of itself. (The no-row answer,
    /// which has no `unsettled` block, carries `edgeEventsDropped` at its
    /// top level beside `edgesAdded`.)
    pub unsettled: Unsettled,
    pub start: Value,
    pub started_at: String,
    pub finished_at: String,
    pub runner_build_id: String,
    pub runner_instance: String,
    pub persistence: Persistence,
}

/// The CHECKs of `project.journey_explorations` (qontinui-web migrations
/// `journey_02_explorations`, `journey_03_explorations_stop_unsettled` and
/// `journey_04_explorations_stop_detail_any_stop`) that a value can violate,
/// checked HERE so a row
/// the database would refuse is refused with the constraint named before it
/// is sent. Three are not re-checked because the types cannot violate them:
/// `stopped_because` is a [`StopReason`] (its seven words, pinned against the
/// vendored schema by a test), `stop_node` is a [`JourneyNode`] (always a JSON
/// object, validated here), and `frontier_remaining_by_reason` is a map (always
/// an object).
pub(crate) fn check_record(r: &ExplorationResult) -> Result<(), String> {
    let b = &r.budget;
    let s = &r.spent;
    let fits_int = |n: u64| n <= i32::MAX as u64;
    let positive = b.max_actions > 0 && b.max_wall_clock_s > 0;
    let in_range = [b.max_actions, b.max_depth, b.max_wall_clock_s]
        .iter()
        .all(|n| fits_int(u64::from(*n)));
    if !(positive && in_range) {
        return Err("ck_journey_explorations_budget_positive".into());
    }
    if !(fits_int(u64::from(s.actions))
        && fits_int(u64::from(s.depth))
        && s.wall_clock_ms <= i64::MAX as u64)
    {
        return Err("ck_journey_explorations_spent_non_negative".into());
    }
    if s.actions > b.max_actions || s.depth > b.max_depth {
        return Err("ck_journey_explorations_spent_within_budget".into());
    }
    if r.edges_added > s.actions {
        return Err("ck_journey_explorations_edges_added".into());
    }
    let started = chrono::DateTime::parse_from_rfc3339(&r.started_at)
        .map_err(|e| format!("started_at is not RFC 3339: {e}"))?;
    let finished = chrono::DateTime::parse_from_rfc3339(&r.finished_at)
        .map_err(|e| format!("finished_at is not RFC 3339: {e}"))?;
    if finished < started {
        return Err("ck_journey_explorations_finished_after_started".into());
    }
    if r.stopped_because == StopReason::AuthWall && r.stop_node.is_none() {
        return Err("ck_journey_explorations_auth_wall_names_node".into());
    }
    if !r.start.is_object() {
        return Err("ck_journey_explorations_start_object".into());
    }
    if let Some(n) = &r.stop_node {
        n.validate()
            .map_err(|e| format!("stop_node contract validation: {e}"))?;
    }
    // journey_04's CHECK: any stop may carry it, as a JSON object. (On a
    // database still at journey_03, `persist` withholds it from a row that is
    // not frontier_unsettled instead — see [`stop_detail_bind`].)
    let detail = stop_detail_column(r);
    let unsettled = r.stopped_because == StopReason::FrontierUnsettled;
    if detail.as_ref().is_some_and(|d| !d.is_object()) {
        return Err("ck_journey_explorations_stop_detail".into());
    }
    if unsettled && !r.unsettled.any() {
        return Err(
            "frontier_unsettled names no reason: its unsettled block has no flag set".into(),
        );
    }
    if unsettled && detail.is_none() {
        return Err(
            "stop_detail: a frontier_unsettled row must carry its unsettled breakdown".into(),
        );
    }
    Ok(())
}

/// The `stop_detail` column (qontinui-web `journey_03_explorations_stop_unsettled`,
/// widened to every stop by `journey_04_explorations_stop_detail_any_stop`):
/// the [`Unsettled`] block — the answer's `unsettled`, camelCase — exactly
/// when it RECORDS something, i.e. [`Unsettled::any`]: a count above zero, a
/// flag set, or a confirmation measure that failed (`exhaustionUnconfirmed`
/// / `closingLookFailed` `true`, `openAtConfirmation` above zero). A
/// confirmation that passed (`false` / `0`) or was not taken (`null`) records
/// nothing on its own.
///
/// - `frontier_unsettled`: always non-NULL ([`check_record`] refuses one whose
///   block records nothing) — it says WHY the frontier was not exhausted.
/// - any other stop: non-NULL when the run carried an unknown or an unsettling
///   count on the way (dropped action events, failed journey writes, a closing
///   look that did not complete, …) — so the stored row keeps it; the stop
///   word stays the reason. NULL when the block records nothing.
pub(crate) fn stop_detail_column(r: &ExplorationResult) -> Option<Value> {
    if !r.unsettled.any() {
        return None;
    }
    serde_json::to_value(r.unsettled).ok()
}

/// What the database's CHECK on `stop_detail` allows, as the probe read it
/// ([`EXPLORATION_SCHEMA_PROBE_SQL`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopDetailScope {
    /// qontinui-web `journey_04`: on any stop, as a JSON object.
    AnyStop,
    /// qontinui-web `journey_03` (or `journey_04`'s downgrade): only on a
    /// `frontier_unsettled` row. Also what an unreadable probe column reads
    /// as — fail-closed, so the insert never fails on it.
    UnsettledOnly,
}

/// The `stop_detail` value to bind for `r` under `scope`, and whether a
/// block that [`stop_detail_column`] would store was WITHHELD (a database at
/// `journey_03` and a row that is not `frontier_unsettled`).
pub(crate) fn stop_detail_bind(
    r: &ExplorationResult,
    scope: StopDetailScope,
) -> (Option<Value>, bool) {
    let detail = stop_detail_column(r);
    let allowed =
        scope == StopDetailScope::AnyStop || r.stopped_because == StopReason::FrontierUnsettled;
    match detail {
        Some(d) if allowed => (Some(d), false),
        Some(_) => (None, true),
        None => (None, false),
    }
}

/// Does a CHECK definition (as `pg_get_constraintdef` renders it) tie
/// `stop_detail` to `frontier_unsettled`? The predicate
/// [`EXPLORATION_SCHEMA_PROBE_SQL`]'s second column evaluates in SQL, kept
/// here so a test holds it against both migrations' renderings.
///
/// Fail-safe, with a known false positive: ANY CHECK on the table whose
/// definition names both words reads as restricting — journey_03's, but also
/// a future one that, say, REQUIRES the detail on an unsettled row without
/// restricting other stops. While such a CHECK stands, every non-unsettled
/// row's detail is withheld (`written_without_stop_detail`, said in the
/// answer), never sent where it might be refused; a migration that adds one
/// must revisit this predicate, or the withholding never ends.
///
/// The runner's tests hold this Rust predicate against CHECK renderings given
/// as strings, and the probe SQL's text against the clauses it must carry; no
/// runner test executes the probe against a database.
pub(crate) fn check_restricts_stop_detail(definition: &str) -> bool {
    definition.contains("stop_detail") && definition.contains("frontier_unsettled")
}

/// `INSERT` of one run. `$5` / `$6` cast from the RFC 3339 strings the answer
/// carries, so the row holds exactly the times the caller was told;
/// `finished_at` is always sent (the `now()` default is a fallback only).
/// `$15` (`stop_node`) and `$18` (`stop_detail`) bind `Option<Value>`: `None`
/// is SQL NULL, never JSON `null`. A second attempt after one that timed out
/// ([`persist_bounded`]) may find the row already there: that is the row.
pub(crate) const EXPLORATION_INSERT_SQL: &str = r#"INSERT INTO project.journey_explorations
    (run_id, app_id, runner_build_id, runner_instance, started_at, finished_at, start,
     budget_max_actions, budget_max_depth, budget_max_wall_clock_s,
     spent_actions, spent_depth, spent_wall_clock_ms, stopped_because, stop_node,
     edges_added, frontier_remaining_by_reason, stop_detail)
VALUES ($1, $2, $3, $4, $5::text::timestamptz, $6::text::timestamptz, $7::jsonb,
        $8, $9, $10, $11, $12, $13, $14, $15::jsonb, $16, $17::jsonb, $18::jsonb)
ON CONFLICT (run_id) DO NOTHING"#;

/// Parameters [`EXPLORATION_INSERT_SQL`] binds.
pub(crate) const EXPLORATION_INSERT_BINDS: usize = 18;

/// One bound value of [`EXPLORATION_INSERT_SQL`].
pub(crate) type InsertParam = Box<dyn tokio_postgres::types::ToSql + Sync + Send>;

/// The INSERT's binds as `(column, value)`, in the SQL's column order — one
/// list, so a test can hold each column to its own value. `stop_detail` is
/// bound under `scope` ([`stop_detail_bind`]).
pub(crate) fn exploration_insert_params(
    r: &ExplorationResult,
    scope: StopDetailScope,
) -> Vec<(&'static str, InsertParam)> {
    let to_i32 = |n: u32| n as i32;
    let stop_node = r
        .stop_node
        .as_ref()
        .map(|n| serde_json::to_value(n).unwrap_or(Value::Null))
        .filter(|v| v.is_object());
    let remaining = serde_json::to_value(&r.frontier_remaining_by_reason).unwrap_or(json!({}));
    vec![
        ("run_id", Box::new(r.run_id.clone())),
        ("app_id", Box::new(r.app_id.clone())),
        ("runner_build_id", Box::new(r.runner_build_id.clone())),
        ("runner_instance", Box::new(r.runner_instance.clone())),
        ("started_at", Box::new(r.started_at.clone())),
        ("finished_at", Box::new(r.finished_at.clone())),
        ("start", Box::new(r.start.clone())),
        ("budget_max_actions", Box::new(to_i32(r.budget.max_actions))),
        ("budget_max_depth", Box::new(to_i32(r.budget.max_depth))),
        (
            "budget_max_wall_clock_s",
            Box::new(to_i32(r.budget.max_wall_clock_s)),
        ),
        ("spent_actions", Box::new(to_i32(r.spent.actions))),
        ("spent_depth", Box::new(to_i32(r.spent.depth))),
        (
            "spent_wall_clock_ms",
            Box::new(r.spent.wall_clock_ms as i64),
        ),
        ("stopped_because", Box::new(r.stopped_because.as_str())),
        ("stop_node", Box::new(stop_node)),
        ("edges_added", Box::new(to_i32(r.edges_added))),
        ("frontier_remaining_by_reason", Box::new(remaining)),
        ("stop_detail", Box::new(stop_detail_bind(r, scope).0)),
    ]
}

/// Two columns.
///
/// 1. Does the explorations table exist? Schema-qualified, like the ledger
///    probe. It also requires the `stop_detail` column (web
///    `journey_03_explorations_stop_unsettled`): a database at `journey_02`
///    has the table but would refuse every INSERT, so it reads
///    `schema_absent`.
/// 2. Does a CHECK on it still tie `stop_detail` to `frontier_unsettled`
///    (web `journey_03`'s, before `journey_04_explorations_stop_detail_any_stop`
///    relaxed it)? The SQL form of [`check_restricts_stop_detail`]. `true` →
///    [`StopDetailScope::UnsettledOnly`].
pub(crate) const EXPLORATION_SCHEMA_PROBE_SQL: &str =
    "SELECT to_regclass('project.journey_explorations') IS NOT NULL \
     AND EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = 'project' \
     AND table_name = 'journey_explorations' AND column_name = 'stop_detail'), \
     EXISTS (SELECT 1 FROM pg_constraint c \
     WHERE c.conrelid = to_regclass('project.journey_explorations') AND c.contype = 'c' \
     AND pg_get_constraintdef(c.oid) LIKE '%stop_detail%' \
     AND pg_get_constraintdef(c.oid) LIKE '%frontier_unsettled%')";

/// How long one attempt to write the run's row may take, and how many there
/// are: the app stays claimed until the last one ends.
const PERSIST_TIMEOUT: Duration = Duration::from_secs(10);
const PERSIST_ATTEMPTS: u32 = 2;

/// Run `attempt` until it writes the row, says the table is absent, or
/// [`PERSIST_ATTEMPTS`] have failed; each within [`PERSIST_TIMEOUT`], so a
/// stalled database cannot hold the app's claim.
pub(crate) async fn persist_bounded<F, Fut>(mut attempt: F) -> Persistence
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Persistence>,
{
    let mut last = None;
    let mut timed_out = false;
    for _ in 0..PERSIST_ATTEMPTS {
        let p = tokio::time::timeout(PERSIST_TIMEOUT, attempt())
            .await
            .unwrap_or_else(|_| {
                timed_out = true;
                Persistence {
                    state: PersistenceState::WriteFailed,
                    detail: format!(
                        "the database did not answer within {} s",
                        PERSIST_TIMEOUT.as_secs()
                    ),
                }
            });
        if p.state != PersistenceState::WriteFailed {
            return p;
        }
        last = Some(p);
    }
    let mut p = last.expect("PERSIST_ATTEMPTS > 0");
    if timed_out {
        p.detail
            .push_str("; an attempt timed out, so whether the row was written is unknown");
    }
    p
}

pub(super) async fn persist(pg: &crate::database::pg::PgDb, r: &ExplorationResult) -> Persistence {
    if let Err(e) = check_record(r) {
        return Persistence {
            state: PersistenceState::WriteFailed,
            detail: format!("the row violates {e}; not sent"),
        };
    }
    let failed = |detail: String| Persistence {
        state: PersistenceState::WriteFailed,
        detail,
    };
    let conn = match pg.pool().get().await {
        Ok(c) => c,
        Err(e) => return failed(format!("PG pool error: {e}")),
    };
    let scope = match conn.query_one(EXPLORATION_SCHEMA_PROBE_SQL, &[]).await {
        Ok(row) if row.try_get::<_, bool>(0).unwrap_or(false) => {
            // Unreadable → restricting: withholding a value never fails the
            // insert, sending one the CHECK refuses would.
            if row.try_get::<_, bool>(1).unwrap_or(true) {
                StopDetailScope::UnsettledOnly
            } else {
                StopDetailScope::AnyStop
            }
        }
        Ok(_) => {
            return Persistence {
                state: PersistenceState::SchemaAbsent,
                detail: "project.journey_explorations, or its stop_detail column, is missing — \
                         apply qontinui-web migrations journey_02_explorations and \
                         journey_03_explorations_stop_unsettled (an existing embedded DB never \
                         receives new tables; see plan Phase 0 decision 4). The run's EDGES were \
                         written."
                    .into(),
            }
        }
        Err(e) => {
            return failed(crate::database::pg::pg_err(
                "journey explorations probe",
                &e,
            ))
        }
    };
    let withheld = stop_detail_bind(r, scope).1;
    let owned = exploration_insert_params(r, scope);
    if owned.len() != EXPLORATION_INSERT_BINDS {
        return failed(format!(
            "{} binds for {EXPLORATION_INSERT_BINDS} INSERT parameters; not sent",
            owned.len()
        ));
    }
    let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = owned
        .iter()
        .map(|(_, v)| &**v as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    match conn.execute(EXPLORATION_INSERT_SQL, &params).await {
        Ok(_) if withheld => Persistence {
            state: PersistenceState::WrittenWithoutStopDetail,
            detail: format!(
                "one row in project.journey_explorations, WITHOUT its stop_detail: this run \
                 stopped {} and its unsettled block records unknowns, but this database's CHECK \
                 still allows stop_detail only on a frontier_unsettled row — apply qontinui-web \
                 migration journey_04_explorations_stop_detail_any_stop. The block is in this \
                 answer only.",
                r.stopped_because.as_str()
            ),
        },
        Ok(_) => Persistence {
            state: PersistenceState::Written,
            detail: "one row in project.journey_explorations".into(),
        },
        Err(e) => failed(crate::database::pg::pg_err(
            "journey explorations insert",
            &e,
        )),
    }
}

fn clamp_u32(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Assemble the answer. `finished_at` is `started_at` plus the MONOTONIC
/// elapsed time — the same clock, so it is never before `started_at` even if
/// the wall clock steps back mid-run.
pub(crate) fn assemble(
    run_id: String,
    app_id: String,
    request: &ExploreRequest,
    started_at: chrono::DateTime<chrono::Utc>,
    elapsed: Duration,
    outcome: LoopOutcome,
) -> ExplorationResult {
    let fmt =
        |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let finished_at = started_at + chrono::Duration::from_std(elapsed).unwrap_or_default();
    ExplorationResult {
        run_id,
        app_id,
        budget: request.budget,
        spent: ExploreSpent {
            actions: outcome.spent_actions,
            depth: outcome.spent_depth,
            wall_clock_ms: elapsed.as_millis() as u64,
        },
        stopped_because: outcome.stopped_because,
        stop_explanation: outcome.stop_explanation,
        stop_node: outcome.stop_node,
        edges_added: clamp_u32(outcome.edge_events.enqueued),
        affordances_seen: outcome.accounting.seen.len() as u32,
        affordances_activated: outcome.accounting.activated_count(),
        frontier_remaining_by_reason: outcome.accounting.remaining_by_reason(
            outcome.stopped_because,
            &outcome.budget_left,
            &outcome.attempts_finished,
        ),
        not_activated: outcome.not_activated,
        unsettled: outcome.unsettled,
        start: request.start.to_json(),
        started_at: fmt(started_at),
        finished_at: fmt(finished_at),
        runner_build_id: RUNNER_BUILD_ID.to_string(),
        runner_instance: capture::runner_instance(),
        persistence: Persistence {
            state: PersistenceState::WriteFailed,
            detail: "unknown: not yet persisted".into(),
        },
    }
}
