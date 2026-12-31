//! PostgreSQL token usage operations via Clorinde-generated queries.

use super::PgDb;
use crate::commands::cost_dashboard::{microusd_to_usd, phase_cost_microusd};
use crate::database::types::PhaseTokenUsageRow;

/// One phase's already-billed spend for a single execution.
///
/// The row shape of [`PgDb::get_execution_phase_spend`], which is the durable
/// answer to "what has this execution already cost?" — the same ledger the
/// `task_runs.total_*` aggregate in `queries/token_usage.sql` sums.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseSpendTotals {
    pub phase: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Micro-USD, summed at the precision each row carries (see
    /// [`phase_cost_microusd`]). A row of unknown cost adds nothing.
    pub cost_microusd: u64,
}

/// What a run's ledger rows add up to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LedgerTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Sum over the rows whose cost is known. `None` when no row has one:
    /// unknown, not free.
    pub cost_microusd: Option<i64>,
    /// Rows whose cost is not known, and so not in `cost_microusd`.
    pub unpriced_rows: u64,
}

impl LedgerTotals {
    pub fn cost_usd(&self) -> Option<f64> {
        self.cost_microusd.map(microusd_to_usd)
    }

    /// [`cost_usd`](Self::cost_usd), but `None` when any row has no known cost,
    /// so a partial sum is never taken for the whole.
    pub fn complete_cost_usd(&self) -> Option<f64> {
        self.cost_usd().filter(|_| self.unpriced_rows == 0)
    }

    /// `None` when no tokens were recorded.
    pub fn total_tokens(&self) -> Option<u64> {
        Some(self.input_tokens + self.output_tokens).filter(|t| *t > 0)
    }
}

/// Where a recorded phase cost came from — `phase_token_usage.cost_source`.
///
/// The column is CHECK-constrained to exactly these two strings
/// (`ck_phase_token_usage_cost_source`, qontinui-web alembic revision
/// `kpi_01_phase_token_usage_cost_precision`). NULL in the column is
/// "unknown provenance": every row written before that revision, and any row
/// for which no cost could be determined at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostSource {
    /// The provider reported the cost (Claude CLI `total_cost_usd`).
    Reported,
    /// Computed from token counts against the `ai_pricing` table.
    Estimated,
}

impl CostSource {
    pub fn as_db_str(self) -> &'static str {
        match self {
            CostSource::Reported => "reported",
            CostSource::Estimated => "estimated",
        }
    }
}

/// The cost of one `phase_token_usage` row, in the three columns that carry it.
///
/// `cost_cents` stays the whole-cent figure every existing reader sums;
/// `cost_microusd` is the same cost in millionths of a dollar, so a call that
/// costs a fraction of a cent is not rounded to a fabricated `$0`;
/// `cost_source` says whether the number was reported or estimated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhaseCost {
    /// Whole cents, rounded to nearest — `round(usd * 100)`.
    pub cents: u64,
    /// Millionths of a USD — `round(usd * 1_000_000)`. `None` when no
    /// microdollar-precision figure exists; never a stand-in for zero.
    pub microusd: Option<i64>,
    /// `None` = unknown provenance.
    pub source: Option<CostSource>,
}

impl PhaseCost {
    /// A cost the provider reported, in USD.
    pub fn reported(total_cost_usd: f64) -> Self {
        Self::from_usd(total_cost_usd, CostSource::Reported)
    }

    /// A cost estimated from token counts, in USD.
    pub fn estimated(estimate_usd: f64) -> Self {
        Self::from_usd(estimate_usd, CostSource::Estimated)
    }

    /// A whole-cent figure of unknown provenance and no sub-cent precision —
    /// what a writer that only knows `cost_cents` records.
    pub fn cents_only(cents: u64) -> Self {
        Self {
            cents,
            microusd: None,
            source: None,
        }
    }

    fn from_usd(usd: f64, source: CostSource) -> Self {
        // Negative or non-finite input is clamped to 0 rather than written:
        // `as` saturates, but a NaN would otherwise read as a real $0.
        let usd = if usd.is_finite() { usd.max(0.0) } else { 0.0 };
        Self {
            cents: (usd * 100.0).round() as u64,
            microusd: Some((usd * 1_000_000.0).round() as i64),
            source: Some(source),
        }
    }
}

