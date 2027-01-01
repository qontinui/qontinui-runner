//! PostgreSQL database layer for qontinui-runner.
//!
//! Runs alongside SQLite during migration. New tables and queries are added here
//! via Clorinde-generated code. Callers prefer PG when available, fall back to SQLite.

pub mod activity_timeline;
pub mod adaptive_learning;
pub mod agentic_metrics;
pub mod ai_sessions;
pub mod app_deploy_state;
pub mod approval_gates;
pub mod apps;
pub mod atlas_managed_move;
pub mod atlas_managed_provision;
pub mod breakpoints;
pub mod cached_specs;
pub mod canary;
pub mod canvas;
pub mod checkpoints;
pub mod checks;
pub mod chunk_labels;
pub mod comparison;
pub mod compensation;
pub mod completion_reports;
pub mod contradiction;
pub mod coordinator_decisions;
pub mod decision_trail;
pub mod deferred_questions;
pub mod entailment_cache;
pub mod entity_profiles;
pub mod error_monitor;
pub mod event_log;
pub mod event_search;
pub mod export;
pub mod findings;
pub mod flows;
pub mod generation;
pub mod generation_artifacts;
pub mod generation_feedback;
pub mod graph_ops;
/// `/health`'s cached database block (plan 2026-10-19-runner-pg-unreachable-costs-every-caller-a-pool-timeout Phase 5).
pub mod health;
pub mod hooks;
pub mod instances;
pub mod knowledge;
pub mod known_issues;
pub mod learned_patterns_ops;
pub mod learning;
pub mod log_sources;
pub mod memory_query_cache;
pub mod meta_optimizer;
pub mod misc_crud;
pub mod observations;
pub mod online_learning;
pub mod orchestration;
pub mod orchestration_loop;
pub mod phase_results;
pub mod pipeline_traces;
pub mod process_sessions;
pub mod productivity_knowledge;
pub mod prompt_evolution;
pub mod prompt_registry;
pub mod q_routing;
pub mod queued_workflows;
pub mod reasoning_traces;
pub mod recordings;
pub mod reflection;
mod reflection_unknown_self_heal;
pub mod regression;
pub mod restate;
pub mod reviews;
pub mod scheduler;
#[cfg(test)]
pub(crate) mod schema_oracle;
pub mod security_audit;
pub mod session_file_snapshots;
pub mod session_pr_ops;
pub mod session_review;
pub mod session_touched_files;
pub mod settings;
pub mod skills;
pub mod spec_experimentation;
pub mod spec_proposals;
pub mod state_machine;
pub mod step_type_knowledge;
pub mod task_run_events;
pub mod task_runs;
pub mod tasks;
pub mod ticket_system_ops;
pub mod tiered_info;
pub mod token_analytics;
pub mod token_usage;
pub mod triggers;
pub mod ui_bridge;
pub mod ui_bridge_baselines;
pub mod verification_tests;
pub mod watchers;
pub mod workflow_state;
pub mod workflows;
pub mod working_representations;
pub mod worktrees;
pub mod wsv_disagreements;

use std::sync::{Arc, OnceLock};
use tracing::{info, warn};

pub use qontinui_runner_lib::pg_circuit::GuardedPool;

/// Global PgDb instance, set once during app initialization.
/// Allows sync-context code (thread spawns, closures) to access PG
/// without threading Arc<PgDb> through every call chain.
static GLOBAL_PG_DB: OnceLock<Arc<PgDb>> = OnceLock::new();

/// Whether the canonical PG is usable RIGHT NOW: `true` while the global
/// pool's circuit breaker is Closed (plan
/// `2026-10-19-runner-pg-unreachable-costs-every-caller-a-pool-timeout` D4).
/// It reads `false` both on a degraded boot (`QONTINUI_ALLOW_NO_DB` with an
/// unreachable configured PG, or a bundled cluster that failed to start or
/// connect: the breaker starts Open with `cause=boot`) AND at runtime, from the
/// first connect-class failure until the background prober reconnects. DB-backed
/// HTTP handlers consult it (`pg_guard`) to return a clean
/// `503 database unavailable` instead of hitting a dead pool.
///
/// Defaults to `true` when no global `PgDb` is set yet, so any code that reads
/// it before boot completes does not spuriously 503. One atomic load.
pub fn pg_available() -> bool {
    GLOBAL_PG_DB.get().is_none_or(|pg| pg.pool.is_available())
}

/// `false` only while the runner has had NO usable database since boot (a
/// degraded boot whose breaker has not yet closed). One-shot boot work gates
/// on this rather than on [`pg_available`], so a single runtime blip at the
/// wrong moment does not silently skip it for the life of the process.
pub fn pg_available_since_boot() -> bool {
    GLOBAL_PG_DB.get().is_none_or(|pg| {
        pg.pool.is_available()
            || pg.pool.breaker_snapshot().cause.as_deref()
                != Some(qontinui_runner_lib::pg_circuit::CAUSE_BOOT)
    })
}

/// The global pool's breaker facts while it is open (`None` while Closed or
/// before boot): what `pg_guard`'s 503 body reports.
pub fn pg_unavailable_facts() -> Option<qontinui_runner_lib::pg_circuit::DbUnavailable> {
    GLOBAL_PG_DB.get().and_then(|pg| pg.pool.unavailable_now())
}

/// The PostgreSQL condition name for a SQLSTATE, or `None` when the code is one
/// this table does not know.
///
/// The five characters of a SQLSTATE are searchable but not READABLE: an
/// operator scanning the Coordinator panel sees `[42703]` and has to go look it
/// up before knowing whether the runner hit a schema drift, a constraint
/// violation, or a dead connection — which is the same "go read something else"
/// step [`pg_err`] exists to remove.
///
/// Every string here is PostgreSQL's OWN condition name from its errcodes table
/// (Appendix A), never a phrase invented for this codebase, so the gloss stays
/// greppable against the upstream docs. An unknown code gets NO gloss rather
/// than a guessed one — the raw code is still printed, and inventing a
/// plausible-but-wrong name would be worse than the lookup it saves.
///
/// Exact codes first, then a CLASS fallback on the two-character prefix (also
/// PostgreSQL's own class names), so a code outside the exact list still says
/// what KIND of failure it was.
fn sqlstate_gloss(code: &str) -> Option<&'static str> {
    let exact = match code {
        "42P01" => Some("undefined_table"),
        "42703" => Some("undefined_column"),
        "42883" => Some("undefined_function"),
        "42P07" => Some("duplicate_table"),
        "42701" => Some("duplicate_column"),
        "42601" => Some("syntax_error"),
        "42501" => Some("insufficient_privilege"),
        "23502" => Some("not_null_violation"),
        "23503" => Some("foreign_key_violation"),
        "23505" => Some("unique_violation"),
        "23514" => Some("check_violation"),
        "22P02" => Some("invalid_text_representation"),
        "3D000" => Some("invalid_catalog_name"),
        "28P01" => Some("invalid_password"),
        "40001" => Some("serialization_failure"),
        "40P01" => Some("deadlock_detected"),
        "53300" => Some("too_many_connections"),
        "57014" => Some("query_canceled"),
        "57P03" => Some("cannot_connect_now"),
        _ => None,
    };
    exact.or_else(|| match code.get(..2) {
        Some("08") => Some("connection_exception"),
        Some("22") => Some("data_exception"),
        Some("23") => Some("integrity_constraint_violation"),
        Some("40") => Some("transaction_rollback"),
        Some("42") => Some("syntax_error_or_access_rule_violation"),
        Some("53") => Some("insufficient_resources"),
        Some("54") => Some("program_limit_exceeded"),
        Some("57") => Some("operator_intervention"),
        Some("58") => Some("system_error"),
        Some("XX") => Some("internal_error"),
        _ => None,
    })
}

/// Render a `tokio_postgres::Error` as something an operator can act on.
///
/// THE DEFECT: `tokio_postgres::Error`'s `Display` prints the bare string
/// `db error` for every server-side failure — it ignores the alternate `{:#}`
/// flag too, so `format!("{e}")` and `format!("{e:#}")` are equally useless.
/// The SQLSTATE, the message, the offending relation and the server's own hint
/// all live in the `DbError` cause, which `Display` never walks. So a missing
/// table, a type mismatch and a permission denial all reached the Coordinator
/// panel as the identical two words, and the operator's only next move was to
/// go read the server log by hand.
///
/// Output shape: `<ctx>: [42P01] undefined_table: relation "coord.tasks" does
/// not exist (table=tasks) (hint: …)` — SQLSTATE first because it is the part
/// that searches cleanly, then its PostgreSQL condition name
/// ([`sqlstate_gloss`]) so the line is readable without a lookup. A client-side error (connection closed, TLS, encode) has
/// no `DbError`, so it falls back to `Display` plus the source chain, which for
/// those variants IS informative.
pub fn pg_err(ctx: &str, e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => {
            let code = db.code().code();
            let mut out = match sqlstate_gloss(code) {
                Some(gloss) => format!("{}: [{}] {}: {}", ctx, code, gloss, db.message()),
                None => format!("{}: [{}] {}", ctx, code, db.message()),
            };
            if let Some(table) = db.table() {
                out.push_str(&format!(" (table={table})"));
            }
            if let Some(detail) = db.detail() {
                out.push_str(&format!(" (detail: {detail})"));
            }
            if let Some(hint) = db.hint() {
                out.push_str(&format!(" (hint: {hint})"));
            }
            out
        }
        None => {
            // No DbError cause ⇒ client-side (connect/TLS/encode/decode). Its
            // Display is real, and the source chain names the underlying io
            // error, which is the diagnosable part.
            let mut out = format!("{}: {}", ctx, e);
            let mut src = std::error::Error::source(e);
            while let Some(cause) = src {
                out.push_str(&format!(" <- {cause}"));
                src = cause.source();
            }
            out
        }
    }
}

/// Parse a workflow id string into the uuid `project.unified_workflows.id`
/// (and its inbound FK columns) actually require — see migration
/// `d7a3f1c8e024_realign_unified_workflows_to_model`. Runner-generated ids
/// are always `uuid::Uuid::new_v4().to_string()`, so this only fails on a
/// malformed caller-supplied id. Shared by `workflows.rs`, `graph_ops.rs`,
/// `triggers.rs`, and callers outside this module (e.g. `workflow::dag_sync`)
/// that hand-bind raw SQL against these columns; all parse/format at the
/// PG-layer boundary and keep `String`/`&str` everywhere else (the wire type
/// in `qontinui_types::workflow::UnifiedWorkflow`).
pub(crate) fn parse_workflow_id(id: &str) -> Result<uuid::Uuid, String> {
    uuid::Uuid::parse_str(id).map_err(|e| format!("invalid workflow id '{}': {}", id, e))
}

/// [`parse_workflow_id`] for the nullable-FK call sites (`generation_pipeline_events.workflow_id`,
/// `rule_influence_log.workflow_id`, `workflow_triggers.workflow_id`) — `None`
/// in, `None` out. `Some("")` is also treated as `None`: the old `text`
/// column silently accepted an empty-string workflow_id as "no workflow"
/// (any client that sends `""` rather than omitting the key — e.g. a
/// non-UI/MCP caller that doesn't replicate `TriggerEditor.tsx`'s own submit
/// validation — must keep getting that same "no workflow" result, not a
/// parse error).
pub(crate) fn parse_optional_workflow_id(id: Option<&str>) -> Result<Option<uuid::Uuid>, String> {
    id.filter(|s| !s.is_empty())
        .map(parse_workflow_id)
        .transpose()
}

/// The machine-local tables the runner re-homed out of `coord.*` into
/// `project.*` — plan
/// `2026-08-18-runner-embedded-pg-parity-and-coord-http-migration` (P3).
///
/// WHY THIS LIST EXISTS. The runner ships a private per-machine PostgreSQL
/// (`postgresql_embedded`). On an end-user machine that embedded cluster IS
/// the production database — and qontinui-web's alembic, the sole author of
/// the `coord.*` schema, never runs there. So every `coord.*` statement the
/// runner issued was either a hard error against a table that was never
/// provisioned, or a write into a private table no fleet member would ever
/// read. It is invisible on a dev box (which reaches an external cluster
/// whose `coord.*` schema alembic really does own) and load-bearing exactly
/// where users are. Tables the runner reads back as its OWN operational
/// state therefore belong in `project.*`, where the runner is allowed to be
/// their author, and are provisioned by [`MACHINE_LOCAL_TABLES_DDL`].
///
/// DELIBERATELY NOT IN THIS LIST: `coord.agent_worktrees`, the single
/// exclusion. coord genuinely authors those rows (`POST /agents/allocate`),
/// so it stays `coord.*`; a later phase moves the runner off it to HTTP.
pub const REHOMED_MACHINE_LOCAL_TABLES: [&str; 9] = [
    "tasks",
    "reviews",
    "worktrees",
    "runner_instances",
    "process_sessions",
    "process_session_output",
    "session_touched_files",
    "session_file_snapshots",
    "coordinator_decisions",
];

