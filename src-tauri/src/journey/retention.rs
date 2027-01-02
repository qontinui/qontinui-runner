//! Runner-side retention of the journey edge ledger.
//!
//! The runner writes edges into its OWN database (normally the embedded
//! Postgres), which qontinui-web's `journey_edge_retention` job can never
//! reach — so retention runs where the rows live (plan Phase 0 decision 2,
//! amended at pre-PR review). Same 90-day window as the web job, same
//! committed-chunk shape: an interrupted pass keeps the chunks it finished.
//!
//! Scheduling reuses the runner's existing periodic-maintenance mechanism —
//! a self-timed loop spawned once from `main.rs` setup beside
//! `session_touched_files` / process-log cleanup — rather than a new
//! scheduler: once shortly after startup, then hourly.
//!
//! Guarded by the same `journey_schema_supported` probe as the writer: an
//! absent table is a skipped pass, reported in `/journey/health` as
//! `lastPruneSkipped`, never as "deleted 0 rows".
//!
//! `project.journey_frontier` needs no retention: its primary key bounds it.
//!
//! ## The template scrub (once per database)
//!
//! Plan `2026-10-09-journey-ledger-stores-a-concrete-url-path-as-a-route-pattern`
//! Phase 1: before D1, `pathnameTemplate` stored whatever an app reported as
//! its route pattern, a CONCRETE path carrying user input included, and a
//! leaked frontier `node_key` never ages out. So the first tick of the loop
//! below runs [`scrub_templates_once`], once per database and only on a runner
//! whose database is its own to scrub ([`DatabaseScope`]). It changes rows
//! older than this process and nothing else, and it cannot be undone:
//! - an EDGE whose from- or to-node has a template is withdrawn (an earlier
//!   withdrawal keeps its columns), and both its nodes lose template and label;
//! - a FRONTIER row whose node has a template, or whose key starts
//!   `unmodelled:/`, is deleted when its key starts `unmodelled:` (the key IS
//!   the path) and redacted otherwise;
//! - an EXPLORATION loses the template and label of a `stop_node` that has a
//!   template, and a start of `unmodelled:` whose key contains a `/` becomes
//!   `unmodelled:unknown`. A `{"url":…}` start is kept: the caller supplied
//!   it. A database without that table skips this part, and the summary says so.
//!
//! Two kinds of row are deliberately left alone:
//! - every row of [`RUNNER_APP_ID`]: its templates and labels are fixed tab ids;
//! - a row with a LABEL and no template. A label may be a slugged path
//!   (`usePageContext({ name: pathname })`) or an ordinary page name, and the
//!   row cannot say which. They are counted and reported in
//!   `lastTemplateScrub`, never changed.
//!
//! The MARKER is a row in the database itself (`project.settings`, key
//! [`TEMPLATE_SCRUB_VERSION`], value = the cutoff as a JSON string), claimed in the SAME
//! transaction as the scrub, so it can never exist without its scrub and needs
//! no database identity. Settings export and import both leave it out, so a
//! backup cannot carry it to an unscrubbed database.
//!
//! WHO scrubs is decided by whether this process's database is SHARED, not by
//! primary-ness ([`database_scope`]). The supervisor gives every secondary it
//! roots a PRIVATE embedded cluster (`QONTINUI_EMBEDDED_PG_DIR=<root>/embedded-pg`,
//! with `DATABASE_URL` / `RUNNER_DATABASE_URL` stripped — qontinui-supervisor
//! `src/process/instance_root.rs`), and no primary ever starts against it, so
//! a primary-only rule would leave that secondary's leaked rows unscrubbed
//! forever. So the scrub runs on the primary AND on a secondary whose database
//! is a confined private cluster (an instance root, an embedded arm, its data
//! root under that instance root). It is refused only for a secondary attached
//! to a database it does not provably own alone — the machine-shared cluster or
//! a `DATABASE_URL`: that runner must not mark a shared database while a pre-D1
//! primary is still writing leaked rows into it, and the primary's own first
//! start on this build is what scrubs it. The marker is what keeps a later start
//! from withdrawing rows a router-asserting build wrote legitimately; the
//! cutoff bounds the one run to rows older than the scrubbing process.
//!
//! The remaining limit, stated: once the owner has claimed the marker, a
//! pre-D1 writer still sharing the database — an older-build secondary, or a
//! last-known-good binary the supervisor falls back to — can still write
//! leaked rows, and nothing scrubs them; the marker says the scrub ran, not
//! that no old build is left. Rebuilding every runner that shares the
//! database is what closes it.
//! It runs on whatever database the runner's `PgDb` is — the embedded cluster
//! or `DATABASE_URL` alike.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{info, warn};

use crate::database::pg::PgDb;
use crate::spec_api::storage::RUNNER_APP_ID;

use super::capture::{journey_schema_supported, SchemaProbe};
use super::health;

/// Days an edge observation is kept (plan Phase 0 decision 2).
pub(crate) const RETENTION_DAYS: i64 = 90;

/// Rows deleted per statement.
pub(crate) const PRUNE_CHUNK_ROWS: i64 = 1000;

/// Upper bound on chunks per pass, so a pass always ends; the next hourly
/// pass continues where it stopped. 10,000 × 1,000 rows is far beyond any
/// measured volume (Phase 0 U5: 11 snapshot-equivalents in 30 days).
pub(crate) const MAX_CHUNKS_PER_PASS: u32 = 10_000;

/// Delay before the startup pass, keeping it off the boot path (the same
/// 30 s its sibling cleanup loops use).
const STARTUP_DELAY: Duration = Duration::from_secs(30);

/// Hourly, like the web job.
const INTERVAL: Duration = Duration::from_secs(3600);

/// The template scrub's version: the key of its marker row in
/// `project.settings` and the `invalidation_token` / `invalidated_by` of every
/// edge it withdraws. Change it only for a NEW scrub: a changed name runs again
/// on every database.
pub(crate) const TEMPLATE_SCRUB_VERSION: &str = "journey-template-scrub-2027-01";

/// The `invalidated_reason` the scrub writes.
pub(crate) const TEMPLATE_SCRUB_REASON: &str = "pathnameTemplate was stored without the router \
     assertion (patternSource: \"router\"), so it may be a concrete URL path; the template and \
     the page label were redacted; plan \
     2026-10-09-journey-ledger-stores-a-concrete-url-path-as-a-route-pattern";