impl PgDb {
    /// Record token usage for a single AI call within a workflow phase.
    ///
    /// Whole-cent convenience over [`Self::create_phase_token_usage_with_cache`]
    /// for a writer that has no cache counters and no provenance for its
    /// figure (`cost_microusd` / `cost_source` are written NULL).
    pub async fn create_phase_token_usage(
        &self,
        task_run_id: &str,
        phase: &str,
        stage_index: Option<u32>,
        iteration: Option<u32>,
        model_used: Option<&str>,
        provider_used: Option<&str>,
        input_tokens: u64,
        output_tokens: u64,
        cost_cents: u64,
        duration_ms: Option<u64>,
    ) -> Result<(), String> {
        self.create_phase_token_usage_with_cache(
            task_run_id,
            phase,
            stage_index,
            iteration,
            model_used,
            provider_used,
            input_tokens,
            output_tokens,
            PhaseCost::cents_only(cost_cents),
            duration_ms,
            0,
            0,
            None,
            None,
        )
        .await
    }

    /// Record token usage with prompt cache metrics, the full cost triple
    /// (`cost_cents`, `cost_microusd`, `cost_source`) and optional UI Bridge
    /// target. The one writer of `phase_token_usage`.
    ///
    /// The cache counters are bound as `Some(n)` — including `Some(0)` —
    /// never `None`: `phase_token_usage.cache_creation_tokens` and
    /// `.cache_read_tokens` are `bigint NOT NULL DEFAULT 0`, and the
    /// Clorinde-generated INSERT names every column explicitly, so a bound
    /// NULL does not fall back to the column default — it violates NOT NULL
    /// and the whole row is rejected with an opaque `db error`. That used to
    /// be the silent-data-loss path for every call with no prompt-cache
    /// activity (the caller in `unified_workflow_executor/phase_helpers.rs`
    /// writes from a detached `tokio::spawn` that only `warn!`s on failure);
    /// the round-trip tests below pin it.
    pub async fn create_phase_token_usage_with_cache(
        &self,
        task_run_id: &str,
        phase: &str,
        stage_index: Option<u32>,
        iteration: Option<u32>,
        model_used: Option<&str>,
        provider_used: Option<&str>,
        input_tokens: u64,
        output_tokens: u64,
        cost: PhaseCost,
        duration_ms: Option<u64>,
        cache_creation_tokens: u64,
        cache_read_tokens: u64,
        target_app: Option<&str>,
        target_page_url: Option<&str>,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let stage_index_i = stage_index.map(|v| v as i32);
        let iteration_i = iteration.map(|v| v as i32);
        let model_owned = model_used.map(|s| s.to_string());
        let provider_owned = provider_used.map(|s| s.to_string());
        let input_i = input_tokens as i64;
        let output_i = output_tokens as i64;
        let cost_i = cost.cents as i64;
        let duration_i = duration_ms.map(|v| v as i64);
        let cache_creation: Option<i64> = Some(cache_creation_tokens as i64);
        let cache_read: Option<i64> = Some(cache_read_tokens as i64);
        let target_app_owned = target_app.map(|s| s.to_string());
        let target_page_owned = target_page_url.map(|s| s.to_string());
        let cost_source: Option<&str> = cost.source.map(CostSource::as_db_str);

        qontinui_db::queries::token_usage::create_phase_token_usage()
            .bind(
                &conn,
                &task_run_id,
                &phase,
                &stage_index_i,
                &iteration_i,
                &model_owned,
                &provider_owned,
                &input_i,
                &output_i,
                &cost_i,
                &duration_i,
                &cache_creation,
                &cache_read,
                &target_app_owned,
                &target_page_owned,
                &cost.microusd,
                &cost_source,
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG insert phase_token_usage", &e))?;
        Ok(())
    }

    /// Get per-phase token usage breakdown for a task run.
    pub async fn get_phase_token_usage(
        &self,
        task_run_id: &str,
    ) -> Result<Vec<PhaseTokenUsageRow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = qontinui_db::queries::token_usage::get_phase_token_usage()
            .bind(&conn, &task_run_id)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query phase_token_usage", &e))?;

        Ok(rows
            .into_iter()
            .map(|r| PhaseTokenUsageRow {
                phase: r.phase,
                stage_index: r.stage_index.map(|v| v as u32),
                iteration: r.iteration.map(|v| v as u32),
                model_used: r.model_used,
                provider_used: r.provider_used,
                input_tokens: r.input_tokens as u64,
                output_tokens: r.output_tokens as u64,
                cost_cents: r.cost_cents as u64,
                duration_ms: r.duration_ms.map(|v| v as u64),
                cache_creation_tokens: r.cache_creation_tokens.map(|v| v as u64),
                cache_read_tokens: r.cache_read_tokens.map(|v| v as u64),
                created_at: r.created_at.to_rfc3339(),
            })
            .collect())
    }