/// Idempotent self-provision DDL for [`REHOMED_MACHINE_LOCAL_TABLES`].
///
/// Same `CREATE SCHEMA` / `CREATE TABLE IF NOT EXISTS` idiom as the
/// `project.apps`, `project.session_prs` and `orchestration.*` self-heals in
/// [`PgDb::verify_and_provision`] — and it is the load-bearing half of the
/// re-home: without it a fresh embedded cluster has none of these tables and
/// re-qualifying the SQL changes nothing.
///
/// Statement order is FK order: `tasks` → `reviews`, and
/// `process_sessions` → `process_session_output`.
///
/// COLUMN PROVENANCE.
/// - `tasks` — the live `coord.tasks` shape (`schema.pg.sql.generated`) PLUS
///   the `plan_id UUID` column the alembic revision `coord_p4_03_drop_plans`
///   dropped. The column stays because the emergent-task path still binds
///   it, but it is a bare column: Phase 4 of
///   `2026-09-12-consolidate-local-orchestration-onto-conductor` deleted the
///   plan/task board, so `project.plans` is no longer created and the FK and
///   `idx_tasks_plan` went with it (D2: stop creating, never `DROP` — an
///   existing database keeps its orphaned `plans`, `coordinator_leader` and
///   `coordinator_shadow_decisions` tables untouched).
///   Two more indexes went the same way and under the same rule, but for
///   DIFFERENT reasons — they are not one argument:
///   - `idx_tasks_plan_identity_hash` is UNREACHABLE. It is partial on
///     `WHERE identity_hash IS NOT NULL`, and `create_emergent_task` is now
///     the only writer of `project.tasks` and writes neither `identity_hash`
///     nor `assignment_brief_extras` — so nothing can ever satisfy the
///     predicate and the index could only ever be empty.
///   - `idx_reviews_pending_recommendations` is UNUSED, which is a different
///     claim. Its predicate WAS `list_pending_recommendations` verbatim, and
///     that query — its only reader — went with the board (a line above).
///     Emptiness is NOT the reason and would be the wrong one: the predicate
///     ends `AND user_decision IS NULL`, so a column nothing writes leaves
///     every row matching, not none. An index with no reader is dead weight
///     on every INSERT whether it is empty or full, which is why it goes.
///   The COLUMNS stay: they are the table's shape, and a fresh cluster whose
///   `CREATE TABLE` omitted them would diverge structurally from every
///   installed base.
/// - the other eight — the live shapes in `schema.pg.sql.generated`, checked
///   column by column against everything the owning `database/pg/*.rs`
///   module SELECTs, INSERTs or binds.
///
/// ONE DELIBERATE OMISSION from the live `coord.*` shapes:
/// `coordinator_decisions.agent_session_id` (and its partial index). Its
/// only purpose was an FK to `coord.agent_sessions`, which stays coord-owned
/// and does not exist on an embedded cluster; no runner code binds it.
pub const MACHINE_LOCAL_TABLES_DDL: &str = r#"
CREATE SCHEMA IF NOT EXISTS project;

CREATE TABLE IF NOT EXISTS project.tasks (
    id                      UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    plan_id                 UUID,
    plan_version_hash       TEXT,
    phase_name              TEXT,
    sequence_in_phase       INTEGER,
    description             TEXT,
    expected_file_claims    TEXT[] NOT NULL DEFAULT '{}'::text[],
    expected_dirs           TEXT[] NOT NULL DEFAULT '{}'::text[],
    depends_on              UUID[] NOT NULL DEFAULT '{}'::uuid[],
    status                  TEXT NOT NULL DEFAULT 'pending',
    assigned_session_id     TEXT,
    started_at              TIMESTAMPTZ,
    completed_at            TIMESTAMPTZ,
    created_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    notes                   TEXT,
    completion_report       JSONB,
    completion_source       TEXT,
    assignment_brief_extras JSONB,
    identity_hash           TEXT,
    origin                  TEXT,
    work_unit_id            UUID,
    CONSTRAINT tasks_done_requires_report CHECK (
        status <> 'done'
        OR (completion_report IS NOT NULL AND completion_source IS NOT NULL)
    )
);
CREATE INDEX IF NOT EXISTS idx_tasks_status ON project.tasks (status);
CREATE INDEX IF NOT EXISTS idx_tasks_assigned_session
    ON project.tasks (assigned_session_id) WHERE assigned_session_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_tasks_completion_source
    ON project.tasks (completion_source) WHERE completion_source IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_tasks_completion_report_gin
    ON project.tasks USING gin (completion_report jsonb_path_ops)
    WHERE completion_report IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_tasks_work_unit
    ON project.tasks (work_unit_id) WHERE work_unit_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_tasks_emergent_per_session
    ON project.tasks (assigned_session_id) WHERE origin = 'session_emergent';