/// Claim the marker row INSIDE the scrub's transaction: `$1` the version key,
/// `$2` the cutoff, stored as a JSON string ([`scrub_marker_value`]): every
/// `project.settings` value is JSON, and `get_all_settings` skips (and the
/// settings export nulls) a row that is not.
/// `ON CONFLICT DO NOTHING ... RETURNING`: zero rows back means another process
/// already claimed it, and the scrub rolls back without touching a row.
/// `project.settings` is the runner's existing key/value table
/// (`queries/settings.sql`), so the marker lives in the database it describes
/// and needs no identity of its own.
pub(crate) const SCRUB_CLAIM_MARKER_SQL: &str = r#"INSERT INTO project.settings (key, value, updated_at)
VALUES ($1, $2, now())
ON CONFLICT (key) DO NOTHING
RETURNING key"#;

/// The marker's `project.settings` value: the cutoff as a JSON string.
pub(crate) fn scrub_marker_value(cutoff: &str) -> String {
    serde_json::Value::String(cutoff.to_string()).to_string()
}

/// The cutoff a marker value records: its JSON string, or the raw text when
/// the value is not one (never treated as "no marker").
pub(crate) fn scrub_marker_cutoff(value: &str) -> String {
    serde_json::from_str::<String>(value).unwrap_or_else(|_| value.to_string())
}

/// Is the marker store present, and is the marker already in it?
pub(crate) const SCRUB_MARKER_STORE_SQL: &str =
    "SELECT to_regclass('project.settings') IS NOT NULL";
pub(crate) const SCRUB_MARKER_READ_SQL: &str = "SELECT value FROM project.settings WHERE key = $1";

/// Withdraw and redact every edge observed before `$4` with a template in
/// either node, except those of app `$5`. A row still LIVE gets the withdrawal
/// columns (`$1` reason, `$2` invalidated_by, `$3` token); one already withdrawn
/// keeps its own. Every right-hand side reads the row as it was before this
/// update. `jsonb_set(…, false)` touches only a key the node has, and on a
/// SQL-NULL `to_node` it is NULL, which keeps the `to_node_unobserved` rule.
pub(crate) const SCRUB_EDGES_SQL: &str = r#"UPDATE project.journey_edge_observations
   SET invalidated_at = COALESCE(invalidated_at, now()),
       invalidated_reason = CASE WHEN invalidated_at IS NULL THEN $1 ELSE invalidated_reason END,
       invalidated_by = CASE WHEN invalidated_at IS NULL THEN $2 ELSE invalidated_by END,
       invalidation_token = CASE WHEN invalidated_at IS NULL THEN $3 ELSE invalidation_token END,
       from_node = jsonb_set(jsonb_set(from_node, '{pathnameTemplate}', 'null'::jsonb, false),
                             '{pageLabel}', 'null'::jsonb, false),
       to_node = jsonb_set(jsonb_set(to_node, '{pathnameTemplate}', 'null'::jsonb, false),
                           '{pageLabel}', 'null'::jsonb, false)
 WHERE observed_at < $4::text::timestamptz
   AND app_id <> $5
   AND (from_node->>'pathnameTemplate' IS NOT NULL
        OR to_node->>'pathnameTemplate' IS NOT NULL)"#;

/// Delete the frontier rows whose KEY carries the path: unmodelled, with a
/// template in the node or a key that starts `unmodelled:/`. `$1` is how many
/// seconds ago this process started ([`ScrubStart::elapsed_secs`]): `last_seen_at`
/// is the database's clock, so the cutoff is too. `$2` is the app left alone.
pub(crate) const SCRUB_DELETE_FRONTIER_SQL: &str = r#"DELETE FROM project.journey_frontier
 WHERE last_seen_at < now() - make_interval(secs => $1::double precision)
   AND app_id <> $2
   AND node_key LIKE 'unmodelled:%'
   AND (node->>'pathnameTemplate' IS NOT NULL OR node_key LIKE 'unmodelled:/%')"#;

/// Redact the template and label inside the modelled frontier rows that have a
/// template: their key is `spec#states`, so the row can stay. Binds as
/// [`SCRUB_DELETE_FRONTIER_SQL`].
pub(crate) const SCRUB_REDACT_FRONTIER_SQL: &str = r#"UPDATE project.journey_frontier
   SET node = jsonb_set(jsonb_set(node, '{pathnameTemplate}', 'null'::jsonb, false),
                        '{pageLabel}', 'null'::jsonb, false)
 WHERE last_seen_at < now() - make_interval(secs => $1::double precision)
   AND app_id <> $2
   AND node_key NOT LIKE 'unmodelled:%'
   AND node->>'pathnameTemplate' IS NOT NULL"#;

/// An embedded database made before qontinui-web `journey_02_explorations` may
/// not have the table.
pub(crate) const SCRUB_HAS_EXPLORATIONS_SQL: &str =
    "SELECT to_regclass('project.journey_explorations') IS NOT NULL";

/// Redact the explorations started before `$1` (the runner's clock wrote
/// `started_at`), except those of app `$2`: a `stop_node` with a template, and a
/// start node whose key has a slash: a label is a slug and never has one.
pub(crate) const SCRUB_EXPLORATIONS_SQL: &str = r#"UPDATE project.journey_explorations
   SET stop_node = CASE WHEN stop_node->>'pathnameTemplate' IS NOT NULL
                        THEN jsonb_set(jsonb_set(stop_node, '{pathnameTemplate}', 'null'::jsonb, false),
                                       '{pageLabel}', 'null'::jsonb, false)
                        ELSE stop_node END,
       start = CASE WHEN start->>'node' LIKE 'unmodelled:%/%'
                    THEN '{"node": "unmodelled:unknown"}'::jsonb
                    ELSE start END
 WHERE started_at < $1::text::timestamptz
   AND app_id <> $2
   AND (stop_node->>'pathnameTemplate' IS NOT NULL
        OR start->>'node' LIKE 'unmodelled:%/%')"#;