    /// Totals of everything recorded for a task run.
    pub async fn get_run_ledger_totals(&self, task_run_id: &str) -> Result<LedgerTotals, String> {
        self.ledger_totals("task_run_id = $1", &[&task_run_id])
            .await
    }

    /// Totals of what one stage of a task run recorded. Stages share the run's
    /// id and restart their iteration numbers.
    pub async fn get_stage_ledger_totals(
        &self,
        task_run_id: &str,
        stage_index: Option<u32>,
    ) -> Result<LedgerTotals, String> {
        self.ledger_totals(
            "task_run_id = $1 AND stage_index IS NOT DISTINCT FROM $2",
            &[&task_run_id, &stage_index.map(|v| v as i32)],
        )
        .await
    }

    /// Raw SQL for the reason [`Self::get_execution_phase_spend`] gives.
    async fn ledger_totals(
        &self,
        filter: &'static str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<LedgerTotals, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let err = |e| crate::database::pg::pg_err("PG query ledger totals", &e);
        let row = conn
            .query_one(
                &format!(
                    r#"SELECT COALESCE(SUM(input_tokens), 0)::bigint  AS input_tokens,
                              COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                              COALESCE(SUM(cost_microusd), 0)::bigint AS precise_microusd,
                              COALESCE(SUM(cost_cents)
                                  FILTER (WHERE cost_microusd IS NULL), 0)::bigint AS legacy_cents,
                              COUNT(*) AS row_count,
                              COUNT(*) FILTER (WHERE cost_microusd IS NULL
                                  AND cost_source IS NULL
                                  AND cost_cents <= 0) AS unpriced_rows
                       FROM phase_token_usage
                       WHERE {filter}"#
                ),
                params,
            )
            .await
            .map_err(err)?;
        let read = |column: &str| row.try_get::<_, i64>(column).map_err(err);
        let unpriced = read("unpriced_rows")?;
        let priced = read("row_count")? - unpriced;
        let cost = phase_cost_microusd(read("precise_microusd")?, read("legacy_cents")?);
        Ok(LedgerTotals {
            input_tokens: read("input_tokens")?.max(0) as u64,
            output_tokens: read("output_tokens")?.max(0) as u64,
            cost_microusd: (priced > 0).then_some(cost),
            unpriced_rows: unpriced as u64,
        })
    }

    /// Per-phase spend already billed to one execution.
    ///
    /// `task_run_id` **is** the workflow `execution_id`. This is the reload
    /// side of the budget: `AppState::register_cost_trackers` calls it so a
    /// resumed run seeds its `BudgetTracker` from what the ledger already
    /// records instead of restarting at $0.00 consumed. A fresh execution has
    /// no rows and returns an empty `Vec`, which seeds zero — so no
    /// resume-specific branch is needed anywhere.
    ///
    /// Grouped by phase rather than a single scalar so the **per-phase** caps
    /// in `TokenBudget::phase_budgets` survive a resume as well as the run
    /// total; the totals are derived by summing these rows, so the two can
    /// never disagree.
    ///
    /// Raw SQL: the checked-in Clorinde bindings are generated from `queries/*.sql` against
    /// a live Postgres (see `.github/workflows/clorinde-bindings-fresh.yml`),
    /// so adding a `--!` block would not compile until that regeneration
    /// lands. Nothing here needs a generated type — it is one aggregate over
    /// one indexed key.
    pub async fn get_execution_phase_spend(
        &self,
        task_run_id: &str,
    ) -> Result<Vec<PhaseSpendTotals>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT phase,
                          COALESCE(SUM(input_tokens), 0)::bigint  AS total_input_tokens,
                          COALESCE(SUM(output_tokens), 0)::bigint AS total_output_tokens,
                          COALESCE(SUM(cost_microusd), 0)::bigint AS precise_microusd,
                          COALESCE(SUM(cost_cents)
                              FILTER (WHERE cost_microusd IS NULL), 0)::bigint AS legacy_cents
                   FROM phase_token_usage
                   WHERE task_run_id = $1
                   GROUP BY phase"#,
                &[&task_run_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query execution phase spend", &e))?;

        let err = |e| crate::database::pg::pg_err("PG read execution phase spend", &e);
        rows.iter()
            .map(|r| {
                let read = |column: &str| r.try_get::<_, i64>(column).map_err(err);
                Ok(PhaseSpendTotals {
                    phase: r.try_get("phase").map_err(err)?,
                    input_tokens: read("total_input_tokens")?.max(0) as u64,
                    output_tokens: read("total_output_tokens")?.max(0) as u64,
                    cost_microusd: phase_cost_microusd(
                        read("precise_microusd")?,
                        read("legacy_cents")?,
                    ) as u64,
                })
            })
            .collect()
    }