CREATE TABLE IF NOT EXISTS project.reviews (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    task_id             UUID NOT NULL REFERENCES project.tasks(id) ON DELETE CASCADE,
    reviewer_session_id TEXT NOT NULL,
    reviewed_session_id TEXT NOT NULL,
    verdict             TEXT NOT NULL,
    confidence          DOUBLE PRECISION NOT NULL,
    reasoning           TEXT NOT NULL,
    diff_summary        JSONB,
    test_results        JSONB,
    user_decision       TEXT,
    user_decided_at     TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_reviews_task ON project.reviews (task_id);
CREATE INDEX IF NOT EXISTS idx_reviews_verdict ON project.reviews (verdict);
CREATE INDEX IF NOT EXISTS idx_reviews_reviewed_session
    ON project.reviews (reviewed_session_id);

CREATE TABLE IF NOT EXISTS project.worktrees (
    id            TEXT PRIMARY KEY,
    worktree_path TEXT NOT NULL,
    branch_name   TEXT NOT NULL,
    source_branch TEXT NOT NULL,
    source_commit TEXT NOT NULL,
    repo_path     TEXT NOT NULL,
    task_run_id   TEXT,
    workflow_name TEXT,
    status        TEXT NOT NULL DEFAULT 'active',
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_worktrees_status ON project.worktrees (status);
CREATE INDEX IF NOT EXISTS idx_worktrees_task_run ON project.worktrees (task_run_id);

CREATE TABLE IF NOT EXISTS project.runner_instances (
    id             TEXT PRIMARY KEY,
    name           TEXT NOT NULL,
    port           INTEGER NOT NULL UNIQUE,
    hostname       TEXT NOT NULL DEFAULT 'localhost',
    is_primary     BOOLEAN NOT NULL DEFAULT false,
    pid            INTEGER,
    status         TEXT NOT NULL DEFAULT 'starting',
    last_heartbeat TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    running_tasks  INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_ri_heartbeat ON project.runner_instances (last_heartbeat);
CREATE INDEX IF NOT EXISTS idx_ri_port ON project.runner_instances (port);
CREATE INDEX IF NOT EXISTS idx_ri_status ON project.runner_instances (status);

CREATE TABLE IF NOT EXISTS project.process_sessions (
    id                TEXT PRIMARY KEY,
    process_config_id TEXT NOT NULL,
    process_name      TEXT NOT NULL,
    started_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    stopped_at        TIMESTAMPTZ,
    exit_code         INTEGER,
    state             TEXT NOT NULL DEFAULT 'running',
    error_count       INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_process_sessions_config_id
    ON project.process_sessions (process_config_id);
CREATE INDEX IF NOT EXISTS idx_process_sessions_started_at
    ON project.process_sessions (started_at);

CREATE TABLE IF NOT EXISTS project.process_session_output (
    id          BIGSERIAL PRIMARY KEY,
    session_id  TEXT NOT NULL
        REFERENCES project.process_sessions(id) ON DELETE CASCADE,
    "timestamp" TEXT NOT NULL,
    stream      TEXT NOT NULL,
    line        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_process_session_output_session
    ON project.process_session_output (session_id);

CREATE TABLE IF NOT EXISTS project.session_touched_files (
    task_run_id TEXT NOT NULL,
    file_path   TEXT NOT NULL,
    worktree_id TEXT,
    recorded_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (task_run_id, file_path)
);
CREATE INDEX IF NOT EXISTS idx_session_touched_files_task_run
    ON project.session_touched_files (task_run_id);
CREATE INDEX IF NOT EXISTS idx_session_touched_files_recorded_at
    ON project.session_touched_files (recorded_at);

CREATE TABLE IF NOT EXISTS project.session_file_snapshots (
    id                 UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    session_id         TEXT NOT NULL,
    file_path          TEXT NOT NULL,
    snapshot_blob_path TEXT NOT NULL,
    blob_sha256        TEXT NOT NULL,
    captured_before    BOOLEAN NOT NULL,
    taken_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_sfs_session
    ON project.session_file_snapshots (session_id);
CREATE INDEX IF NOT EXISTS idx_sfs_session_file
    ON project.session_file_snapshots (session_id, file_path);

CREATE TABLE IF NOT EXISTS project.coordinator_decisions (
    id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    session_id       TEXT NOT NULL,
    iteration        BIGINT NOT NULL,
    rule             TEXT NOT NULL,
    action           TEXT NOT NULL,
    target_id        TEXT,
    reasoning        TEXT NOT NULL,
    auto_acted       BOOLEAN NOT NULL,
    resolved         BOOLEAN NOT NULL DEFAULT false,
    resolution       TEXT,
    resolved_at      TIMESTAMPTZ,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    observation_hash TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_cd_created
    ON project.coordinator_decisions (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_cd_rule_action
    ON project.coordinator_decisions (rule, action);
CREATE INDEX IF NOT EXISTS idx_cd_session
    ON project.coordinator_decisions (session_id);
CREATE INDEX IF NOT EXISTS idx_cd_open_escalations
    ON project.coordinator_decisions (created_at DESC)
    WHERE resolved = false
      AND auto_acted = false
      AND action IN ('escalate', 'kill-session', 'force-promote-to-worktree');
"#;

/// The libpq `options` fragment that pins server message text to the C locale.
///
/// PostgreSQL renders the *body* of every error in the server's `lc_messages`
/// locale, so a German-locale cluster answers
/// `Relation »coord.plans« existiert nicht` instead of
/// `relation "coord.plans" does not exist`. That text is what `pg_err` carries
/// to the Productivity surface and the Error Monitor, and a locale-dependent
/// body is unparseable by every one of those consumers — the SQLSTATE survives
/// translation, the prose does not.
const LC_MESSAGES_C_OPTION: &str = "-c lc_messages=C";

/// Force English (C-locale) server messages on a parsed connection config.
///
/// Set on the CONFIG OBJECT, never in the connection URL. `DATABASE_URL` is
/// env/operator-supplied and gets overridden routinely; anything spelled only
/// there is silently lost the moment someone points the runner at a different
/// database, and the German error bodies come straight back with no code change
/// to blame. Setting it here means every pool this builder produces carries it,
/// whatever URL it was handed.
///
/// A URL MAY already carry its own `options` (tokio-postgres parses the
/// `options` keyword into `Config::options`). We APPEND rather than replace:
/// those settings may be deliberate, and clobbering them would be a silent
/// regression for whoever spelled them. PostgreSQL applies `-c` settings left
/// to right, so appending ours LAST guarantees `lc_messages=C` wins even when
/// the URL already spelled a conflicting `lc_messages`.
fn force_c_locale_messages(pg_config: &mut tokio_postgres::Config) {
    let options = match pg_config.get_options() {
        Some(existing) if !existing.trim().is_empty() => {
            format!("{} {}", existing.trim(), LC_MESSAGES_C_OPTION)
        }
        _ => LC_MESSAGES_C_OPTION.to_string(),
    };
    pg_config.options(options);
}

/// PostgreSQL connection pool backed by deadpool-postgres, behind the
/// runner's PG circuit breaker ([`GuardedPool`]).
pub struct PgDb {
    pool: GuardedPool,
    /// When web last changed each workflow, as of the copy this process last
    /// stored from web or sent to it. A web copy with another time holds a
    /// change this process has not seen. Kept in memory: a workflow missing
    /// here only means "not known", which the push treats as unseen.
    web_times: std::sync::Mutex<
        std::collections::HashMap<uuid::Uuid, chrono::DateTime<chrono::FixedOffset>>,
    >,
    /// A test `PgDb`'s own harness database, held so it lives exactly as long
    /// as the `PgDb` and is dropped with it. After `pool`, so the pool and its
    /// connections go first.
    #[cfg(test)]
    test_database: Option<crate::embedded_pg::test_harness::TestDatabase>,
}

/// The harness template every test `PgDb` is cloned from: the canonical schema
/// plus everything [`PgDb::new`] self-provisions on top of it
/// ([`PgDb::verify_and_provision`]: the runner-authored `project.*` and
/// `orchestration.*` tables, the self-heal columns and indexes, and this
/// runner's own `project.apps` row), provisioned once per test process. The
/// library harness cannot call `PgDb::new` — `PgDb` lives in this crate — so it
/// is handed in as the template's provisioning step, and a test database
/// matches what `PgDb::new` leaves on a fresh bundled cluster.
#[cfg(test)]
static PGDB_TEST_TEMPLATE: crate::embedded_pg::test_harness::DerivedTemplate =
    crate::embedded_pg::test_harness::DerivedTemplate::new("pgdb", provision_pgdb_test_template);

/// [`PGDB_TEST_TEMPLATE`]'s provisioning step: `PgDb::new` against the
/// template, whose pool is dropped — closing its connections — before it
/// returns.
#[cfg(test)]
fn provision_pgdb_test_template(url: String) -> crate::embedded_pg::test_harness::ProvisionFuture {
    Box::pin(async move { PgDb::new(&url).await.map(drop) })
}

impl PgDb {
    /// The one place a `PgDb` value is assembled, so the test-only field has a
    /// single spelling.
    fn from_pool(pool: GuardedPool) -> Self {
        Self {
            pool,
            web_times: Default::default(),
            #[cfg(test)]
            test_database: None,
        }
    }

    /// Set the global PgDb instance. Call once during app initialization.
    /// Warns and ignores if called more than once.
    pub fn set_global(pg_db: Arc<PgDb>) {
        GLOBAL_PG_DB
            .set(pg_db)
            .unwrap_or_else(|_| warn!("PgDb::set_global called more than once (ignored)"));
    }

    /// Get the global PgDb instance. Panics if not initialized.
    /// Use from sync contexts where Arc<PgDb> is not threaded through.
    pub fn global() -> Arc<PgDb> {
        GLOBAL_PG_DB
            .get()
            .expect("PgDb::global() called before PgDb::set_global()")
            .clone()
    }

    /// Try to get the global PgDb instance. Returns None if not initialized.
    pub fn try_global() -> Option<Arc<PgDb>> {
        GLOBAL_PG_DB.get().cloned()
    }

    /// Build the deadpool connection pool WITHOUT verifying connectivity or
    /// running the self-provision DDL. Shared by `new` (which then probes and
    /// self-provisions) and `new_degraded` (which does neither). The builder
    /// does no I/O — it only records config (including the bounded
    /// `create`/`wait`/`recycle` timeouts and the `Tokio1` runtime; timers are
    /// registered lazily at `get()` time, never at build time) — so it is safe
    /// to call from a synchronous context outside a Tokio runtime.
    fn build_pool(database_url: &str) -> Result<GuardedPool, String> {
        let mut pg_config: tokio_postgres::Config = database_url
            .parse()
            .map_err(|e| format!("Invalid PostgreSQL connection string: {}", e))?;

        // Pin server message bodies to English before the config is consumed —
        // see `force_c_locale_messages` for why this is set on the config
        // object rather than spelled in `DATABASE_URL`.
        force_c_locale_messages(&mut pg_config);

        let mgr_config = deadpool_postgres::ManagerConfig {
            recycling_method: deadpool_postgres::RecyclingMethod::Fast,
        };

        let mgr =
            deadpool_postgres::Manager::from_config(pg_config, tokio_postgres::NoTls, mgr_config);

        // max_size lowered from 16 -> 8: keep the pool's idle-connection
        // footprint small so a force-killed runner that left orphaned PG
        // backends doesn't leave 16 zombie sessions blocking advisory locks
        // for the next runner.
        //
        // BOUNDED TIMEOUTS (iter4 B-1 fix). Previously this builder set NO
        // timeouts, so every `pool.get().await` blocked FOREVER when a usable
        // connection could not be obtained (exhausted pool, or a checked-out
        // connection whose driver task stopped being polled). That turned
        // every PG-backed Tauri command / HTTP handler into an infinite
        // "Loading…" spinner with no error ever surfaced.
        //
        // How deadpool 0.12 actually gates timeouts (verified against the
        // vendored source, NOT the old comment's claim of a panic):
        // `PoolBuilder::build()` returns `Err(BuildError::NoRuntimeSpecified)`
        // — it does NOT panic — *only* when a timeout is configured AND no
        // `Runtime` was set. The timer itself is registered lazily at
        // `get()` time via the configured `Runtime`, on the caller's async
        // task. So the safe, panic-free recipe is: set the timeouts AND
        // declare `.runtime(Runtime::Tokio1)`. `Runtime::Tokio1` is a plain
        // enum variant — constructing it needs no active runtime — so this is
        // equally safe on the synchronous `new_degraded` bootstrap path
        // (`main.rs` `rt.block_on`) where `build_pool` runs before the first
        // `.await`. Every actual `get()` is awaited inside a Tokio runtime, so
        // the timer registration always has a runtime available.
        //
        // 5s bounds the three phases: waiting for a free slot (`wait`),
        // establishing a new connection (`create`), and the recycle/health
        // check on checkout (`recycle`). On expiry `get()` returns an `Err`
        // that callers map to `Err("PG pool error: …")` → the UI shows an
        // error state instead of spinning.
        let timeout = Some(std::time::Duration::from_secs(5));
        deadpool_postgres::Pool::builder(mgr)
            .max_size(8)
            .runtime(deadpool_postgres::Runtime::Tokio1)
            .create_timeout(timeout)
            .wait_timeout(timeout)
            .recycle_timeout(timeout)
            .post_create(deadpool_postgres::Hook::async_fn(|conn, _| {
                Box::pin(async move {
                    conn.simple_query("SET search_path TO project, public")
                        .await
                        .map_err(|e| {
                            deadpool_postgres::HookError::Message(
                                format!("Failed to set search_path: {}", e).into(),
                            )
                        })?;
                    Ok(())
                })
            }))
            .build()
            .map(GuardedPool::new)
            .map_err(|e| format!("Failed to create PG pool: {}", e))
    }

    /// Construct a DEGRADED PgDb for `QONTINUI_ALLOW_NO_DB` boot: the pool is
    /// built but initial connectivity is NOT verified and the self-provision
    /// DDL is skipped.
    ///
    /// The pool's circuit breaker starts OPEN with `cause=boot`, so
    /// `pg_available()` is false and DB-backed handlers 503 instead of hitting
    /// a pool with no live backend. Its prober's trial is installed here: until
    /// it first succeeds it runs `verify_and_provision` on the GLOBAL `PgDb`
    /// (the one `main.rs` sets right after this), so a runner that booted
    /// degraded provisions exactly as a normal boot would once PG becomes
    /// reachable. The prober itself starts when `start_server` hands the pool
    /// its background runtime (`PgDb::start_background`), never here: this
    /// runs on the `pg-boot-rt` current-thread runtime.
    pub fn new_degraded(database_url: &str) -> Result<Self, String> {
        let pool = Self::build_pool(database_url)?;
        pool.force_open(
            qontinui_runner_lib::pg_circuit::CAUSE_BOOT,
            "the runner booted without a reachable PostgreSQL",
        );
        pool.install_trial_until_first_success(qontinui_runner_lib::pg_circuit::trial_fn(
            || async {
                match PgDb::try_global() {
                    Some(pg) => pg.verify_and_provision().await,
                    None => Err("no global PgDb to provision yet".to_string()),
                }
            },
        ));
        Ok(Self::from_pool(pool))
    }

    /// Connect to PostgreSQL using the given connection string.
    ///
    /// The connection string should NOT include search_path — it's set per-connection
    /// via the pool's post_create hook to avoid parsing issues.
    ///
    /// Returns `Err` if the connection string is invalid or initial connectivity fails.
    pub async fn new(database_url: &str) -> Result<Self, String> {
        let pool = Self::build_pool(database_url)?;
        let db = Self::from_pool(pool);
        db.verify_and_provision().await?;
        Ok(db)
    }

    /// Verify connectivity and run the idempotent self-provision DDL (schema +
    /// pgvector extension + the workflow-verification self-heals). Shared by
    /// `new` at boot and the degraded-boot prober trial installed by
    /// `new_degraded`, so a runner that booted with
    /// `QONTINUI_ALLOW_NO_DB` provisions exactly as a normal boot would once PG
    /// becomes reachable. Idempotent — safe to re-run on every retry.
    pub async fn verify_and_provision(&self) -> Result<(), String> {
        // Verify connectivity and schema. The connection is held through a
        // guard that DETACHES it from the pool on drop unless the lock was
        // released: this future runs under the degraded-boot trial's timeout,
        // and a cancelled future must not return a session still holding the
        // provision lock to the pool (`RecyclingMethod::Fast` runs no
        // `DISCARD ALL`), where it would block every later boot.
        let mut conn = DetachUnlessReleased(Some(
            self.pool
                .get()
                .await
                .map_err(|e| format!("PostgreSQL connection failed: {}", e))?,
        ));

        // Every step below is idempotent DDL, but `CREATE … IF NOT EXISTS` is
        // not concurrency-safe in Postgres: two sessions creating the same
        // table at once can both pass the existence check and one then fails
        // on the catalog's unique index. A primary and a temp runner share
        // one embedded cluster and boot together, so the steps run under a
        // session-level advisory lock ([`ProvisionLock`]) and serialize. The
        // lock is BEST-EFFORT: a wait past `PROVISION_LOCK_WAIT`, or an error
        // taking it, provisions unserialized (and says so). It never outlives
        // this call: released here, or the connection is closed — on a failed
        // unlock and on cancellation alike — so the server drops it.
        let lock = ProvisionLock::acquire(conn.client()).await;
        let provisioned = Self::provision_schema(conn.object()).await;
        if lock.release(conn.client()).await {
            conn.return_to_pool();
        }
        // else: `conn` drops here and detaches, closing the session.
        drop(conn);
        provisioned?;

        // spec-multi-app / F1: register THIS runner in `project.apps`.
        //
        // Unconditional, and deliberately not the dev bootstrap: capture's
        // observation INSERT validates `app_id` with a subquery against this
        // table, so a runner with no row of its own writes every observation
        // un-attributed forever — silently, since there is no FK. The row was
        // previously created only by `apps::bootstrap_dev_apps`, which is gated
        // on `QONTINUI_DEV_BOOTSTRAP=1` (set only by `dev-start.ps1`), so
        // production installs, supervisor-spawned temp runners and CI runners
        // had none. Registering the runner's own identity in a table the runner
        // already self-heals two blocks up is the same class of self-heal.
        //
        // Runs here rather than in `main.rs` so the degraded-boot reconnect path
        // (the degraded-boot prober trial → `verify_and_provision`) gets it too. Never
        // fatal: `ensure_self_registered` logs and returns on every failure.
        //
        // `conn` was released above — `ensure_self_registered` checks out its
        // own pooled connection and there is no reason to hold two.
        apps::ensure_self_registered(self).await;

        info!("PostgreSQL connected (deadpool, max_size=8, schema=runner)");

        Ok(())
    }

    /// The self-provision DDL of [`verify_and_provision`](Self::verify_and_provision),
    /// run while that method holds the [`ProvisionLock`].
    async fn provision_schema(conn: &mut deadpool_postgres::Object) -> Result<(), String> {
        // Self-bootstrap: ensure prerequisites exist regardless of which
        // deployment substrate the runner is talking to. Two responsibilities
        // remain in this hot path:
        //
        //   1. `CREATE EXTENSION IF NOT EXISTS vector` — pgvector is the
        //      documented escape hatch from declarative schema management
        //      (Atlas Community can't declaratively own extensions). Keep it
        //      imperative; it costs nothing on a warm DB.
        //   2. `CREATE SCHEMA IF NOT EXISTS runner` — back-compat for any
        //      deployment still referencing the legacy runner namespace.
        //
        // Table-shaped DDL for the regression_* tables previously lived here
        // as CREATE TABLE IF NOT EXISTS self-heal. That set is now
        // Atlas-managed in `atlas_managed` out of
        // `qontinui-runner/atlas/schema.hcl` (Row 3 schema-half pilot, Wave
        // 1.4; schema move per plan `2026-05-14-atlas-wave-6-triage`). Atlas
        // is invoked out-of-process (CI / migrator container) against the
        // canonical PG; this hot path no longer enforces the table shape
        // (except for creating a table a database lacks entirely, below).
        // The historical alembic migration
        // `f9d3e8a4c1b6_add_regression_tables.py` remains in
        // `qontinui-web/backend/alembic/versions/` as frozen history.
        conn.batch_execute("CREATE SCHEMA IF NOT EXISTS runner;")
            .await
            .map_err(|e| format!("Failed to bootstrap runner schema: {}", e))?;

        // pgvector is OPTIONAL, but NOT because the schema is free of it.
        //
        // `schema.pg.sql.generated` declares SEVEN `public.vector(...)` columns
        // across FOUR tables — `coord.memory_records.embedding`,
        // `project.domain_knowledge.content_embedding`, three on
        // `project.execution_issues`, and two on `project.project_embeddings` —
        // and FOUR indexes over them: one `hnsw` on `coord.memory_records` plus
        // three `ivfflat` on the `project.*` tables.
        //
        // What makes the extension optional is that the EMBEDDED arm rewrites
        // all of it: `embedded_pg::apply_canonical_schema` maps those column
        // types to `bytea` and drops every line mentioning `ivfflat` or
        // `public.vector_cosine_ops` (which catches the hnsw index too), and the
        // runner then computes cosine similarity in Rust (`database::embeddings`,
        // `database::hybrid_search`) rather than with distance operators.
        //
        // So a bundled/standalone Postgres (which does not ship pgvector) still
        // boots — on a TRANSFORMED schema, which is a real behavioural
        // difference from a managed cluster, not an equivalence. A missing
        // extension is logged, not fatal; this is a no-op where pgvector ships.
        if let Err(e) = conn
            .batch_execute("CREATE EXTENSION IF NOT EXISTS vector;")
            .await
        {
            warn!(
                "pgvector extension unavailable — continuing without it \
                 (embeddings use bytea + in-Rust cosine similarity): {}",
                e
            );
        }

        // CR-5 (Plan 03): convert `project.workflow_verification_phase_results
        // .result_json` from `text` to `jsonb` so design-context §5.16's
        // indexable JSONB-path expressions work and Plan 06's JSONB indexes
        // have a valid target. Idempotent: the `USING` cast is a no-op if the
        // column is already jsonb, and the whole statement is skipped when the
        // column type is already `jsonb` (re-running `ALTER COLUMN … TYPE
        // jsonb` against a jsonb column is itself a no-op but the explicit
        // guard avoids the rewrite cost on every runner start). The table is
        // alembic-owned (qontinui-web); this runner-side self-heal applies the
        // change on the next user-controlled runner startup without an
        // out-of-band `ALTER TABLE` against the live DB. The alembic chain
        // and `schema.pg.sql.generated` carry the same `jsonb` shape so the
        // CI schema-fresh / clorinde-fresh gates agree with this runtime
        // contract.
        conn.batch_execute(
            "DO $cr5$ \
             BEGIN \
               IF EXISTS ( \
                 SELECT 1 FROM information_schema.columns \
                 WHERE table_schema = 'project' \
                   AND table_name = 'workflow_verification_phase_results' \
                   AND column_name = 'result_json' \
                   AND data_type <> 'jsonb' \
               ) THEN \
                 ALTER TABLE project.workflow_verification_phase_results \
                   ALTER COLUMN result_json TYPE jsonb USING result_json::jsonb; \
               END IF; \
             END \
             $cr5$;",
        )
        .await
        .map_err(|e| format!("CR-5 result_json text→jsonb self-heal failed: {}", e))?;

        // Plan 2026-11-09-reflection-reports-only-what-it-judged (Phase 1, D4):
        // `project.convergence_snapshots.effective_fix_rate` and
        // `project.architecture_components.health_score` accept NULL (an
        // UNKNOWN), and health_score loses its fabricated 1.0 default. Same
        // posture as CR-5: alembic (`reflection_rates_01_unknown_is_null`) is
        // the author, this applies the shape to runner databases that never ran
        // it, runs no DDL once healed, and skips a database whose tables are
        // absent. See `reflection_unknown_self_heal.rs`.
        conn.batch_execute(reflection_unknown_self_heal::REFLECTION_UNKNOWN_IS_NULL_SELF_HEAL)
            .await
            .map_err(|e| format!("reflection unknown-is-NULL self-heal failed: {}", e))?;

        // Plan 06 Step 3 (G.3): expression indexes for the workflow-verification
        // dashboard hot paths. Each runs at every PgDb::new() boot — IF NOT
        // EXISTS makes them no-ops after the first run.
        //
        // `project.workflow_verification_phase_results` is alembic-owned
        // (qontinui-web), so on a bare/fresh PG where the migrator hasn't run
        // yet the table is absent. `CREATE INDEX IF NOT EXISTS` only skips when
        // the *index* already exists — against a missing TABLE it still errors
        // (`relation does not exist`), which previously hard-panicked the
        // runner at boot. Wrap all six CREATE INDEX statements in one
        // table-existence DO block (the same guard pattern the proposal_events
        // self-heal below uses) so they run when the table is present and skip
        // cleanly when it is not. IF NOT EXISTS keeps each individual index
        // idempotent on warm boots.
        conn.batch_execute(
            "DO $wfver$
             BEGIN
               IF EXISTS (
                 SELECT 1 FROM information_schema.tables
                 WHERE table_schema = 'project'
                   AND table_name = 'workflow_verification_phase_results'
               ) THEN
                 CREATE INDEX IF NOT EXISTS idx_wf_ver_phase_match_outcome
                     ON project.workflow_verification_phase_results
                     ((result_json->'summary'->>'match_outcome'));
                 CREATE INDEX IF NOT EXISTS idx_wf_ver_phase_overall_match_rate
                     ON project.workflow_verification_phase_results
                     (((result_json->'summary'->>'overall_match_rate')::float));
                 CREATE INDEX IF NOT EXISTS idx_wf_ver_phase_spec_version
                     ON project.workflow_verification_phase_results
                     ((result_json->>'spec_version'));
                 CREATE INDEX IF NOT EXISTS idx_wf_ver_phase_recommendation_reason
                     ON project.workflow_verification_phase_results
                     ((result_json->'recommendation_recommended_state'->>'recommendation_reason'));
                 CREATE INDEX IF NOT EXISTS idx_wf_ver_phase_snapshot_id
                     ON project.workflow_verification_phase_results
                     ((result_json->>'snapshot_id'));
                 CREATE INDEX IF NOT EXISTS idx_wf_ver_phase_severity_gin
                     ON project.workflow_verification_phase_results
                     USING GIN ((result_json->'summary'->'assertions_failed_by_severity'));
               END IF;
             END
             $wfver$;",
        )
        .await
        .map_err(|e| {
            format!(
                "Plan 06 Step 3 wf-ver expression indexes create failed: {}",
                e
            )
        })?;

        // spec-multi-app Stream B: project.apps — the registry of the apps on this
        // machine. It has no tenant column.
        //
        // Authored declaratively in `atlas/schema.hcl`; mirrored here as a
        // CREATE TABLE IF NOT EXISTS self-heal so a fresh PG without Atlas
        // applied still boots cleanly. The runner's spec API depends on this
        // table being present from the first /apps/* request.
        conn.batch_execute(
            "CREATE SCHEMA IF NOT EXISTS project; \
             CREATE TABLE IF NOT EXISTS project.apps ( \
                 app_id            TEXT PRIMARY KEY, \
                 repo_root         TEXT NOT NULL, \
                 ui_bridge_url     TEXT NOT NULL, \
                 display_name      TEXT NOT NULL, \
                 created_at_ms     BIGINT NOT NULL, \
                 last_seen_at_ms   BIGINT NOT NULL, \
                 auth_required     BOOLEAN DEFAULT false, \
                 red_threshold     DOUBLE PRECISION DEFAULT 0.5 CHECK (red_threshold >= 0.0 AND red_threshold <= 1.0), \
                 yellow_threshold  DOUBLE PRECISION DEFAULT 0.8 CHECK (yellow_threshold >= 0.0 AND yellow_threshold <= 1.0), \
                 update_strategy   TEXT NOT NULL DEFAULT 'pull_only', \
                 build_command     TEXT, \
                 start_command     TEXT \
             ); \
             ALTER TABLE project.apps ADD COLUMN IF NOT EXISTS auth_required    BOOLEAN NOT NULL DEFAULT false; \
             ALTER TABLE project.apps ADD COLUMN IF NOT EXISTS red_threshold    DOUBLE PRECISION NOT NULL DEFAULT 0.5; \
             ALTER TABLE project.apps ADD COLUMN IF NOT EXISTS yellow_threshold DOUBLE PRECISION NOT NULL DEFAULT 0.8; \
             ALTER TABLE project.apps ADD COLUMN IF NOT EXISTS update_strategy  TEXT NOT NULL DEFAULT 'pull_only'; \
             ALTER TABLE project.apps ADD COLUMN IF NOT EXISTS build_command    TEXT; \
             ALTER TABLE project.apps ADD COLUMN IF NOT EXISTS start_command    TEXT; \
             CREATE INDEX IF NOT EXISTS idx_apps_last_seen \
                 ON project.apps (last_seen_at_ms DESC);",
        )
        .await
        .map_err(|e| format!("Stream B project.apps self-heal failed: {}", e))?;

        // B v1 Polish Step 1c: backfill threshold columns if apps table already exists.
        // Idempotent: UPDATE WHERE IS NULL only affects rows missing the columns after ADD COLUMN IF NOT EXISTS.
        conn.batch_execute(
            "DO $$
             BEGIN
               IF EXISTS (
                 SELECT 1 FROM information_schema.tables
                 WHERE table_schema = 'project' AND table_name = 'apps'
               ) THEN
                 ALTER TABLE project.apps
                     ADD COLUMN IF NOT EXISTS auth_required BOOLEAN DEFAULT false;
                 ALTER TABLE project.apps
                     ADD COLUMN IF NOT EXISTS red_threshold DOUBLE PRECISION DEFAULT 0.5;
                 ALTER TABLE project.apps
                     ADD COLUMN IF NOT EXISTS yellow_threshold DOUBLE PRECISION DEFAULT 0.8;
                 -- Backfill existing rows with defaults (no-op if columns already populated)
                 UPDATE project.apps SET auth_required = false WHERE auth_required IS NULL;
                 UPDATE project.apps SET red_threshold = 0.5 WHERE red_threshold IS NULL;
                 UPDATE project.apps SET yellow_threshold = 0.8 WHERE yellow_threshold IS NULL;
               END IF;
             END $$;",
        )
        .await
        .map_err(|e| {
            format!(
                "B v1 Polish project.apps auth/threshold backfill failed: {}",
                e
            )
        })?;

        // fleet-fresh P3: project.app_deploy_state — per-(device, app) deployment
        // outcome written by the auto-fresh engine (fleet.rs), read by the P4
        // dispatcher on the web side. Same self-heal posture as project.apps
        // above (project.* is runner-authored; the coord.* alembic-sole-authority
        // rule does not apply here).
        //
        // MIRROR DDL: the web alembic revision `app_deploy_state_tracking`
        // carries an equivalent CREATE for migrator-first fresh DBs — keep
        // the two in lockstep (columns, CHECK, indexes) or whichever side
        // creates the table first strands the other's expectations
        // (review blocker 2 of the fleet-fresh pre-PR pass).
        conn.batch_execute(
            "CREATE TABLE IF NOT EXISTS project.app_deploy_state ( \
                 device_id    UUID NOT NULL, \
                 app_id       TEXT NOT NULL, \
                 deployed_sha TEXT, \
                 freshness    TEXT NOT NULL DEFAULT 'failed', \
                 deployed_at  TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 last_error   TEXT, \
                 updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 PRIMARY KEY (device_id, app_id) \
             ); \
             ALTER TABLE project.app_deploy_state \
                 ADD COLUMN IF NOT EXISTS deployed_at TIMESTAMPTZ NOT NULL DEFAULT now(); \
             ALTER TABLE project.app_deploy_state \
                 DROP CONSTRAINT IF EXISTS app_deploy_state_freshness_check; \
             ALTER TABLE project.app_deploy_state \
                 ADD CONSTRAINT app_deploy_state_freshness_check \
                 CHECK (freshness IN ('fresh', 'building', 'failed')); \
             CREATE INDEX IF NOT EXISTS ix_app_deploy_state_app_id \
                 ON project.app_deploy_state (app_id); \
             CREATE INDEX IF NOT EXISTS ix_app_deploy_state_fresh_hosts \
                 ON project.app_deploy_state (device_id) WHERE freshness = 'fresh';",
        )
        .await
        .map_err(|e| format!("fleet-fresh app_deploy_state self-heal failed: {}", e))?;

        // runner-centric session-PR dropdown: project.session_prs — the
        // per-session PR-status projection the Terminal zone-header dropdown
        // reads (`commands::session_info::session_info_get` →
        // `session_pr_ops::list_session_prs`). Written by the runner-local
        // attribution reconciler (`session_pr_reconciler`), which resolves
        // "which PRs did session S open" from the `Session-Id: <id>` git
        // trailer every commit carries, then hydrates open/merged status from
        // the GitHub API.
        //
        // DELIBERATE POSTURE — a SINGLE-CONSUMER, RUNNER-LOCAL PROJECTION.
        // Unlike `project.app_deploy_state` above, this table is BOTH written
        // AND read only by the local runner: there is NO cross-component
        // reader (no web/coord side) to keep in lockstep. So — intentionally —
        // it has NO companion web alembic migration and is intentionally
        // absent from `atlas/schema.hcl` / `schema.pg.sql.generated`; this
        // CREATE TABLE IF NOT EXISTS self-heal is its sole authority. Schema
        // `project` (NOT `runner.` — that namespace is CI-retired via
        // `forbid-runner-schema.yml`).
        //
        // LAND-SIGNAL CASCADE columns (`land_signal`, `land_reason`,
        // `landed_at`) are added by the `ADD COLUMN IF NOT EXISTS` block
        // below, matching the `project.apps` self-heal idiom above. They exist
        // because "landed" is NOT GitHub's `merged` boolean on this fleet:
        // coord fast-forward lands are the majority of landings and leave
        // `merged=false` / `state=closed`. Same single-consumer posture — no
        // companion web alembic revision for these columns either.
        conn.batch_execute(
            "CREATE TABLE IF NOT EXISTS project.session_prs ( \
                 claude_session_id UUID        NOT NULL, \
                 repo              TEXT        NOT NULL, \
                 pr_number         BIGINT      NOT NULL, \
                 head_branch       TEXT, \
                 pr_state          TEXT, \
                 merged            BOOLEAN     NOT NULL DEFAULT false, \
                 merged_at         TIMESTAMPTZ, \
                 land_signal       TEXT, \
                 land_reason       TEXT, \
                 landed_at         TIMESTAMPTZ, \
                 created_at        TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 updated_at        TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 PRIMARY KEY (claude_session_id, repo, pr_number) \
             ); \
             ALTER TABLE project.session_prs ADD COLUMN IF NOT EXISTS land_signal TEXT; \
             ALTER TABLE project.session_prs ADD COLUMN IF NOT EXISTS land_reason TEXT; \
             ALTER TABLE project.session_prs ADD COLUMN IF NOT EXISTS landed_at   TIMESTAMPTZ; \
             CREATE INDEX IF NOT EXISTS ix_session_prs_session \
                 ON project.session_prs (claude_session_id);",
        )
        .await
        .map_err(|e| format!("session_prs projection self-heal failed: {}", e))?;

        // Plan `2026-05-14-atlas-wave-6-triage` Phase 3a: the six Atlas-owned
        // tables live in `atlas_managed`, which Atlas owns wholly, and every
        // runner query addresses them schema-qualified there. No alembic
        // revision moves them, so this moves (or merges, verified row by row
        // and never dropping a row that did not make it across) any
        // `project.<t>` copy — an alembic-built DB's frozen regression_*
        // tables, a user's embedded cluster built from an older
        // `schema.pg.sql.generated`, or a shared DB an older binary touched.
        // It must run before the app_id backfill below, which addresses
        // `atlas_managed.proposal_events`.
        //
        // Never fatal: the pass logs its own per-table report (ERROR for any
        // table left behind, or for a pass that could not run) and boot
        // continues. `atlas_managed` is deliberately NOT on the search_path,
        // so a query against a table left behind fails loudly on its own
        // instead of binding the leftover copy.
        let _moved = atlas_managed_move::migrate_atlas_managed_tables(conn).await;

        // Then create any of the six a database lacks entirely — an embedded
        // cluster built from a dump older than `spec_proposals` /
        // `proposal_events` never gets them from `apply_canonical_schema`,
        // which runs only on a fresh cluster. The DDL is Atlas's own, read
        // from the bundled dump; a legacy copy the move left behind is never
        // shadowed by an empty twin. Never fatal, like the move.
        let _created = atlas_managed_provision::create_missing_atlas_managed_tables(conn).await;

        // project.scheduled_tasks.conditions (JSONB) — the task's
        // ScheduleConditions. AUTHORED by qontinui-web alembic revision
        // `sched_cond_01_scheduled_tasks_conditions` (the table is in web's
        // chain, not the runner's); mirrored here as a gated
        // `ADD COLUMN IF NOT EXISTS` because an embedded Postgres (an end-user
        // install) has no alembic and was provisioned from the bundled schema
        // dump once, at creation — without this, a runner reading the column
        // would fail every scheduled-task query on every such existing install.
        // The alembic revision is itself `IF NOT EXISTS`, so whichever runs
        // first, the other is a no-op. Gated on the table existing (on a
        // database with no canonical schema yet this is skipped, and the
        // schema apply creates the column) AND on the column being absent:
        // `ALTER TABLE` takes an ACCESS EXCLUSIVE lock and needs table
        // ownership even when `IF NOT EXISTS` makes it a no-op, so on every
        // boot after the first it must not run at all.
        conn.batch_execute(
            "DO $$
             BEGIN
               IF EXISTS (
                 SELECT 1 FROM information_schema.tables
                 WHERE table_schema = 'project' AND table_name = 'scheduled_tasks'
               ) AND NOT EXISTS (
                 SELECT 1 FROM information_schema.columns
                 WHERE table_schema = 'project' AND table_name = 'scheduled_tasks'
                   AND column_name = 'conditions'
               ) THEN
                 ALTER TABLE project.scheduled_tasks
                     ADD COLUMN IF NOT EXISTS conditions JSONB;
               END IF;
             END $$;",
        )
        .await
        .map_err(|e| format!("scheduled_tasks.conditions self-heal failed: {}", e))?;

        // project.scheduled_tasks managed key + per-task timezone. AUTHORED by
        // qontinui-web alembic revision `recurring_agents_01_coord_tables`
        // (plan 2026-10-29-recurring-agents-declared-in-coord-reconciled-by-runner
        // Phase 2): six nullable, undefaulted columns — `managed_source`,
        // `managed_tenant_id` (UUID), `managed_agent`, `managed_version`,
        // `managed_digest`, `timezone` — and the UNIQUE partial index
        // `uq_scheduled_tasks_managed_key`. Mirrored here for the same reason
        // as `conditions` above: an embedded Postgres never runs alembic, and
        // every scheduled-task query now names these columns. Same gating:
        // the ALTER runs only when the table exists AND a column is missing,
        // the CREATE INDEX only when the table exists AND no VALID index of
        // that name exists (an invalid one is dropped first),
        // so a warm boot takes no lock. The index spells alembic's predicate
        // EXACTLY — the managed upsert's `ON CONFLICT` (MANAGED_KEY_CONFLICT in
        // `scheduler.rs`) must infer it as the arbiter. Not CONCURRENTLY: a DO
        // block is a transaction, and an embedded install's table is small.
        conn.batch_execute(
            "DO $$
             BEGIN
               IF EXISTS (
                 SELECT 1 FROM information_schema.tables
                 WHERE table_schema = 'project' AND table_name = 'scheduled_tasks'
               ) AND (
                 SELECT count(*) FROM information_schema.columns
                 WHERE table_schema = 'project' AND table_name = 'scheduled_tasks'
                   AND column_name IN ('managed_source', 'managed_tenant_id',
                                       'managed_agent', 'managed_version',
                                       'managed_digest', 'timezone')
               ) < 6 THEN
                 ALTER TABLE project.scheduled_tasks
                     ADD COLUMN IF NOT EXISTS managed_source TEXT,
                     ADD COLUMN IF NOT EXISTS managed_tenant_id UUID,
                     ADD COLUMN IF NOT EXISTS managed_agent TEXT,
                     ADD COLUMN IF NOT EXISTS managed_version INTEGER,
                     ADD COLUMN IF NOT EXISTS managed_digest TEXT,
                     ADD COLUMN IF NOT EXISTS timezone TEXT;
               END IF;
               -- An INVALID index (a killed CREATE INDEX CONCURRENTLY, e.g.
               -- alembic's) is listed by pg_indexes but is no ON CONFLICT
               -- arbiter: drop it so the CREATE below rebuilds it.
               IF EXISTS (
                 SELECT 1 FROM pg_index i
                 JOIN pg_class c ON c.oid = i.indexrelid
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = 'project'
                   AND c.relname = 'uq_scheduled_tasks_managed_key'
                   AND NOT i.indisvalid
               ) THEN
                 DROP INDEX IF EXISTS project.uq_scheduled_tasks_managed_key;
               END IF;
               IF EXISTS (
                 SELECT 1 FROM information_schema.tables
                 WHERE table_schema = 'project' AND table_name = 'scheduled_tasks'
               ) AND NOT EXISTS (
                 SELECT 1 FROM pg_index i
                 JOIN pg_class c ON c.oid = i.indexrelid
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = 'project'
                   AND c.relname = 'uq_scheduled_tasks_managed_key'
                   AND i.indisvalid
               ) THEN
                 CREATE UNIQUE INDEX IF NOT EXISTS uq_scheduled_tasks_managed_key
                     ON project.scheduled_tasks (managed_source, managed_tenant_id, managed_agent)
                     WHERE managed_source IS NOT NULL
                       AND managed_tenant_id IS NOT NULL
                       AND managed_agent IS NOT NULL;
               END IF;
             END $$;",
        )
        .await
        .map_err(|e| format!("scheduled_tasks managed-key self-heal failed: {}", e))?;

        // project.phase_token_usage.cost_source / .cost_microusd — the
        // sub-cent cost of an AI call and where it came from (reported by the
        // provider vs estimated from the price table). AUTHORED by qontinui-web
        // alembic revision `kpi_01_phase_token_usage_cost_precision` (plan
        // 2026-10-09-kpi-telemetry-and-dashboards, Phase 0); mirrored here as a
        // gated `ADD COLUMN IF NOT EXISTS` for the same reason as
        // `scheduled_tasks.conditions` above — an embedded Postgres has no
        // alembic, and `create_phase_token_usage_with_cache` writes both
        // columns on every AI call. The alembic revision is itself
        // `IF NOT EXISTS` and guards its two CHECKs on `pg_constraint`, as this
        // does with the SAME constraint names, so whichever runs first the other is
        // a no-op. Gated on the table existing and on a column being absent, so
        // the ACCESS EXCLUSIVE `ALTER TABLE` does not run on every boot.
        // The check-then-add is not atomic: two runners booting against one
        // shared Postgres can both see the constraint absent, and the loser's
        // ADD would raise. Each ALTER therefore swallows exactly the
        // already-exists error (`duplicate_object` / `duplicate_column`), so a
        // lost race is a no-op rather than a degraded boot.
        conn.batch_execute(
            "DO $$
             BEGIN
               IF EXISTS (
                 SELECT 1 FROM information_schema.tables
                 WHERE table_schema = 'project' AND table_name = 'phase_token_usage'
               ) AND (
                 NOT EXISTS (
                   SELECT 1 FROM information_schema.columns
                   WHERE table_schema = 'project' AND table_name = 'phase_token_usage'
                     AND column_name = 'cost_source'
                 ) OR NOT EXISTS (
                   SELECT 1 FROM information_schema.columns
                   WHERE table_schema = 'project' AND table_name = 'phase_token_usage'
                     AND column_name = 'cost_microusd'
                 )
               ) THEN
                 BEGIN
                   ALTER TABLE project.phase_token_usage
                       ADD COLUMN IF NOT EXISTS cost_source TEXT NULL,
                       ADD COLUMN IF NOT EXISTS cost_microusd BIGINT NULL;
                 EXCEPTION WHEN duplicate_column THEN NULL;
                 END;
               END IF;
               IF EXISTS (
                 SELECT 1 FROM information_schema.columns
                 WHERE table_schema = 'project' AND table_name = 'phase_token_usage'
                   AND column_name = 'cost_source'
               ) AND NOT EXISTS (
                 SELECT 1 FROM pg_constraint
                 WHERE conname = 'ck_phase_token_usage_cost_source'
                   AND conrelid = to_regclass('project.phase_token_usage')
               ) THEN
                 BEGIN
                   ALTER TABLE project.phase_token_usage
                       ADD CONSTRAINT ck_phase_token_usage_cost_source
                       CHECK (cost_source IN ('reported', 'estimated'));
                 EXCEPTION WHEN duplicate_object THEN NULL;
                 END;
               END IF;
               IF EXISTS (
                 SELECT 1 FROM information_schema.columns
                 WHERE table_schema = 'project' AND table_name = 'phase_token_usage'
                   AND column_name = 'cost_microusd'
               ) AND NOT EXISTS (
                 SELECT 1 FROM pg_constraint
                 WHERE conname = 'ck_phase_token_usage_cost_microusd_nonneg'
                   AND conrelid = to_regclass('project.phase_token_usage')
               ) THEN
                 BEGIN
                   ALTER TABLE project.phase_token_usage
                       ADD CONSTRAINT ck_phase_token_usage_cost_microusd_nonneg
                       CHECK (cost_microusd IS NULL OR cost_microusd >= 0);
                 EXCEPTION WHEN duplicate_object THEN NULL;
                 END;
               END IF;
             END $$;",
        )
        .await
        .map_err(|e| format!("phase_token_usage cost columns self-heal failed: {}", e))?;

        // spec-multi-app Stream E.1: backfill `app_id` onto
        // atlas_managed.proposal_events. The table predates the multi-tenant
        // model, so existing rows are migrated under the bootstrap app_id
        // `qontinui-runner` (matching Stream F's bootstrap registration).
        //
        // Gated on table existence — on a database where
        // atlas_managed.proposal_events is still missing (the create step
        // above failed), this whole block is a no-op. The gate reads
        // `pg_class` for an ordinary or partitioned table, the same check the
        // move uses: `information_schema.tables` also lists views. Embedded
        // clusters built from the current schema.pg.sql.generated DO have it,
        // already with app_id. Atlas owns the CREATE TABLE; the self-heal
        // owns the app_id column migration once the table exists. Wrapped in a PL/pgSQL DO block so
        // the table-existence check + locking + ALTER run in one round-trip
        // and skip cleanly when the table isn't present. ACCESS EXCLUSIVE
        // prevents any concurrent writer from inserting a NULL row between the
        // backfill and the NOT NULL constraint flip. Idempotent: `ADD COLUMN
        // IF NOT EXISTS` + the `SET NOT NULL` becomes a no-op on a subsequent
        // boot because the backfill keeps the column dense.
        conn.batch_execute(
            "DO $$
             BEGIN
               IF EXISTS (
                 SELECT 1 FROM pg_catalog.pg_class c
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = 'atlas_managed' AND c.relname = 'proposal_events'
                   AND c.relkind IN ('r', 'p')
               ) THEN
                 LOCK TABLE atlas_managed.proposal_events IN ACCESS EXCLUSIVE MODE;
                 ALTER TABLE atlas_managed.proposal_events
                     ADD COLUMN IF NOT EXISTS app_id TEXT;
                 UPDATE atlas_managed.proposal_events SET app_id = 'qontinui-runner'
                     WHERE app_id IS NULL;
                 ALTER TABLE atlas_managed.proposal_events ALTER COLUMN app_id SET NOT NULL;
                 CREATE INDEX IF NOT EXISTS idx_proposal_events_app_id
                     ON atlas_managed.proposal_events(app_id);
                 CREATE INDEX IF NOT EXISTS idx_proposal_events_app_id_at_ms
                     ON atlas_managed.proposal_events(app_id, at DESC);
               END IF;
             END $$;",
        )
        .await
        .map_err(|e| format!("Stream E.1 proposal_events.app_id self-heal failed: {}", e))?;

        // atlas_managed.spec_proposals gains `app_id` (plan
        // `2026-11-06-what-the-fleet-records-and-advertises-matches-what-actually-ran`,
        // Phase 3): every proposal belongs to the app whose scan queued it, and
        // the sweep, list, execute lookup and dedup index are scoped by it.
        // Before it, `post_sweep_pending` swept EVERY app's pending rows with the
        // requesting app's specs root and page locks.
        //
        // Same shape and same reasoning as the proposal_events block above: Atlas
        // owns the CREATE TABLE, this self-heal owns the column on a database
        // created before it. Legacy rows carry no app and are filed under the
        // bootstrap app id `qontinui-runner`, as proposal_events' were. The
        // dedup index moves to `(app_id, kind, COALESCE(pathname, spec_id))` —
        // a new name, so the swap is two idempotent statements; legacy rows
        // were unique without `app_id`, so they stay unique with it. Gated on
        // the table existing (a database Atlas never touched is untouched) AND
        // on there being something to heal: `app_id` missing or nullable, the
        // old index still there, or the new one not yet. The block takes an
        // ACCESS EXCLUSIVE lock and runs DDL, so, as with the
        // `scheduled_tasks.conditions` heal above, on every boot after the
        // first it must not run at all.
        conn.batch_execute(&spec_proposals_app_id_heal_sql("atlas_managed"))
            .await
            .map_err(|e| format!("spec_proposals.app_id self-heal failed: {}", e))?;

        // Approach-D Conductor/Engine Phase 1 — runner-owned `orchestration`
        // schema (durable run + subtask DAG ledger).
        //
        // Authored declaratively in `atlas/schema.hcl`; mirrored here as a
        // CREATE SCHEMA / CREATE TABLE IF NOT EXISTS self-heal (same idiom as
        // `project.apps` above) so a fresh PG without Atlas applied still boots
        // the conductor loop. This is a runner-owned namespace — NOT a coord.*
        // table — so there is no alembic migration and no `require_table` here;
        // the runner heals the shape itself.
        //
        // `subtasks.artifact` stores a serde-serialized `CompletionReport`
        // (see `database/pg/completion_reports.rs`); `produced_by` is the
        // elaborating parent task_id (null for DESIGN-origin rows) and is the
        // idempotent splice key used by progressive elaboration (Phase 4).
        // `runs.status_reason` is why a run left `running` (fatal error, stall
        // pattern, DESIGN failure, stop request) — written by the conductor's
        // every terminal exit so the row never lies `running` for a dead run.
        // `runs.config` is the serialized `OrchestrationRunConfig` and
        // `runs.owner_instance` the runner instance that started the run; the
        // boot sweep relaunches only its own `running` rows at their original
        // knobs. `subtasks.restart_resets` counts the times the sweep put a
        // lost worker's row back to `submitted` (bounded at 2).
        // `subtasks.state_reason` is why a row reached `failed` (a failed
        // dependency, a refusal, a lost worker); a failed run names its rows'.
        conn.batch_execute(
            "CREATE SCHEMA IF NOT EXISTS orchestration; \
             CREATE TABLE IF NOT EXISTS orchestration.runs ( \
                 run_id     UUID PRIMARY KEY, \
                 goal       TEXT NOT NULL, \
                 recipe     TEXT, \
                 phases     TEXT[] NOT NULL DEFAULT '{}', \
                 status     TEXT NOT NULL, \
                 status_reason TEXT, \
                 created_at TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 updated_at TIMESTAMPTZ NOT NULL DEFAULT now() \
             ); \
             ALTER TABLE orchestration.runs ADD COLUMN IF NOT EXISTS status_reason TEXT; \
             ALTER TABLE orchestration.runs ADD COLUMN IF NOT EXISTS config JSONB; \
             ALTER TABLE orchestration.runs ADD COLUMN IF NOT EXISTS owner_instance TEXT; \
             CREATE TABLE IF NOT EXISTS orchestration.subtasks ( \
                 task_id         TEXT NOT NULL, \
                 run_id          UUID NOT NULL REFERENCES orchestration.runs(run_id) ON DELETE CASCADE, \
                 idx             INTEGER NOT NULL, \
                 title           TEXT NOT NULL, \
                 brief           TEXT NOT NULL, \
                 phase           TEXT NOT NULL, \
                 repo            TEXT, \
                 depends_on      TEXT[] NOT NULL DEFAULT '{}', \
                 expected_output TEXT NOT NULL, \
                 emits_subtasks  BOOLEAN NOT NULL DEFAULT false, \
                 state           TEXT NOT NULL, \
                 task_run_id     UUID, \
                 artifact        JSONB, \
                 produced_by     TEXT, \
                 gate_id         TEXT, \
                 gate_status     TEXT, \
                 created_at      TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 PRIMARY KEY (run_id, task_id) \
             ); \
             ALTER TABLE orchestration.subtasks ADD COLUMN IF NOT EXISTS gate_id TEXT; \
             ALTER TABLE orchestration.subtasks ADD COLUMN IF NOT EXISTS gate_status TEXT; \
             ALTER TABLE orchestration.subtasks ADD COLUMN IF NOT EXISTS restart_resets INTEGER NOT NULL DEFAULT 0; \
             ALTER TABLE orchestration.subtasks ADD COLUMN IF NOT EXISTS state_reason TEXT; \
             CREATE INDEX IF NOT EXISTS idx_orchestration_subtasks_run \
                 ON orchestration.subtasks (run_id, idx); \
             CREATE INDEX IF NOT EXISTS idx_orchestration_subtasks_produced_by \
                 ON orchestration.subtasks (run_id, produced_by);",
        )
        .await
        .map_err(|e| format!("Phase 1 orchestration schema self-heal failed: {}", e))?;

        // Operator review of a session's changes — read hunks and review
        // notes. Plan
        // `2026-09-20-terminal-page-review-notes-become-prompts-and-prompt-matrix-fan-out`
        // Phase 3. Runner-native `project.*` tables, NOT re-homed ones; see
        // `session_review.rs`.
        conn.batch_execute(session_review::SESSION_REVIEW_DDL)
            .await
            .map_err(|e| format!("session review schema self-heal failed: {}", e))?;

        // P3 of plan
        // `2026-08-18-runner-embedded-pg-parity-and-coord-http-migration`:
        // provision the 12 machine-local tables re-homed out of `coord.*`
        // into `project.*`. See [`REHOMED_MACHINE_LOCAL_TABLES`] for the list
        // and [`MACHINE_LOCAL_TABLES_DDL`] for the per-column provenance.
        //
        // This is the load-bearing half of the re-home: the runner ships a
        // private per-machine PostgreSQL, alembic (the sole author of
        // `coord.*`) never runs on a user's box, so without this DDL a fresh
        // embedded cluster has none of these tables and re-qualifying the SQL
        // would change nothing.
        conn.batch_execute(MACHINE_LOCAL_TABLES_DDL)
            .await
            .map_err(|e| format!("P3 machine-local project.* self-heal failed: {}", e))?;

        Ok(())
    }

    /// Hand the pool its process-lived background runtime. The breaker's prober
    /// runs there (and starts now if the runner booted degraded); without it a
    /// prober would have nowhere to run but a caller's runtime. Called once by
    /// `start_server`, which runs on the API's runtime for the life of the
    /// process.
    pub fn start_background(&self, handle: tokio::runtime::Handle) {
        self.pool.start_background(handle);
    }

    // ========================================================================
    // Execution State Snapshots
    // ========================================================================

    /// Record a state snapshot for replay / observability.
    pub async fn record_state_snapshot(
        &self,
        execution_id: &str,
        span_id: &str,
        snapshot_ts: &str,
        state_type: &str,
        summary: Option<&str>,
        context_json: Option<&str>,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        conn.execute(
            r#"INSERT INTO execution_state_snapshots
               (execution_id, span_id, snapshot_ts, state_type, summary, context_json)
               VALUES ($1, $2, $3::text::timestamptz, $4, $5, $6)"#,
            &[
                &execution_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &span_id,
                &snapshot_ts,
                &state_type,
                &summary as &(dyn tokio_postgres::types::ToSql + Sync),
                &context_json as &(dyn tokio_postgres::types::ToSql + Sync),
            ],
        )
        .await
        .map_err(|e| format!("PG record_state_snapshot: {}", e))?;
        Ok(())
    }

    /// Query execution state snapshots for replay.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_state_snapshots(
        &self,
        execution_id: &str,
    ) -> Result<Vec<serde_json::Value>, String> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = client
            .query(
                "SELECT id, execution_id, span_id, snapshot_ts, state_type, summary, context_json, created_at
                 FROM execution_state_snapshots
                 WHERE execution_id = $1
                 ORDER BY snapshot_ts ASC",
                &[&execution_id as &(dyn tokio_postgres::types::ToSql + Sync)],
            )
            .await
            .map_err(|e| format!("Failed to query snapshots: {}", e))?;

        Ok(rows
            .iter()
            .map(|row| {
                serde_json::json!({
                    "id": row.get::<usize, i64>(0),
                    "execution_id": row.get::<usize, String>(1),
                    "span_id": row.get::<usize, String>(2),
                    "snapshot_ts": row.get::<usize, String>(3),
                    "state_type": row.get::<usize, String>(4),
                    "summary": row.get::<usize, Option<String>>(5),
                    "context_json": row.get::<usize, Option<String>>(6),
                    "created_at": row.get::<usize, String>(7),
                })
            })
            .collect())
    }

    /// Assert that a PG table exists, hard-failing if it doesn't.
    ///
    /// alembic (qontinui-web) is the sole author of the `coord.*` schema the
    /// runner connects to. The runner no longer self-heals those tables; it
    /// requires them to be present and fails fast with an actionable message
    /// if the alembic migrations haven't been applied.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn require_table(&self, schema: &str, table: &str) -> Result<(), String> {
        let conn = self.pool.get().await.map_err(|e| format!("PG pool: {e}"))?;
        let row = conn
            .query_one(
                "SELECT count(*) FROM information_schema.tables \
                 WHERE table_schema = $1 AND table_name = $2",
                &[&schema, &table],
            )
            .await
            .map_err(|e| format!("check {schema}.{table}: {e}"))?;
        let n: i64 = row.get(0);
        if n == 0 {
            return Err(format!(
                "missing PG table {schema}.{table} — run alembic migrations before starting"
            ));
        }
        Ok(())
    }

    /// Get a reference to the connection pool. Every checkout through it goes
    /// through the PG circuit breaker.
    pub fn pool(&self) -> &GuardedPool {
        &self.pool
    }

    /// A `PgDb` on a FRESH database of its own, for an async (`#[tokio::test]`)
    /// test. The database comes from the test harness
    /// ([`crate::embedded_pg::test_harness`]): the runner's bundled PostgreSQL,
    /// booted once per test process, cloned from [`PGDB_TEST_TEMPLATE`] — the
    /// full schema plus what [`PgDb::new`] self-provisions. It is dropped with
    /// the returned `PgDb`.
    ///
    /// Panics with the harness's boot error when the cluster cannot start: a
    /// database test that cannot get its database fails; it is never skipped.
    #[cfg(test)]
    pub async fn new_for_test() -> std::sync::Arc<Self> {
        let database =
            crate::embedded_pg::test_harness::fresh_database_from(&PGDB_TEST_TEMPLATE).await;
        std::sync::Arc::new(Self::for_test_database(database))
    }

    /// [`new_for_test`](Self::new_for_test) for a SYNCHRONOUS (`#[test]`)
    /// test — and safe inside a `#[tokio::test]` too: the database is made on
    /// the harness's own runtime thread, and building the pool does no I/O, so
    /// no runtime is nested. The pool connects lazily, on whichever runtime the
    /// test then drives it from.
    #[cfg(test)]
    pub fn new_blocking_for_test() -> std::sync::Arc<Self> {
        let database =
            crate::embedded_pg::test_harness::fresh_database_from_blocking(&PGDB_TEST_TEMPLATE);
        std::sync::Arc::new(Self::for_test_database(database))
    }

    /// The connection URL of the harness database behind a
    /// [`new_for_test`](Self::new_for_test) `PgDb`, for a test that must open
    /// its own connection to the same database (for example as another role).
    /// Panics on a `PgDb` the harness did not make.
    #[cfg(test)]
    pub fn test_database_url(&self) -> &str {
        self.test_database
            .as_ref()
            .expect("test_database_url: this PgDb was not made by new_for_test")
            .url()
    }

    /// A `PgDb` on `database`, which [`PGDB_TEST_TEMPLATE`] already
    /// provisioned — so it builds the pool only, and does not re-run
    /// [`verify_and_provision`](Self::verify_and_provision) per test.
    #[cfg(test)]
    fn for_test_database(database: crate::embedded_pg::test_harness::TestDatabase) -> Self {
        let pool = Self::build_pool(database.url())
            .unwrap_or_else(|e| panic!("PgDb pool for the test database {}: {e}", database.name()));
        let mut db = Self::from_pool(pool);
        db.test_database = Some(database);
        db
    }

    /// Test-only: create a PgDb with a pool that will error on any actual
    /// query. Use this for unit tests that need a `LoopContext` or
    /// `CompensationManager` but never actually call database methods.
    /// Any attempt to `pool.get()` returns an immediate error because
    /// the underlying manager has an unreachable host.
    #[cfg(test)]
    pub fn new_noop_for_test() -> std::sync::Arc<Self> {
        use deadpool_postgres::{Config, Runtime};

        let mut cfg = Config::new();
        cfg.host = Some("__noop_test_host_that_does_not_exist__".to_string());
        cfg.dbname = Some("noop".to_string());
        let pool = cfg
            .create_pool(Some(Runtime::Tokio1), tokio_postgres::NoTls)
            .expect("noop pool creation should not fail (no connection attempted)");
        std::sync::Arc::new(Self::from_pool(GuardedPool::new(pool)))
    }
}

#[cfg(test)]
mod test_seam_tests {
    //! The `PgDb` test seam, against the real bundled cluster the harness
    //! boots.

    use super::{PgDb, REHOMED_MACHINE_LOCAL_TABLES};

    async fn relation_exists(pg: &PgDb, relation: &str) -> bool {
        let conn = pg
            .pool()
            .get()
            .await
            .expect("checkout on the test database");
        conn.query_one("SELECT to_regclass($1) IS NOT NULL", &[&relation])
            .await
            .and_then(|row| row.try_get(0))
            .unwrap_or_else(|e| panic!("probe {relation}: {e}"))
    }

    /// A test `PgDb`'s database carries what `PgDb::new` self-provisions — not
    /// only the schema file's tables. Every relation probed here is absent from
    /// `schema.pg.sql.generated` (none of the re-homed machine-local tables is
    /// there as `project.*`), so each is present only because the template was
    /// provisioned by `PgDb::new`.
    #[tokio::test]
    async fn a_test_pgdb_carries_the_self_provisioned_tables() {
        let pg = PgDb::new_for_test().await;
        let rehomed = REHOMED_MACHINE_LOCAL_TABLES
            .iter()
            .map(|table| format!("project.{table}"));
        let self_healed = [
            "project.session_prs",
            "project.session_review_hunks",
            "project.session_review_notes",
            "orchestration.runs",
            "orchestration.subtasks",
        ]
        .into_iter()
        .map(str::to_string);
        for relation in self_healed.chain(rehomed) {
            assert!(
                relation_exists(&pg, &relation).await,
                "{relation} is missing: the PgDb test template was not provisioned by PgDb::new"
            );
        }
    }

    /// The blocking seam is safe inside a runtime — the nested-runtime panic
    /// its old body had (`task_runs.rs` hit it) cannot happen.
    #[tokio::test]
    async fn new_blocking_for_test_is_safe_inside_a_runtime() {
        let pg = PgDb::new_blocking_for_test();
        assert!(relation_exists(&pg, "project.apps").await);
    }

    /// The blocking seam still serves a synchronous test, which drives the
    /// pool from a runtime of its own.
    #[test]
    fn new_blocking_for_test_serves_a_synchronous_test() {
        let pg = PgDb::new_blocking_for_test();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime for the synchronous test");
        assert!(runtime.block_on(relation_exists(&pg, "project.apps")));
    }

    /// Each test `PgDb` is its own database: a row written through one is not
    /// visible through the next.
    #[tokio::test]
    async fn two_test_pgdbs_do_not_share_rows() {
        let first = PgDb::new_for_test().await;
        let second = PgDb::new_for_test().await;
        let writer = first.pool().get().await.expect("checkout");
        writer
            .batch_execute(
                "CREATE TABLE public.seam_isolation_probe (marker text); \
                 INSERT INTO public.seam_isolation_probe VALUES ('first')",
            )
            .await
            .expect("write through the first test PgDb");
        assert!(
            !relation_exists(&second, "public.seam_isolation_probe").await,
            "a table written through one test PgDb is visible through another"
        );
    }
}

/// Session-level advisory-lock key serializing
/// [`PgDb::verify_and_provision`]'s DDL across every runner booting against
/// one database ("qprovisn" in ASCII).
const PROVISION_LOCK_KEY: i64 = 0x7170_726f_7669_736e;

/// How long a boot waits for another runner's provisioning to finish before
/// provisioning unserialized, as every boot did before the lock existed. A
/// normal pass takes well under a second; the bound only stops a holder that
/// never finishes from stalling boot.
const PROVISION_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The provisioning lock as [`PgDb::verify_and_provision`] took it: held, or
/// not held because it could not be taken in time (logged at WARN).
///
/// Session-level rather than transaction-scoped because the steps are
/// separate statements and the `atlas_managed` move runs its own transaction
/// in between. The caller must pass the result to [`Self::release`] on every
/// path, and discard the connection when that returns `false`.
/// A pooled connection that is CLOSED (detached from the pool) when dropped,
/// unless [`Self::return_to_pool`] was called first. Holds the provision
/// lock's session, so no path — error, failed unlock, or a cancelled future —
/// can pool a session still holding it.
struct DetachUnlessReleased(Option<deadpool_postgres::Object>);

impl DetachUnlessReleased {
    fn object(&mut self) -> &mut deadpool_postgres::Object {
        self.0.as_mut().expect("connection present until drop")
    }

    fn client(&self) -> &tokio_postgres::Client {
        self.0.as_ref().expect("connection present until drop")
    }

    /// The lock was released: hand the connection back to the pool.
    fn return_to_pool(&mut self) {
        drop(self.0.take());
    }
}

impl Drop for DetachUnlessReleased {
    fn drop(&mut self) {
        if let Some(obj) = self.0.take() {
            drop(deadpool_postgres::Object::take(obj));
        }
    }
}

struct ProvisionLock {
    held: bool,
}

impl ProvisionLock {
    async fn acquire(conn: &tokio_postgres::Client) -> Self {
        let deadline = std::time::Instant::now() + PROVISION_LOCK_WAIT;
        loop {
            let taken = conn
                .query_one("SELECT pg_try_advisory_lock($1)", &[&PROVISION_LOCK_KEY])
                .await
                .and_then(|row| row.try_get::<_, bool>(0));
            match taken {
                Ok(true) => return Self { held: true },
                Ok(false) if std::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                Ok(false) => {
                    warn!(
                        "another runner held the schema-provisioning lock for {:?}; \
                         provisioning without it",
                        PROVISION_LOCK_WAIT
                    );
                    return Self { held: false };
                }
                Err(e) => {
                    warn!(
                        "could not take the schema-provisioning lock ({e}); \
                         provisioning without it"
                    );
                    return Self { held: false };
                }
            }
        }
    }

    /// Release the lock. `false` means a held lock may still be held by this
    /// session, so the connection must not go back to the pool.
    async fn release(self, conn: &tokio_postgres::Client) -> bool {
        if !self.held {
            return true;
        }
        match conn
            .query_one("SELECT pg_advisory_unlock($1)", &[&PROVISION_LOCK_KEY])
            .await
            .and_then(|row| row.try_get::<_, bool>(0))
        {
            Ok(true) => true,
            Ok(false) => {
                warn!("schema-provisioning lock was not held at release");
                false
            }
            Err(e) => {
                warn!("releasing the schema-provisioning lock failed: {e}");
                false
            }
        }
    }
}

/// Postgres-backed: concurrent first boots against one brand-new database all
/// provision cleanly. Without [`ProvisionLock`], `PgDb::new`s racing on a
/// fresh database can fail a `CREATE TABLE IF NOT EXISTS` step on the
/// catalog's unique index — two sessions both pass the existence check (plan
/// `2026-09-28-atlas-managed-follow-ups-embedded-provisioning-ci-and-script-hardening`,
/// item 5).
///
/// Each round boots against a fresh database from the embedded-pg test harness.
#[cfg(test)]
mod provision_lock_tests {
    use super::PgDb;
    use crate::embedded_pg::test_harness::fresh_database;

    /// Three boots at once, on each of three fresh databases: the race was
    /// intermittent, so one round proves little.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_first_boots_all_provision() {
        for round in 0..3 {
            let db = fresh_database().await;
            let boots: Vec<_> = (0..3)
                .map(|_| {
                    let url = db.url().to_string();
                    tokio::spawn(async move { PgDb::new(&url).await.map(|_| ()) })
                })
                .collect();
            let mut failures = Vec::new();
            for boot in boots {
                if let Err(e) = boot.await.expect("boot task") {
                    failures.push(e);
                }
            }
            drop(db);
            assert!(failures.is_empty(), "round {round}: {failures:?}");
        }
    }
}

/// The `spec_proposals.app_id` self-heal `verify_and_provision` runs (see the
/// comment there), for the `spec_proposals` table in `schema`. Production
/// heals `atlas_managed`; a test heals a scratch schema built in the legacy
/// shape. `schema` is an internal identifier, never caller input.
///
/// Gated on the table existing AND on there being something to heal (`app_id`
/// missing or nullable, the old dedup index still there, or the new one not
/// yet): the healing branch takes an ACCESS EXCLUSIVE lock, so a boot that
/// finds nothing to heal must not run it.
pub(crate) fn spec_proposals_app_id_heal_sql(schema: &str) -> String {
    format!(
        "DO $$
         BEGIN
           IF EXISTS (
             SELECT 1 FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = '{schema}' AND c.relname = 'spec_proposals'
               AND c.relkind IN ('r', 'p')
           ) AND (
             NOT EXISTS (
               SELECT 1 FROM information_schema.columns
               WHERE table_schema = '{schema}' AND table_name = 'spec_proposals'
                 AND column_name = 'app_id' AND is_nullable = 'NO'
             )
             OR to_regclass('{schema}.spec_proposals_kind_target_uniq') IS NOT NULL
             OR to_regclass('{schema}.spec_proposals_app_kind_target_uniq') IS NULL
           ) THEN
             LOCK TABLE {schema}.spec_proposals IN ACCESS EXCLUSIVE MODE;
             ALTER TABLE {schema}.spec_proposals
                 ADD COLUMN IF NOT EXISTS app_id TEXT;
             UPDATE {schema}.spec_proposals SET app_id = 'qontinui-runner'
                 WHERE app_id IS NULL;
             ALTER TABLE {schema}.spec_proposals ALTER COLUMN app_id SET NOT NULL;
             CREATE UNIQUE INDEX IF NOT EXISTS spec_proposals_app_kind_target_uniq
                 ON {schema}.spec_proposals (app_id, kind, (COALESCE(pathname, spec_id)));
             DROP INDEX IF EXISTS {schema}.spec_proposals_kind_target_uniq;
           END IF;
         END $$;"
    )
}

/// The `spec_proposals.app_id` self-heal against a scratch schema built in the
/// legacy shape (no `app_id`, the old dedup index), on the test harness's
/// bundled PostgreSQL (`PgDb::new_for_test`).
#[cfg(test)]
mod spec_proposals_heal_tests {
    use super::{spec_proposals_app_id_heal_sql, PgDb};

    /// The first boot files every legacy row under the bootstrap app, makes
    /// the column NOT NULL and swaps the dedup index. A second boot finds
    /// nothing to heal and takes no lock: it finishes under a 2 s
    /// `lock_timeout` while another connection holds ACCESS SHARE on the table.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_heal_files_legacy_rows_once_then_takes_no_lock() {
        let db = PgDb::new_for_test().await;
        let schema = format!("heal_test_{}", uuid::Uuid::new_v4().simple());
        let conn = db.pool().get().await.expect("pg conn");
        conn.batch_execute(&format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.spec_proposals (
                 id TEXT PRIMARY KEY, kind TEXT NOT NULL, pathname TEXT,
                 spec_id TEXT, status TEXT NOT NULL);
             CREATE UNIQUE INDEX spec_proposals_kind_target_uniq
                 ON {schema}.spec_proposals (kind, (COALESCE(pathname, spec_id)));
             INSERT INTO {schema}.spec_proposals (id, kind, pathname, status)
                 VALUES ('legacy-1', 'fullPage', '/a', 'queued');
             INSERT INTO {schema}.spec_proposals (id, kind, spec_id, status)
                 VALUES ('legacy-2', 'patch', 's', 'queued');"
        ))
        .await
        .expect("legacy-shaped table");

        let heal = spec_proposals_app_id_heal_sql(&schema);
        conn.batch_execute(&heal)
            .await
            .expect("the first boot heals");

        let filed: String = conn
            .query_one(
                &format!(
                    "SELECT string_agg(id || '=' || app_id, ',' ORDER BY id) \
                     FROM {schema}.spec_proposals"
                ),
                &[],
            )
            .await
            .and_then(|r| r.try_get(0))
            .expect("rows");
        assert_eq!(filed, "legacy-1=qontinui-runner,legacy-2=qontinui-runner");
        let nullable: String = conn
            .query_one(
                "SELECT is_nullable FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = 'spec_proposals' \
                   AND column_name = 'app_id'",
                &[&schema],
            )
            .await
            .and_then(|r| r.try_get(0))
            .expect("app_id column");
        assert_eq!(nullable, "NO");
        let indexes: Vec<String> = conn
            .query(
                "SELECT indexdef FROM pg_indexes WHERE schemaname = $1 \
                   AND tablename = 'spec_proposals' AND indexname LIKE 'spec_proposals_%' \
                 ORDER BY indexname",
                &[&schema],
            )
            .await
            .expect("indexes")
            .iter()
            .map(|r| r.try_get(0).expect("indexdef"))
            .collect();
        assert_eq!(indexes.len(), 2, "{indexes:?}");
        assert!(
            indexes
                .iter()
                .any(|d| d.contains("spec_proposals_app_kind_target_uniq")
                    && d.contains("(app_id, kind, COALESCE(pathname, spec_id))")),
            "{indexes:?}"
        );
        assert!(
            !indexes
                .iter()
                .any(|d| d.contains("spec_proposals_kind_target_uniq")),
            "the old dedup index is dropped: {indexes:?}"
        );

        let holder = db.pool().get().await.expect("a second pg conn");
        holder
            .batch_execute(&format!(
                "BEGIN; LOCK TABLE {schema}.spec_proposals IN ACCESS SHARE MODE;"
            ))
            .await
            .expect("hold ACCESS SHARE");
        let second = conn
            .batch_execute(&format!("SET lock_timeout = '2s'; {heal}"))
            .await;
        holder.batch_execute("COMMIT;").await.expect("release");
        conn.batch_execute(&format!(
            "RESET lock_timeout; DROP SCHEMA {schema} CASCADE;"
        ))
        .await
        .expect("cleanup");
        second.expect("a second boot finds nothing to heal and waits on no lock");
    }
}

#[cfg(test)]
mod machine_local_schema_tests {
    use super::{MACHINE_LOCAL_TABLES_DDL, REHOMED_MACHINE_LOCAL_TABLES};

    /// Every `database/pg` module whose SQL was re-homed by P3, paired with
    /// its source text. `include_str!` pins the *shipped* SQL, so this is a
    /// real regression guard and not a restatement of the constant below.
    ///
    /// `completion_reports.rs` left this list in Phase 4 of
    /// `2026-09-12-consolidate-local-orchestration-onto-conductor` although the
    /// FILE survives: every query in it went with the plan/task board, so what
    /// remains is the `CompletionReport` wire types and no SQL at all. Pinning
    /// a module with nothing to pin would assert only over a doc comment.
    const REHOMED_MODULE_SOURCES: [(&str, &str); 8] = [
        ("tasks.rs", include_str!("tasks.rs")),
        ("reviews.rs", include_str!("reviews.rs")),
        ("worktrees.rs", include_str!("worktrees.rs")),
        ("instances.rs", include_str!("instances.rs")),
        ("process_sessions.rs", include_str!("process_sessions.rs")),
        (
            "session_touched_files.rs",
            include_str!("session_touched_files.rs"),
        ),
        (
            "session_file_snapshots.rs",
            include_str!("session_file_snapshots.rs"),
        ),
        (
            "coordinator_decisions.rs",
            include_str!("coordinator_decisions.rs"),
        ),
    ];

    /// THE FRESH-CLUSTER CHECK. This is the test that would have caught the
    /// original defect: the runner issued SQL against `coord.*` tables that
    /// alembic — which never runs on an end-user box — was the sole author
    /// of, so on a fresh embedded cluster they simply did not exist. Assert
    /// the self-heal DDL provisions every re-homed table by name.
    #[test]
    fn self_heal_ddl_creates_every_rehomed_table() {
        for table in REHOMED_MACHINE_LOCAL_TABLES {
            let needle = format!("CREATE TABLE IF NOT EXISTS project.{} (", table);
            assert!(
                MACHINE_LOCAL_TABLES_DDL.contains(&needle),
                "self-heal DDL is missing `{}` — a fresh embedded cluster \
                 would have no such table and every statement against it \
                 would fail at runtime on a user's machine",
                needle
            );
        }
    }

    /// The DDL must not create anything the list does not declare, and vice
    /// versa — otherwise the list stops being a usable inventory.
    #[test]
    fn self_heal_ddl_creates_exactly_the_listed_tables() {
        let created = MACHINE_LOCAL_TABLES_DDL
            .matches("CREATE TABLE IF NOT EXISTS project.")
            .count();
        assert_eq!(
            created,
            REHOMED_MACHINE_LOCAL_TABLES.len(),
            "DDL creates {} tables but REHOMED_MACHINE_LOCAL_TABLES lists {}",
            created,
            REHOMED_MACHINE_LOCAL_TABLES.len()
        );
    }

    /// The schema itself has to exist before any of the tables can. On a
    /// fresh embedded cluster nothing else will have created it.
    #[test]
    fn self_heal_ddl_creates_the_project_schema_first() {
        let schema_at = MACHINE_LOCAL_TABLES_DDL
            .find("CREATE SCHEMA IF NOT EXISTS project;")
            .expect("DDL must create the project schema");
        let first_table_at = MACHINE_LOCAL_TABLES_DDL
            .find("CREATE TABLE IF NOT EXISTS project.")
            .expect("DDL must create at least one table");
        assert!(
            schema_at < first_table_at,
            "CREATE SCHEMA must precede the first CREATE TABLE"
        );
    }

    /// `verify_and_provision` re-runs on every boot and on every degraded-mode
    /// reconnect, so every statement has to be a no-op the second time.
    #[test]
    fn self_heal_ddl_is_idempotent() {
        for (n, line) in MACHINE_LOCAL_TABLES_DDL.lines().enumerate() {
            let t = line.trim_start();
            if t.starts_with("CREATE TABLE")
                || t.starts_with("CREATE INDEX")
                || t.starts_with("CREATE UNIQUE INDEX")
                || t.starts_with("CREATE SCHEMA")
            {
                assert!(
                    t.contains("IF NOT EXISTS"),
                    "line {} is not idempotent: {}",
                    n + 1,
                    t
                );
            }
        }
    }

    /// FK targets must be created before the tables that reference them —
    /// `batch_execute` runs the statements in order in one round trip.
    #[test]
    fn self_heal_ddl_orders_tables_after_their_fk_targets() {
        let at = |t: &str| {
            MACHINE_LOCAL_TABLES_DDL
                .find(&format!("CREATE TABLE IF NOT EXISTS project.{} (", t))
                .unwrap_or_else(|| panic!("missing CREATE TABLE for {}", t))
        };
        assert!(
            at("tasks") < at("reviews"),
            "reviews.task_id references tasks"
        );
        assert!(
            at("process_sessions") < at("process_session_output"),
            "process_session_output.session_id references process_sessions"
        );
    }

    /// The whole point of the re-home is that the runner's own DDL never
    /// depends on the alembic-owned `coord.*` namespace.
    #[test]
    fn self_heal_ddl_references_no_coord_object() {
        assert!(
            !MACHINE_LOCAL_TABLES_DDL.contains("coord."),
            "self-heal DDL must not reference the alembic-owned coord schema"
        );
    }

    /// `coord.agent_worktrees` is the ONE table deliberately left behind:
    /// coord authors those rows via `POST /agents/allocate`, and a later
    /// phase moves the runner off it to HTTP.
    #[test]
    fn agent_worktrees_is_deliberately_not_rehomed() {
        assert!(
            !REHOMED_MACHINE_LOCAL_TABLES.contains(&"agent_worktrees"),
            "agent_worktrees is coord-authored and must stay in coord.*"
        );
        assert!(!MACHINE_LOCAL_TABLES_DDL.contains("project.agent_worktrees"));
    }

    /// Schema-qualification pin: no re-homed module may issue SQL against a
    /// re-homed table under the `coord.` prefix again. Comment lines are
    /// skipped — `tasks.rs` legitimately narrates the alembic drop of the
    /// old `coord.plans` in prose.
    #[test]
    fn rehomed_modules_issue_no_coord_qualified_sql() {
        for (name, src) in REHOMED_MODULE_SOURCES {
            for (n, line) in src.lines().enumerate() {
                let t = line.trim_start();
                if t.starts_with("//") {
                    continue;
                }
                for table in REHOMED_MACHINE_LOCAL_TABLES {
                    let needle = format!("coord.{}", table);
                    assert!(
                        !t.contains(&needle),
                        "{}:{} still issues SQL against `{}` — that table is \
                         absent from a fresh embedded cluster; it must be \
                         `project.{}`",
                        name,
                        n + 1,
                        needle,
                        table
                    );
                }
            }
        }
    }

    /// The re-homed modules must actually be talking to `project.*` now —
    /// a module that lost its `coord.` prefix but gained no `project.` one
    /// would pass the negative test above while issuing unqualified SQL that
    /// silently resolves through `search_path`.
    #[test]
    fn rehomed_modules_are_project_qualified() {
        for (name, src) in REHOMED_MODULE_SOURCES {
            assert!(
                src.contains("project."),
                "{} issues no project-qualified SQL after the re-home",
                name
            );
        }
    }
}

#[cfg(test)]
mod sqlstate_gloss_tests {
    use super::sqlstate_gloss;

    /// The gloss must not displace the bracketed code — `[42703]` is what an
    /// operator greps for, and the Coordinator panel is checked for exactly
    /// that literal.
    #[test]
    fn exact_codes_map_to_postgres_condition_names() {
        assert_eq!(sqlstate_gloss("42703"), Some("undefined_column"));
        assert_eq!(sqlstate_gloss("42P01"), Some("undefined_table"));
        assert_eq!(sqlstate_gloss("23505"), Some("unique_violation"));
        assert_eq!(sqlstate_gloss("40P01"), Some("deadlock_detected"));
    }

    /// A code outside the exact table still says what KIND of failure it was,
    /// using PostgreSQL's own class name.
    #[test]
    fn unlisted_codes_fall_back_to_their_class() {
        assert_eq!(
            sqlstate_gloss("42P18"),
            Some("syntax_error_or_access_rule_violation")
        );
        assert_eq!(sqlstate_gloss("08003"), Some("connection_exception"));
    }

    /// An unrecognized code gets NO gloss. The raw code is still printed; a
    /// guessed name would be worse than the lookup it saves.
    #[test]
    fn unknown_codes_get_no_invented_gloss() {
        assert_eq!(sqlstate_gloss("99999"), None);
        assert_eq!(sqlstate_gloss(""), None);
        assert_eq!(sqlstate_gloss("4"), None);
    }
}

#[cfg(test)]
mod lc_messages_tests {
    use super::{force_c_locale_messages, LC_MESSAGES_C_OPTION};

    /// Parse a connection string, apply the forcing helper, and return the
    /// resulting `options` fragment.
    fn options_after(conn: &str) -> String {
        let mut cfg: tokio_postgres::Config = conn.parse().expect("connection string parses");
        force_c_locale_messages(&mut cfg);
        cfg.get_options()
            .expect("force_c_locale_messages always sets options")
            .to_string()
    }

    /// The ordinary case — a URL carrying no `options` of its own gets
    /// exactly ours, so every pool speaks English regardless of the server's
    /// locale.
    #[test]
    fn a_url_without_options_gains_lc_messages_c() {
        assert_eq!(
            options_after("postgresql://qontinui:pw@localhost:5432/qontinui"),
            LC_MESSAGES_C_OPTION
        );
    }

    /// Options the operator spelled deliberately survive — we append, never
    /// replace. Clobbering them would be a silent regression for whoever set
    /// them.
    #[test]
    fn existing_options_are_preserved() {
        let out = options_after(
            "host=localhost user=qontinui dbname=qontinui options='-c statement_timeout=5s'",
        );
        assert!(
            out.contains("-c statement_timeout=5s"),
            "operator-supplied options must survive, got {out:?}"
        );
        assert!(
            out.ends_with(LC_MESSAGES_C_OPTION),
            "ours must be appended last, got {out:?}"
        );
    }

    /// A conflicting `lc_messages` spelled in the connection string must LOSE.
    /// PostgreSQL applies `-c` settings left to right, so "ours wins" is
    /// exactly "ours is last".
    #[test]
    fn a_conflicting_lc_messages_is_overridden_by_position() {
        let out = options_after(
            "host=localhost user=qontinui dbname=qontinui options='-c lc_messages=de_DE.UTF-8'",
        );
        assert!(
            out.ends_with(LC_MESSAGES_C_OPTION),
            "ours must be appended last, got {out:?}"
        );
        assert_eq!(
            out.rfind("lc_messages="),
            out.rfind("lc_messages=C"),
            "the LAST lc_messages setting must be ours, got {out:?}"
        );
    }

    /// The helper being correct is no use if the builder stops calling it, and
    /// `deadpool_postgres::Manager` consumes the `Config` without exposing it,
    /// so the built pool cannot be inspected. Pin the call site in the shipped
    /// source instead — same technique as `machine_local_schema_tests`. The
    /// window is bounded to `build_pool`'s own body so this test cannot match
    /// its own assertion text.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn build_pool_applies_the_c_locale() {
        let src = include_str!("mod.rs");
        let start = src.find("fn build_pool(").expect("build_pool still exists");
        let rest = &src[start..];
        let end = rest
            .find("Pool::builder(mgr)")
            .expect("build_pool still builds the pool");
        assert!(
            rest[..end].contains("force_c_locale_messages(&mut pg_config)"),
            "build_pool no longer forces C-locale server messages — a German \
             PostgreSQL will start emitting untranslatable error bodies again"
        );
    }
}

#[cfg(test)]
mod breaker_wiring_tests {
    use super::*;
    use qontinui_runner_lib::circuit::CircuitState;
    use qontinui_runner_lib::pg_circuit::CAUSE_BOOT;

    /// D4: a degraded boot is the same machine as a runtime outage. The
    /// breaker starts Open with `cause=boot`, the provisioning trial is
    /// installed, and nothing was spawned (this is a synchronous context, as
    /// the `pg-boot-rt` boot path is).
    #[test]
    fn a_degraded_pgdb_starts_with_its_breaker_open_on_boot() {
        let pg = PgDb::new_degraded("postgres://nobody@127.0.0.1:1/none")
            .expect("building a degraded pool does no I/O");
        assert_eq!(pg.pool().breaker_state(), CircuitState::Open);
        let facts = pg.pool().unavailable_now().expect("open");
        assert_eq!(facts.cause, CAUSE_BOOT);
        assert!(facts.to_string().contains("booted without its database"));
        assert!(!pg.pool().is_available());
    }

    #[test]
    fn a_normally_built_pool_starts_closed() {
        let pool = PgDb::build_pool("postgres://nobody@127.0.0.1:1/none").expect("builds");
        assert!(pool.is_available());
        assert!(pool.unavailable_now().is_none());
    }

    /// The boot-only globals are gone for good: a source assertion, so a
    /// revert that re-adds a second availability flag beside the breaker is
    /// caught here rather than by two signals disagreeing at runtime.
    #[test]
    fn the_boot_only_availability_globals_are_deleted() {
        let src = include_str!("mod.rs");
        let needle_static = ["static PG_", "AVAILABLE"].concat();
        let needle_setter = ["fn set_pg_", "available"].concat();
        let needle_probe = ["fn spawn_reconnect_", "probe"].concat();
        assert!(!src.contains(&needle_static));
        assert!(!src.contains(&needle_setter));
        assert!(!src.contains(&needle_probe));
    }
}