/// Edges older than `$1` with a label and no template in either node, except
/// those of app `$2`: counted, never changed.
pub(crate) const SCRUB_COUNT_LABEL_EDGES_SQL: &str = r#"SELECT count(*)
  FROM project.journey_edge_observations
 WHERE observed_at < $1::text::timestamptz
   AND app_id <> $2
   AND from_node->>'pathnameTemplate' IS NULL
   AND to_node->>'pathnameTemplate' IS NULL
   AND (from_node->>'pageLabel' IS NOT NULL OR to_node->>'pageLabel' IS NOT NULL)"#;

/// The frontier's label-only rows. Binds as [`SCRUB_DELETE_FRONTIER_SQL`].
pub(crate) const SCRUB_COUNT_LABEL_FRONTIER_SQL: &str = r#"SELECT count(*)
  FROM project.journey_frontier
 WHERE last_seen_at < now() - make_interval(secs => $1::double precision)
   AND app_id <> $2
   AND node->>'pathnameTemplate' IS NULL
   AND node->>'pageLabel' IS NOT NULL"#;

/// When this process started: no row it wrote is older.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScrubStart {
    at: chrono::DateTime<chrono::Utc>,
    mono: Instant,
}

impl ScrubStart {
    pub(crate) fn now() -> Self {
        Self {
            at: chrono::Utc::now(),
            mono: Instant::now(),
        }
    }

    /// The cutoff for columns this runner's clock writes. The EARLIER of the
    /// recorded start and the start the clock implies now: after a fast clock
    /// is corrected, this process writes rows dated before its recorded start.
    pub(crate) fn cutoff(&self) -> String {
        let implied = chrono::Duration::from_std(self.mono.elapsed())
            .ok()
            .and_then(|e| chrono::Utc::now().checked_sub_signed(e))
            .unwrap_or(self.at);
        self.at
            .min(implied)
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
    }

    /// Seconds since the start. The LARGER of the two clocks, because a longer
    /// elapsed time scrubs less: the monotonic one stops while a machine sleeps,
    /// and the wall clock can be stepped back.
    pub(crate) fn elapsed_secs(&self) -> f64 {
        let wall = (chrono::Utc::now() - self.at).to_std().unwrap_or_default();
        self.mono.elapsed().max(wall).as_secs_f64()
    }
}

static PROCESS_START: std::sync::OnceLock<ScrubStart> = std::sync::OnceLock::new();

/// Record the process start for the scrub's cutoffs. `main` calls it before
/// anything can write a journey row: the API server answers well before the
/// retention loop is spawned, and a row written in between is this build's.
pub(crate) fn mark_process_start() {
    let _ = PROCESS_START.set(ScrubStart::now());
}

/// What one scrub run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScrubOutcome {
    pub edges_scrubbed: u64,
    pub frontier_deleted: u64,
    pub frontier_redacted: u64,
    /// `None`: this database has no `project.journey_explorations`.
    pub explorations_redacted: Option<u64>,
    /// Label-only rows, left in place.
    pub label_only_edges: i64,
    pub label_only_frontier: i64,
}

impl ScrubOutcome {
    /// The `/journey/health` line. It names no value a row held.
    fn summary(&self, cutoff: &str) -> String {
        let explorations = match self.explorations_redacted {
            Some(n) => format!("redacted {n} exploration(s)"),
            None => "skipped explorations (project.journey_explorations is absent)".to_string(),
        };
        format!(
            "applied to rows before {cutoff}: redacted {} edge(s) (live ones withdrawn), deleted \
             {} and redacted {} frontier row(s), {explorations}; unverifiable, left in place: {} \
             edge(s) and {} frontier row(s) with a page label and no template",
            self.edges_scrubbed,
            self.frontier_deleted,
            self.frontier_redacted,
            self.label_only_edges,
            self.label_only_frontier
        )
    }
}

/// Claim the marker and run every scrub statement in ONE transaction, so a
/// database never holds a marker without its scrub (or a scrub without its
/// marker). `Ok(None)`: the marker was already claimed — nothing was touched.
pub(crate) async fn run_scrub_statements(
    conn: &mut deadpool_postgres::Object,
    start: &ScrubStart,
) -> Result<Option<ScrubOutcome>, String> {
    let err = |e: tokio_postgres::Error| crate::database::pg::pg_err("journey template scrub", &e);
    let cutoff = start.cutoff();
    let tx = conn.transaction().await.map_err(err)?;
    let claimed = tx
        .query(
            SCRUB_CLAIM_MARKER_SQL,
            &[&TEMPLATE_SCRUB_VERSION, &scrub_marker_value(&cutoff)],
        )
        .await
        .map_err(err)?;
    if claimed.is_empty() {
        tx.rollback().await.map_err(err)?;
        return Ok(None);
    }
    // Measured after the transaction began, which is when its `now()` is fixed,
    // so `now() - elapsed` is never later than the start.
    let elapsed = start.elapsed_secs();
    let edges_scrubbed = tx
        .execute(
            SCRUB_EDGES_SQL,
            &[
                &TEMPLATE_SCRUB_REASON,
                &TEMPLATE_SCRUB_VERSION,
                &TEMPLATE_SCRUB_VERSION,
                &cutoff,
                &RUNNER_APP_ID,
            ],
        )
        .await
        .map_err(err)?;
    let frontier_deleted = tx
        .execute(SCRUB_DELETE_FRONTIER_SQL, &[&elapsed, &RUNNER_APP_ID])
        .await
        .map_err(err)?;
    let frontier_redacted = tx
        .execute(SCRUB_REDACT_FRONTIER_SQL, &[&elapsed, &RUNNER_APP_ID])
        .await
        .map_err(err)?;
    let has_explorations: bool = tx
        .query_one(SCRUB_HAS_EXPLORATIONS_SQL, &[])
        .await
        .and_then(|row| row.try_get(0))
        .map_err(err)?;
    let explorations_redacted = if has_explorations {
        let n = tx
            .execute(SCRUB_EXPLORATIONS_SQL, &[&cutoff, &RUNNER_APP_ID])
            .await
            .map_err(err)?;
        Some(n)
    } else {
        None
    };
    let label_only_edges: i64 = tx
        .query_one(SCRUB_COUNT_LABEL_EDGES_SQL, &[&cutoff, &RUNNER_APP_ID])
        .await
        .and_then(|row| row.try_get(0))
        .map_err(err)?;
    let label_only_frontier: i64 = tx
        .query_one(SCRUB_COUNT_LABEL_FRONTIER_SQL, &[&elapsed, &RUNNER_APP_ID])
        .await
        .and_then(|row| row.try_get(0))
        .map_err(err)?;
    tx.commit().await.map_err(err)?;
    Ok(Some(ScrubOutcome {
        edges_scrubbed,
        frontier_deleted,
        frontier_redacted,
        explorations_redacted,
        label_only_edges,
        label_only_frontier,
    }))
}