    /// Update the aggregate token totals on a task run.
    pub async fn update_task_run_token_totals(&self, task_run_id: &str) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        qontinui_db::queries::token_usage::update_task_run_token_totals()
            .bind(&conn, &task_run_id)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG update task_run token totals", &e))?;
        Ok(())
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    //! Round-trip tests for the budget-reload reader.
    //!
    //! They run on the bundled-Postgres test harness via `PgDb::new_for_test`.

    use super::*;

    #[test]
    fn phase_cost_converts_usd_to_whole_cents_and_microdollars() {
        assert_eq!(
            PhaseCost::reported(1.234_567_8),
            PhaseCost {
                cents: 123,
                microusd: Some(1_234_568),
                source: Some(CostSource::Reported),
            }
        );
        assert_eq!(
            PhaseCost::estimated(0.000_004),
            PhaseCost {
                cents: 0,
                microusd: Some(4),
                source: Some(CostSource::Estimated),
            }
        );
    }

    #[test]
    fn phase_cost_never_writes_a_negative_or_nan_figure() {
        assert_eq!(PhaseCost::reported(-3.0).microusd, Some(0));
        assert_eq!(PhaseCost::reported(f64::NAN).cents, 0);
    }

    #[test]
    fn cost_source_strings_match_the_column_check() {
        // ck_phase_token_usage_cost_source: cost_source IN ('reported','estimated')
        assert_eq!(CostSource::Reported.as_db_str(), "reported");
        assert_eq!(CostSource::Estimated.as_db_str(), "estimated");
    }

    async fn test_pg() -> std::sync::Arc<PgDb> {
        PgDb::new_for_test().await
    }

    fn unique_run_id(label: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("ptu-{}-{}", label, nanos)
    }

    /// `phase_token_usage.task_run_id` is FK'd to `task_runs(id)`, so the
    /// parent row has to exist before any spend can be recorded.
    async fn create_task_run(pg: &PgDb, task_run_id: &str) {
        let conn = pg.pool.get().await.expect("PG pool");
        conn.execute(
            "INSERT INTO task_runs (id, task_name) VALUES ($1, $2)",
            &[&task_run_id, &"budget reload test"],
        )
        .await
        .expect("insert task_run fixture");
    }

    /// `ON DELETE CASCADE` takes the `phase_token_usage` rows with it.
    async fn cleanup_task_run(pg: &PgDb, task_run_id: &str) {
        let conn = pg.pool.get().await.expect("PG pool");
        let _ = conn
            .execute("DELETE FROM task_runs WHERE id = $1", &[&task_run_id])
            .await;
    }

    #[tokio::test]
    async fn prior_spend_is_grouped_by_phase_and_summed() {
        let pg = test_pg().await;
        let run_id = unique_run_id("grouped");
        create_task_run(&pg, &run_id).await;

        // Two agentic calls plus one setup call — the shape a resumed run's
        // earlier attempts leave behind.
        //
        // Doubles as the regression test for the NOT NULL cache-column bug
        // fixed in `create_phase_token_usage_with_cache`: these writes carry
        // no prompt-cache activity, which is precisely the path that used to
        // be rejected by Postgres and swallowed by the caller's detached
        // `tokio::spawn`. If that regresses, these inserts fail here instead
        // of silently losing the run's spend in production.
        pg.create_phase_token_usage(
            &run_id,
            "agentic",
            None,
            Some(1),
            Some("claude-sonnet-4"),
            Some("claude_cli"),
            1_000,
            500,
            42,
            None,
        )
        .await
        .expect("insert agentic row 1");
        pg.create_phase_token_usage(
            &run_id,
            "agentic",
            None,
            Some(2),
            Some("claude-sonnet-4"),
            Some("claude_cli"),
            2_000,
            750,
            108,
            None,
        )
        .await
        .expect("insert agentic row 2");
        pg.create_phase_token_usage(
            &run_id,
            "setup",
            None,
            Some(1),
            Some("claude-sonnet-4"),
            Some("claude_cli"),
            300,
            100,
            7,
            None,
        )
        .await
        .expect("insert setup row");

        let mut spend = pg
            .get_execution_phase_spend(&run_id)
            .await
            .expect("read prior spend");
        spend.sort_by(|a, b| a.phase.cmp(&b.phase));

        assert_eq!(
            spend,
            vec![
                PhaseSpendTotals {
                    phase: "agentic".to_string(),
                    input_tokens: 3_000,
                    output_tokens: 1_250,
                    cost_microusd: 1_500_000,
                },
                PhaseSpendTotals {
                    phase: "setup".to_string(),
                    input_tokens: 300,
                    output_tokens: 100,
                    cost_microusd: 70_000,
                },
            ]
        );

        // This is exactly what `AppState::register_cost_trackers` folds into a
        // `PriorConsumption`, so assert the seeded tracker sees the whole
        // run's prior spend rather than a fresh budget.
        let prior = crate::cost_management::budget::PriorConsumption::from_phases(
            spend.into_iter().map(|r| {
                (
                    r.phase,
                    r.input_tokens + r.output_tokens,
                    microusd_to_usd(r.cost_microusd as i64),
                )
            }),
        );
        assert_eq!(prior.total_tokens, 4_650);
        assert!((prior.total_cost_usd - 1.57).abs() < 1e-9);

        cleanup_task_run(&pg, &run_id).await;
    }

    #[tokio::test]
    async fn prior_spend_is_scoped_to_one_execution() {
        // A shared dev DB has other runs' rows in it; the reader must not
        // seed a run's budget with a neighbour's spend.
        let pg = test_pg().await;
        let mine = unique_run_id("mine");
        let theirs = unique_run_id("theirs");
        create_task_run(&pg, &mine).await;
        create_task_run(&pg, &theirs).await;

        pg.create_phase_token_usage(&mine, "agentic", None, None, None, None, 10, 5, 1, None)
            .await
            .expect("insert own row");
        pg.create_phase_token_usage(
            &theirs, "agentic", None, None, None, None, 9_999, 9_999, 9_999, None,
        )
        .await
        .expect("insert neighbour row");

        let spend = pg
            .get_execution_phase_spend(&mine)
            .await
            .expect("read prior spend");
        assert_eq!(spend.len(), 1);
        assert_eq!(spend[0].input_tokens, 10);
        assert_eq!(spend[0].output_tokens, 5);
        assert_eq!(spend[0].cost_microusd, 10_000);

        cleanup_task_run(&pg, &mine).await;
        cleanup_task_run(&pg, &theirs).await;
    }

    #[tokio::test]
    async fn reported_cost_round_trips_with_microdollar_precision_and_provenance() {
        let pg = test_pg().await;
        let run_id = unique_run_id("reported");
        create_task_run(&pg, &run_id).await;

        pg.create_phase_token_usage_with_cache(
            &run_id,
            "agentic",
            None,
            Some(1),
            Some("claude-sonnet-4"),
            Some("claude_cli"),
            11,
            397,
            PhaseCost::reported(0.0042),
            None,
            6_402,
            31_002,
            None,
            None,
        )
        .await
        .expect("insert reported-cost row");

        let conn = pg.pool.get().await.expect("PG pool");
        let row = conn
            .query_one(
                "SELECT cost_cents, cost_microusd, cost_source, cache_creation_tokens, \
                        cache_read_tokens \
                 FROM phase_token_usage WHERE task_run_id = $1",
                &[&run_id],
            )
            .await
            .expect("read back");
        assert_eq!(row.try_get::<_, i64>("cost_cents").expect("cost_cents"), 0);
        assert_eq!(
            row.try_get::<_, Option<i64>>("cost_microusd")
                .expect("cost_microusd"),
            Some(4_200)
        );
        assert_eq!(
            row.try_get::<_, Option<String>>("cost_source")
                .expect("cost_source")
                .as_deref(),
            Some("reported")
        );
        assert_eq!(
            row.try_get::<_, i64>("cache_creation_tokens")
                .expect("cache_creation_tokens"),
            6_402
        );
        assert_eq!(
            row.try_get::<_, i64>("cache_read_tokens")
                .expect("cache_read_tokens"),
            31_002
        );

        cleanup_task_run(&pg, &run_id).await;
    }