/// Whether this process's database is its own to scrub. See the module doc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DatabaseScope {
    /// This runner owns the shared root state (the primary): it scrubs
    /// whichever database it runs on.
    Owner,
    /// A secondary confined to a PRIVATE embedded cluster under its own
    /// instance root: nobody else writes there, so it scrubs.
    PrivateCluster,
    /// A secondary on a database it cannot prove is its alone (the
    /// machine-shared cluster, a `DATABASE_URL`, an unresolved arm). Refused:
    /// the owner scrubs a shared database.
    SharedSecondary(String),
}

/// The process facts [`database_scope`] decides from — gathered by
/// [`ScopeInputs::current`] at the call site, injected in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeInputs {
    /// [`crate::instance::owns_shared_root_state`].
    pub owns_shared_root_state: bool,
    /// `QONTINUI_INSTANCE_ROOT`, when set.
    pub instance_root: Option<std::path::PathBuf>,
    /// The database arm this process actually took.
    pub db_arm: crate::embedded_pg::DbArm,
    /// The embedded data root actually handed to the bootstrap (`None` off
    /// the embedded arms).
    pub embedded_data_root: Option<std::path::PathBuf>,
}

impl ScopeInputs {
    /// This process's facts: the same globals `/health` reports.
    pub(crate) fn current() -> Self {
        Self {
            owns_shared_root_state: crate::instance::owns_shared_root_state(),
            instance_root: crate::instance::instance_root(),
            db_arm: crate::embedded_pg::db_arm(),
            embedded_data_root: crate::embedded_pg::embedded_data_root()
                .map(std::path::PathBuf::from),
        }
    }
}

/// Decide [`DatabaseScope`]. A secondary scrubs only when EVERY fact proves a
/// private cluster: an instance root, an embedded arm (so no `DATABASE_URL`
/// was taken), and a data root lexically under that root with no `..`.
pub(crate) fn database_scope(i: &ScopeInputs) -> DatabaseScope {
    use crate::embedded_pg::DbArm;
    if i.owns_shared_root_state {
        return DatabaseScope::Owner;
    }
    let Some(root) = i.instance_root.as_deref() else {
        return DatabaseScope::SharedSecondary(
            "no instance root, so its database may be the machine-shared one".to_string(),
        );
    };
    if !matches!(i.db_arm, DbArm::EmbeddedOwned | DbArm::EmbeddedAttached) {
        return DatabaseScope::SharedSecondary(format!(
            "database arm is {}, not a private embedded cluster",
            i.db_arm.as_str()
        ));
    }
    let Some(data) = i.embedded_data_root.as_deref() else {
        return DatabaseScope::SharedSecondary("embedded data root not recorded".to_string());
    };
    let escapes = data
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    if escapes || !data.starts_with(root) {
        return DatabaseScope::SharedSecondary(format!(
            "embedded data root {} is not under instance root {}",
            data.display(),
            root.display()
        ));
    }
    DatabaseScope::PrivateCluster
}

/// What the scrub should do, decided from what was observed. Pure, so every
/// arm is tested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScrubDecision {
    /// A secondary on a database it does not provably own alone: the owner
    /// (the primary) scrubs and claims the marker there, so its first start on
    /// this build always scrubs what a pre-D1 primary wrote. Settled.
    SharedDatabase(String),
    /// The journey tables do not exist: nothing can have leaked. Settled.
    SchemaAbsent(String),
    /// The database could not be asked; retried next tick.
    Retry(String),
    /// No marker store (`project.settings`) — running unmarked would re-run
    /// on every start and withdraw rows a router-asserting build wrote. Settled.
    NoMarkerStore,
    /// The marker is already claimed in this database. Settled.
    AlreadyApplied(String),
    /// Scrub now, claiming the marker in the same transaction.
    Run,
}

impl ScrubDecision {
    /// Whether this process should stop trying.
    pub(crate) fn settles(&self) -> bool {
        !matches!(self, ScrubDecision::Retry(_) | ScrubDecision::Run)
    }
}

/// The observations the decision is made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScrubObservation {
    pub scope: DatabaseScope,
    /// `None` = not asked (an earlier arm decided).
    pub schema: Option<SchemaProbe>,
    /// `None` = not asked; `Some(Err)` = the read failed.
    pub marker_store: Option<Result<bool, String>>,
    /// `None` = not asked; `Some(Ok(None))` = no marker row.
    pub marker: Option<Result<Option<String>, String>>,
}

pub(crate) fn scrub_decision(obs: &ScrubObservation) -> ScrubDecision {
    if let DatabaseScope::SharedSecondary(why) = &obs.scope {
        return ScrubDecision::SharedDatabase(why.clone());
    }
    match &obs.schema {
        None => return ScrubDecision::Retry("journey schema not probed".to_string()),
        Some(SchemaProbe::Present) => {}
        Some(SchemaProbe::Absent { missing }) => {
            return ScrubDecision::SchemaAbsent(missing.join(", "))
        }
        Some(SchemaProbe::Failed { error }) => {
            return ScrubDecision::Retry(format!("schema probe failed: {error}"))
        }
    }
    match &obs.marker_store {
        None => return ScrubDecision::Retry("marker store not probed".to_string()),
        Some(Err(e)) => return ScrubDecision::Retry(format!("marker store probe failed: {e}")),
        Some(Ok(false)) => return ScrubDecision::NoMarkerStore,
        Some(Ok(true)) => {}
    }
    match &obs.marker {
        None => ScrubDecision::Retry("marker not read".to_string()),
        Some(Err(e)) => ScrubDecision::Retry(format!("marker read failed: {e}")),
        Some(Ok(Some(cutoff))) => ScrubDecision::AlreadyApplied(cutoff.clone()),
        Some(Ok(None)) => ScrubDecision::Run,
    }
}

/// The health line for a decision that did not run the scrub.
fn decision_summary(d: &ScrubDecision) -> String {
    match d {
        ScrubDecision::SharedDatabase(why) => format!(
            "not run: this secondary's database may be shared ({why}); the owning (primary) \
             instance scrubs it"
        ),
        ScrubDecision::SchemaAbsent(m) => {
            format!("not needed: journey schema absent (missing: {m})")
        }
        ScrubDecision::Retry(why) => format!("not run (retried next tick): {why}"),
        ScrubDecision::NoMarkerStore => {
            "not run: project.settings is absent, so the scrub's marker cannot be kept".to_string()
        }
        ScrubDecision::AlreadyApplied(cutoff) => {
            format!("already applied to this database (rows before {cutoff})")
        }
        ScrubDecision::Run => "running".to_string(),
    }
}

/// Set once the scrub has settled in this process.
static TEMPLATE_SCRUB_SETTLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Gather what [`scrub_decision`] needs, asking the database only as far as
/// the decision requires.
async fn observe_for_scrub(
    conn: &deadpool_postgres::Object,
    scope: DatabaseScope,
) -> ScrubObservation {
    let mut obs = ScrubObservation {
        scope,
        schema: None,
        marker_store: None,
        marker: None,
    };
    let probe = journey_schema_supported(conn).await;
    let present = probe == SchemaProbe::Present;
    obs.schema = Some(probe);
    if !present {
        return obs;
    }
    let store = conn
        .query_one(SCRUB_MARKER_STORE_SQL, &[])
        .await
        .map(|row| row.try_get::<_, bool>(0).unwrap_or(false))
        .map_err(|e| crate::database::pg::pg_err("scrub marker store", &e));
    let has_store = matches!(store, Ok(true));
    obs.marker_store = Some(store);
    if !has_store {
        return obs;
    }
    obs.marker = Some(
        conn.query_opt(SCRUB_MARKER_READ_SQL, &[&TEMPLATE_SCRUB_VERSION])
            .await
            .map(|row| {
                row.and_then(|r| r.try_get::<_, String>(0).ok())
                    .map(|v| scrub_marker_cutoff(&v))
            })
            .map_err(|e| crate::database::pg::pg_err("scrub marker", &e)),
    );
    obs
}

/// The template scrub, at most once per database (see the module doc).
/// `start` is when this process started: no row this build
/// wrote is older. Every outcome is reported to `/journey/health`; a
/// pass that could not run is retried on the next tick.
pub(crate) async fn scrub_templates_once(pg: &PgDb, start: &ScrubStart) {
    use std::sync::atomic::Ordering;
    if TEMPLATE_SCRUB_SETTLED.load(Ordering::Acquire) {
        return;
    }
    let pass = scrub_pass(pg, start, &ScopeInputs::current()).await;
    health::record_template_scrub(pass.summary);
    if pass.settled {
        TEMPLATE_SCRUB_SETTLED.store(true, Ordering::Release);
    }
}

/// What one [`scrub_pass`] did: the `/journey/health` line, and whether this
/// process should stop trying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScrubPass {
    pub summary: String,
    pub settled: bool,
}

/// One scrub attempt, deciding WHO scrubs from `inputs` before the database is
/// touched: a secondary on a possibly-shared database settles without
/// acquiring a connection.
pub(crate) async fn scrub_pass(pg: &PgDb, start: &ScrubStart, inputs: &ScopeInputs) -> ScrubPass {
    let scope = database_scope(inputs);
    if let DatabaseScope::SharedSecondary(why) = &scope {
        let decision = ScrubDecision::SharedDatabase(why.clone());
        return ScrubPass {
            summary: decision_summary(&decision),
            settled: decision.settles(),
        };
    }
    let mut conn = match pg.pool().get().await {
        Ok(c) => c,
        Err(e) => {
            return ScrubPass {
                summary: format!("not run (retried next tick): PG pool error: {e}"),
                settled: false,
            }
        }
    };
    let decision = scrub_decision(&observe_for_scrub(&conn, scope).await);
    if decision != ScrubDecision::Run {
        return ScrubPass {
            summary: decision_summary(&decision),
            settled: decision.settles(),
        };
    }
    match run_scrub_statements(&mut conn, start).await {
        Ok(Some(out)) => {
            let summary = out.summary(&start.cutoff());
            info!("journey template scrub: {summary}");
            ScrubPass {
                summary,
                settled: true,
            }
        }
        Ok(None) => ScrubPass {
            summary: "already applied to this database (claimed concurrently)".to_string(),
            settled: true,
        },
        Err(e) => {
            warn!("journey template scrub failed (retried next tick): {e}");
            ScrubPass {
                summary: format!("failed (retried next tick): {e}"),
                settled: false,
            }
        }
    }
}

/// One bounded chunk of expired rows. The cutoff is bound once per pass, so
/// rows that expire while a pass runs wait for the next one.
pub(crate) const PRUNE_CHUNK_SQL: &str = r#"DELETE FROM project.journey_edge_observations
 WHERE id IN (
    SELECT id FROM project.journey_edge_observations
     WHERE observed_at < $1::text::timestamptz
     LIMIT $2
 )"#;

/// Drive `delete_chunk` until a chunk comes back short, an error occurs, or
/// [`MAX_CHUNKS_PER_PASS`] chunks have run. Returns the rows deleted and the
/// error that stopped the pass, if any — rows deleted before an error are
/// still reported (each chunk commits on its own).
pub(crate) async fn prune_in_chunks<F, Fut>(
    chunk_rows: u64,
    mut delete_chunk: F,
) -> (u64, Option<String>)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<u64, String>>,
{
    let mut deleted = 0u64;
    for _ in 0..MAX_CHUNKS_PER_PASS {
        match delete_chunk().await {
            Ok(n) => {
                deleted += n;
                if n < chunk_rows {
                    return (deleted, None);
                }
            }
            Err(e) => return (deleted, Some(e)),
        }
    }
    (deleted, None)
}