    async fn insert(
        pg: &PgDb,
        run: &str,
        stage: Option<u32>,
        model: Option<&str>,
        input: u64,
        cost: PhaseCost,
    ) {
        pg.create_phase_token_usage_with_cache(
            run,
            "agentic",
            stage,
            Some(1),
            model,
            None,
            input,
            0,
            cost,
            None,
            0,
            0,
            None,
            None,
        )
        .await
        .expect("insert ledger row");
    }

    #[tokio::test]
    async fn run_totals_sum_the_stored_costs_of_every_model() {
        let pg = test_pg().await;
        let run = unique_run_id("models");
        create_task_run(&pg, &run).await;
        // List price for a million input tokens is $3 (sonnet) and $15 (opus),
        // so any re-pricing of the summed tokens gives $6, $18 or $30.
        insert(
            &pg,
            &run,
            None,
            Some("claude-sonnet-4-20250514"),
            1_000_000,
            PhaseCost::reported(0.5),
        )
        .await;
        insert(
            &pg,
            &run,
            None,
            Some("claude-opus-4-20250514"),
            1_000_000,
            PhaseCost::reported(0.25),
        )
        .await;
        let totals = pg.get_run_ledger_totals(&run).await.expect("totals");
        assert_eq!(totals.total_tokens(), Some(2_000_000));
        assert_eq!(totals.cost_usd(), Some(0.75));
        assert_eq!(totals.complete_cost_usd(), Some(0.75));
        assert_eq!(totals.unpriced_rows, 0);
        cleanup_task_run(&pg, &run).await;
    }

    #[tokio::test]
    async fn run_totals_count_the_rows_with_no_known_cost() {
        let pg = test_pg().await;
        let run = unique_run_id("mixed");
        create_task_run(&pg, &run).await;
        let empty = pg.get_run_ledger_totals(&run).await.expect("totals");
        assert_eq!(empty, LedgerTotals::default());

        insert(&pg, &run, None, None, 10, PhaseCost::cents_only(0)).await;
        let unknown = pg.get_run_ledger_totals(&run).await.expect("totals");
        assert_eq!(unknown.cost_usd(), None, "unknown is not $0");
        assert_eq!(unknown.unpriced_rows, 1);

        insert(&pg, &run, None, None, 10, PhaseCost::reported(0.004)).await;
        insert(&pg, &run, None, None, 10, PhaseCost::cents_only(7)).await;
        let mixed = pg.get_run_ledger_totals(&run).await.expect("totals");
        assert_eq!(mixed.cost_microusd, Some(74_000));
        assert_eq!(mixed.unpriced_rows, 1);
        assert_eq!(mixed.complete_cost_usd(), None);
        cleanup_task_run(&pg, &run).await;
    }

    #[tokio::test]
    async fn stage_totals_do_not_mix_stages_with_the_same_iteration() {
        let pg = test_pg().await;
        let run = unique_run_id("stages");
        create_task_run(&pg, &run).await;
        insert(&pg, &run, Some(0), None, 10, PhaseCost::reported(0.5)).await;
        insert(&pg, &run, Some(1), None, 10, PhaseCost::reported(0.25)).await;
        for (stage, cost) in [(0, 0.5), (1, 0.25)] {
            let totals = pg
                .get_stage_ledger_totals(&run, Some(stage))
                .await
                .expect("totals");
            assert_eq!(totals.cost_usd(), Some(cost));
        }
        let no_stage = pg
            .get_stage_ledger_totals(&run, None)
            .await
            .expect("totals");
        assert_eq!(no_stage.cost_usd(), None);
        cleanup_task_run(&pg, &run).await;
    }

    #[tokio::test]
    async fn prior_spend_keeps_costs_under_half_a_cent() {
        let pg = test_pg().await;
        let run = unique_run_id("subcent");
        create_task_run(&pg, &run).await;
        for _ in 0..3 {
            insert(&pg, &run, None, None, 10, PhaseCost::reported(0.004)).await;
        }
        let spend = pg.get_execution_phase_spend(&run).await.expect("spend");
        assert_eq!(spend[0].cost_microusd, 12_000);
        cleanup_task_run(&pg, &run).await;
    }
}