/// One retention pass against the runner's database.
pub(crate) async fn prune_once(pg: &PgDb) {
    let conn = match pg.pool().get().await {
        Ok(c) => c,
        Err(e) => {
            health::record_prune_skipped(format!("PG pool error: {e}"), 0);
            return;
        }
    };
    let probe = journey_schema_supported(&conn).await;
    match probe {
        SchemaProbe::Present => {}
        SchemaProbe::Absent { missing } => {
            health::record_prune_skipped(
                format!("schema absent (missing: {})", missing.join(", ")),
                0,
            );
            return;
        }
        SchemaProbe::Failed { error } => {
            health::record_prune_skipped(format!("schema probe failed: {error}"), 0);
            return;
        }
    }
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(RETENTION_DAYS))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let conn = &conn;
    let cutoff = &cutoff;
    let (deleted, error) = prune_in_chunks(PRUNE_CHUNK_ROWS as u64, || async move {
        let params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] = [cutoff, &PRUNE_CHUNK_ROWS];
        conn.execute(PRUNE_CHUNK_SQL, &params)
            .await
            .map_err(|e| crate::database::pg::pg_err("journey edge retention", &e))
    })
    .await;
    match error {
        None => {
            if deleted > 0 {
                info!(
                    "journey_edge_retention: deleted {} edge observation(s) older than {} days",
                    deleted, RETENTION_DAYS
                );
            }
            health::record_prune(deleted);
        }
        Some(e) => {
            warn!(
                "journey_edge_retention: pass stopped after deleting {} row(s): {}",
                deleted, e
            );
            health::record_prune_skipped(format!("pass failed: {e}"), deleted);
        }
    }
}

/// The retention loop: once shortly after startup, then hourly, for the life
/// of the process. Errors are recorded and the cadence kept.
pub async fn run_journey_edge_retention_loop(pg: Arc<PgDb>) {
    info!(
        "journey_edge_retention_loop_started: interval_secs={}, retention_days={}",
        INTERVAL.as_secs(),
        RETENTION_DAYS
    );
    let scrub_start = PROCESS_START.get().copied();
    if scrub_start.is_none() {
        let why = "not run: the process start was not recorded";
        warn!("journey template scrub {why}");
        health::record_template_scrub(why.to_string());
    }
    tokio::time::sleep(STARTUP_DELAY).await;
    loop {
        if let Some(start) = &scrub_start {
            scrub_templates_once(&pg, start).await;
        }
        prune_once(&pg).await;
        // The same tick sweeps pending edges older than the TTL, so an
        // action no snapshot ever followed still lands as to_node_unobserved.
        super::capture::enqueue_edge_observation(
            Arc::clone(&pg),
            super::capture::JourneyEvent::Sweep,
        );
        tokio::time::sleep(INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    async fn drive(results: Vec<Result<u64, String>>, chunk: u64) -> (u64, Option<String>, usize) {
        let queue = Mutex::new(std::collections::VecDeque::from(results));
        let calls = Mutex::new(0usize);
        let (deleted, err) = prune_in_chunks(chunk, || {
            *calls.lock().unwrap() += 1;
            let next = queue.lock().unwrap().pop_front().unwrap_or(Ok(0));
            async move { next }
        })
        .await;
        let n = *calls.lock().unwrap();
        (deleted, err, n)
    }

    #[tokio::test]
    async fn full_chunks_continue_until_a_short_one() {
        let (deleted, err, calls) = drive(vec![Ok(1000), Ok(1000), Ok(3)], 1000).await;
        assert_eq!((deleted, err, calls), (2003, None, 3));
    }

    #[tokio::test]
    async fn an_empty_table_is_one_statement() {
        let (deleted, err, calls) = drive(vec![Ok(0)], 1000).await;
        assert_eq!((deleted, err, calls), (0, None, 1));
    }

    #[tokio::test]
    async fn an_exact_multiple_ends_on_the_empty_chunk() {
        let (deleted, err, calls) = drive(vec![Ok(1000), Ok(0)], 1000).await;
        assert_eq!((deleted, err, calls), (1000, None, 2));
    }

    #[tokio::test]
    async fn an_error_stops_the_pass_and_keeps_the_count() {
        let (deleted, err, calls) = drive(vec![Ok(1000), Err("boom".into()), Ok(5)], 1000).await;
        assert_eq!(
            deleted, 1000,
            "committed chunks before the error still count"
        );
        assert_eq!(err.as_deref(), Some("boom"));
        assert_eq!(calls, 2);
    }

    #[tokio::test]
    async fn a_pass_is_bounded() {
        let calls = Mutex::new(0u32);
        let (deleted, err) = prune_in_chunks(1, || {
            *calls.lock().unwrap() += 1;
            async { Ok(1) }
        })
        .await;
        assert_eq!(*calls.lock().unwrap(), MAX_CHUNKS_PER_PASS);
        assert_eq!(deleted, u64::from(MAX_CHUNKS_PER_PASS));
        assert_eq!(err, None);
    }

    // ---- the template scrub ---------------------------------------------------

    /// Every statement that can change or count a row is bounded in time and
    /// leaves the runner's own rows alone.
    #[test]
    fn every_scrub_statement_is_bounded_and_exempts_the_runners_own_rows() {
        for (sql, bound, app) in [
            (SCRUB_EDGES_SQL, "observed_at < $4", "app_id <> $5"),
            (
                SCRUB_DELETE_FRONTIER_SQL,
                "last_seen_at < now()",
                "app_id <> $2",
            ),
            (
                SCRUB_REDACT_FRONTIER_SQL,
                "last_seen_at < now()",
                "app_id <> $2",
            ),
            (SCRUB_EXPLORATIONS_SQL, "started_at < $1", "app_id <> $2"),
            (
                SCRUB_COUNT_LABEL_EDGES_SQL,
                "observed_at < $1",
                "app_id <> $2",
            ),
            (
                SCRUB_COUNT_LABEL_FRONTIER_SQL,
                "last_seen_at < now()",
                "app_id <> $2",
            ),
        ] {
            assert!(sql.contains(bound), "unbounded: {sql}");
            assert!(sql.contains(app), "the runner's rows are exempt: {sql}");
        }
        assert_eq!(TEMPLATE_SCRUB_VERSION, "journey-template-scrub-2027-01");
    }

    /// The frontier cutoff only ever errs towards scrubbing less.
    #[test]
    fn the_elapsed_time_is_the_larger_of_the_two_clocks() {
        let ago = |secs| ScrubStart {
            at: chrono::Utc::now() - chrono::Duration::seconds(secs),
            mono: Instant::now(),
        };
        // The machine slept: the monotonic clock missed it.
        assert!(ago(600).elapsed_secs() >= 600.0);
        // The wall clock was stepped back: never negative.
        assert!(ago(-600).elapsed_secs() >= 0.0);
    }

    /// The edge cutoff errs the same way, whichever clock was wrong.
    #[test]
    fn the_cutoff_is_the_earlier_start() {
        let cutoff = |offset| {
            let at = chrono::Utc::now() + chrono::Duration::seconds(offset);
            let start = ScrubStart {
                at,
                mono: Instant::now(),
            };
            let cut = chrono::DateTime::parse_from_rfc3339(&start.cutoff()).unwrap();
            (at, cut.with_timezone(&chrono::Utc))
        };
        // The clock ran 10 min fast at the start and was corrected since.
        let (at, cut) = cutoff(600);
        assert!(cut < at - chrono::Duration::seconds(590), "{cut} vs {at}");
        // The machine slept 10 min: the recorded start stands.
        let (at, cut) = cutoff(-600);
        assert!((at - cut).num_milliseconds().abs() < 1, "{cut} vs {at}");
    }

    /// The API server can write journey rows long before the loop is spawned.
    #[test]
    fn main_records_the_process_start_before_it_runs_the_app() {
        let main = include_str!("../main.rs");
        let (_, body) = main.split_once("\nfn main() {").expect("main");
        let mark = body
            .find("journey::retention::mark_process_start();")
            .expect("main records the start");
        assert!(mark < body.find("run_app(").expect("main runs the app"));
    }

    #[test]
    fn the_summary_says_what_was_left_and_what_was_skipped() {
        let mut out = ScrubOutcome {
            edges_scrubbed: 1,
            frontier_deleted: 2,
            frontier_redacted: 3,
            explorations_redacted: Some(4),
            label_only_edges: 5,
            label_only_frontier: 6,
        };
        let said = out.summary("T");
        assert!(said.contains("redacted 4 exploration(s)"), "{said}");
        assert!(
            said.contains("unverifiable, left in place: 5 edge(s) and 6 frontier row(s)"),
            "{said}"
        );
        out.explorations_redacted = None;
        assert!(out.summary("T").contains("skipped explorations"));
    }

    #[test]
    fn the_marker_value_is_json_like_every_settings_value() {
        let v = scrub_marker_value("2026-10-10T00:00:00.000000Z");
        assert_eq!(v, "\"2026-10-10T00:00:00.000000Z\"");
        assert!(serde_json::from_str::<serde_json::Value>(&v).is_ok());
        assert_eq!(scrub_marker_cutoff(&v), "2026-10-10T00:00:00.000000Z");
        assert_eq!(scrub_marker_cutoff("not-json"), "not-json");
    }

    #[test]
    fn the_marker_is_claimed_in_the_database_without_overwriting() {
        assert!(SCRUB_CLAIM_MARKER_SQL.starts_with("INSERT INTO project.settings"));
        assert!(SCRUB_CLAIM_MARKER_SQL.contains("ON CONFLICT (key) DO NOTHING"));
        assert!(SCRUB_CLAIM_MARKER_SQL.contains("RETURNING key"));
        assert!(SCRUB_MARKER_STORE_SQL.contains("to_regclass('project.settings')"));
        assert!(SCRUB_MARKER_READ_SQL.contains("WHERE key = $1"));
    }

    fn observed(
        owns: bool,
        schema: Option<SchemaProbe>,
        store: Option<Result<bool, String>>,
        marker: Option<Result<Option<String>, String>>,
    ) -> ScrubObservation {
        ScrubObservation {
            scope: if owns {
                DatabaseScope::Owner
            } else {
                DatabaseScope::SharedSecondary("test".into())
            },
            schema,
            marker_store: store,
            marker,
        }
    }

    #[test]
    fn a_secondary_on_a_shared_database_never_scrubs_or_claims_the_marker() {
        // A temp runner on a shared database, marker absent: it must not
        // scrub (and so cannot claim the marker) while a pre-D1 primary may
        // still be writing leaked rows.
        let d = scrub_decision(&observed(
            false,
            Some(SchemaProbe::Present),
            Some(Ok(true)),
            Some(Ok(None)),
        ));
        assert_eq!(d, ScrubDecision::SharedDatabase("test".into()));
        assert!(d.settles());
        // A private-cluster secondary with the marker absent scrubs.
        let mut private = observed(
            true,
            Some(SchemaProbe::Present),
            Some(Ok(true)),
            Some(Ok(None)),
        );
        private.scope = DatabaseScope::PrivateCluster;
        assert_eq!(scrub_decision(&private), ScrubDecision::Run);
    }

    // ---- who scrubs: the database's scope, not primary-ness -------------------

    use crate::embedded_pg::DbArm;
    use std::path::PathBuf;

    /// The facts of a runner the supervisor spawned under an instance root
    /// (qontinui-supervisor `src/process/instance_root.rs`): named, so not the
    /// owner; `QONTINUI_EMBEDDED_PG_DIR=<root>/embedded-pg`; DATABASE_URL
    /// stripped, so the embedded arm.
    fn supervisor_secondary(arm: DbArm) -> ScopeInputs {
        ScopeInputs {
            owns_shared_root_state: false,
            instance_root: Some(PathBuf::from("/srv/q/instances/temp-7")),
            db_arm: arm,
            embedded_data_root: Some(PathBuf::from("/srv/q/instances/temp-7/embedded-pg")),
        }
    }

    #[test]
    fn a_supervisor_rooted_secondary_owns_its_private_cluster() {
        for arm in [DbArm::EmbeddedOwned, DbArm::EmbeddedAttached] {
            assert_eq!(
                database_scope(&supervisor_secondary(arm)),
                DatabaseScope::PrivateCluster
            );
        }
    }

    #[test]
    fn the_primary_owns_its_database_whatever_the_arm() {
        for arm in [
            DbArm::External,
            DbArm::EmbeddedOwned,
            DbArm::EmbeddedAttached,
        ] {
            let mut i = supervisor_secondary(arm);
            i.owns_shared_root_state = true;
            i.instance_root = None;
            assert_eq!(database_scope(&i), DatabaseScope::Owner);
        }
    }

    #[test]
    fn a_secondary_that_cannot_prove_a_private_cluster_is_refused() {
        // Attached to the machine-shared cluster: no instance root.
        let shared = ScopeInputs {
            owns_shared_root_state: false,
            instance_root: None,
            db_arm: DbArm::EmbeddedAttached,
            embedded_data_root: Some(PathBuf::from("/home/u/.local/share/x/embedded-pg")),
        };
        // A DATABASE_URL passed back in through extra_env: external arm.
        let external = supervisor_secondary(DbArm::External);
        // An unresolved or degraded arm.
        let unknown = supervisor_secondary(DbArm::Unknown);
        let degraded = supervisor_secondary(DbArm::Degraded);
        // A data root outside the instance root (the machine-shared default).
        let mut outside = supervisor_secondary(DbArm::EmbeddedAttached);
        outside.embedded_data_root = Some(PathBuf::from("/home/u/.local/share/x/embedded-pg"));
        // A data root that climbs out of the instance root.
        let mut climbs = supervisor_secondary(DbArm::EmbeddedOwned);
        climbs.embedded_data_root = Some(PathBuf::from("/srv/q/instances/temp-7/../shared/pg"));
        // A data root that is a sibling sharing a string prefix.
        let mut sibling = supervisor_secondary(DbArm::EmbeddedOwned);
        sibling.embedded_data_root = Some(PathBuf::from("/srv/q/instances/temp-7b/embedded-pg"));
        // No recorded data root.
        let mut unrecorded = supervisor_secondary(DbArm::EmbeddedOwned);
        unrecorded.embedded_data_root = None;
        for (name, i) in [
            ("shared", shared),
            ("external", external),
            ("unknown", unknown),
            ("degraded", degraded),
            ("outside", outside),
            ("climbs", climbs),
            ("sibling", sibling),
            ("unrecorded", unrecorded),
        ] {
            assert!(
                matches!(database_scope(&i), DatabaseScope::SharedSecondary(_)),
                "{name}: {:?}",
                database_scope(&i)
            );
        }
    }

    /// A pool that can never connect, so a pass that ATTEMPTS the database
    /// ends on a pool error instead of the scope refusal.
    fn unreachable_pg() -> Arc<PgDb> {
        PgDb::new_noop_for_test()
    }

    /// The CALL SITE: `scrub_pass` is what `scrub_templates_once` runs. A
    /// supervisor-rooted secondary must go on to its own database (here a pool
    /// error, retried), not settle as "not the owner" — the defect that left
    /// every secondary's leaked rows unscrubbed.
    #[tokio::test]
    async fn the_call_site_scrubs_a_private_cluster_secondary() {
        let pg = unreachable_pg();
        let pass = scrub_pass(
            &pg,
            &ScrubStart::now(),
            &supervisor_secondary(DbArm::EmbeddedOwned),
        )
        .await;
        assert!(
            pass.summary.contains("PG pool error"),
            "a private-cluster secondary must reach for its database: {}",
            pass.summary
        );
        assert!(!pass.settled, "an unreached database is retried");
    }

    #[tokio::test]
    async fn the_call_site_refuses_a_secondary_on_the_shared_cluster_without_touching_it() {
        let pg = unreachable_pg();
        let shared = ScopeInputs {
            owns_shared_root_state: false,
            instance_root: None,
            db_arm: DbArm::EmbeddedAttached,
            embedded_data_root: Some(PathBuf::from("/home/u/.local/share/x/embedded-pg")),
        };
        let pass = scrub_pass(&pg, &ScrubStart::now(), &shared).await;
        assert!(
            pass.summary
                .starts_with("not run: this secondary's database may be shared"),
            "{}",
            pass.summary
        );
        assert!(
            !pass.summary.contains("PG pool error"),
            "the pool is never asked"
        );
        assert!(pass.settled);
    }

    #[test]
    fn the_owner_scrubs_when_the_marker_is_absent_and_not_when_present() {
        let run = scrub_decision(&observed(
            true,
            Some(SchemaProbe::Present),
            Some(Ok(true)),
            Some(Ok(None)),
        ));
        assert_eq!(run, ScrubDecision::Run);
        assert!(!run.settles(), "Run settles only once the scrub commits");
        let done = scrub_decision(&observed(
            true,
            Some(SchemaProbe::Present),
            Some(Ok(true)),
            Some(Ok(Some("2026-10-10T00:00:00Z".into()))),
        ));
        assert_eq!(
            done,
            ScrubDecision::AlreadyApplied("2026-10-10T00:00:00Z".into())
        );
        assert!(done.settles(), "an applied marker is never re-run");
    }

    #[test]
    fn an_absent_schema_settles_and_a_failed_read_retries() {
        let absent = scrub_decision(&observed(
            true,
            Some(SchemaProbe::Absent {
                missing: vec!["project.journey_frontier"],
            }),
            None,
            None,
        ));
        assert_eq!(
            absent,
            ScrubDecision::SchemaAbsent("project.journey_frontier".into())
        );
        assert!(absent.settles());
        for d in [
            scrub_decision(&observed(
                true,
                Some(SchemaProbe::Failed {
                    error: "timeout".into(),
                }),
                None,
                None,
            )),
            scrub_decision(&observed(
                true,
                Some(SchemaProbe::Present),
                Some(Err("boom".into())),
                None,
            )),
            scrub_decision(&observed(
                true,
                Some(SchemaProbe::Present),
                Some(Ok(true)),
                Some(Err("boom".into())),
            )),
        ] {
            assert!(matches!(d, ScrubDecision::Retry(_)), "{d:?}");
            assert!(!d.settles());
        }
    }

    #[test]
    fn no_marker_store_never_runs_unmarked() {
        let d = scrub_decision(&observed(
            true,
            Some(SchemaProbe::Present),
            Some(Ok(false)),
            None,
        ));
        assert_eq!(d, ScrubDecision::NoMarkerStore);
        assert!(d.settles());
    }

    #[test]
    fn the_chunk_statement_is_bounded_and_keyed_on_observed_at() {
        assert!(PRUNE_CHUNK_SQL.contains("observed_at < $1::text::timestamptz"));
        assert!(PRUNE_CHUNK_SQL.contains("LIMIT $2"));
        assert!(PRUNE_CHUNK_SQL.contains("DELETE FROM project.journey_edge_observations"));
        assert_eq!(
            RETENTION_DAYS, 90,
            "the window matches the web job's default"
        );
    }
}

/// The scrub executed on Postgres.
#[cfg(test)]
#[path = "retention_pg_tests.rs"]
mod pg_tests;
