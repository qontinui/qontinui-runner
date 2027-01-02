//! PostgreSQL token analytics operations via Clorinde-generated queries.

use super::token_usage::ROW_COST_MICROUSD_SQL;
use super::PgDb;
use crate::commands::cost_dashboard::{known_cost_usd, CostProvenance};
use crate::database::token_analytics::*;

/// One phase's row of [`PgDb::get_phase_cost_with_cache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseCacheCostRow {
    pub phase: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    /// `SUM(cost_microusd)` over rows that carry the precise figure.
    pub precise_microusd: i64,
    /// `SUM(cost_cents)` over rows that do not (`cost_microusd IS NULL`) —
    /// written before the precision column existed, or by a cents-only writer.
    pub legacy_cents: i64,
    /// Rows whose cost is known.
    pub priced_rows: i64,
    /// Rows whose cost nothing recorded: no `cost_microusd`, no `cost_source`,
    /// no positive `cost_cents`. They are in neither sum above.
    pub unpriced_rows: i64,
    /// Rows whose cost the provider reported (`cost_source = 'reported'`).
    pub reported_rows: i64,
    /// Rows whose cost was estimated from a price table (`'estimated'`).
    pub estimated_rows: i64,
    /// Rows with no recorded provenance (`cost_source IS NULL`).
    pub unknown_rows: i64,
}

/// The [`CostTotal`] of one aggregate row of `queries/token_analytics.sql`.
/// A macro because Clorinde generates a distinct row type per query, all with
/// the same seven cost columns.
macro_rules! cost_total {
    ($row:expr) => {
        CostTotal {
            total_cost_usd: known_cost_usd(
                $row.precise_microusd,
                $row.legacy_cents,
                $row.priced_calls,
            ),
            unpriced_calls: $row.unpriced_calls.max(0) as u64,
            cost_provenance: CostProvenance {
                reported_rows: $row.reported_calls.max(0) as u64,
                estimated_rows: $row.estimated_calls.max(0) as u64,
                unknown_rows: $row.unknown_source_calls.max(0) as u64,
            },
        }
    };
}

impl PgDb {
    /// Get daily cost breakdown for the last N days.
    pub async fn get_daily_cost(&self, days: u32) -> Result<Vec<DailyCostRow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let days_i = days as i32;
        let rows = qontinui_db::queries::token_analytics::get_daily_cost()
            .bind(&conn, &days_i)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query daily cost", &e))?;

        Ok(rows
            .into_iter()
            .map(|r| DailyCostRow {
                date: r.day,
                cost: cost_total!(r),
                total_input_tokens: r.total_input_tokens as u64,
                total_output_tokens: r.total_output_tokens as u64,
                call_count: r.call_count as u64,
            })
            .collect())
    }

    /// Get cost breakdown by model for the last N days.
    pub async fn get_cost_by_model(&self, days: u32) -> Result<Vec<ModelCostRow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let days_i = days as i32;
        let rows = qontinui_db::queries::token_analytics::get_cost_by_model()
            .bind(&conn, &days_i)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query cost by model", &e))?;

        Ok(rows
            .into_iter()
            .map(|r| ModelCostRow {
                model_used: r.model_used,
                cost: cost_total!(r),
                total_input_tokens: r.total_input_tokens as u64,
                total_output_tokens: r.total_output_tokens as u64,
                call_count: r.call_count as u64,
                avg_duration_ms: Some(r.avg_duration_ms as u64),
            })
            .collect())
    }

    /// Get cost breakdown by workflow phase for the last N days.
    pub async fn get_cost_by_phase(&self, days: u32) -> Result<Vec<PhaseCostRow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let days_i = days as i32;
        let rows = qontinui_db::queries::token_analytics::get_cost_by_phase()
            .bind(&conn, &days_i)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query cost by phase", &e))?;

        Ok(rows
            .into_iter()
            .map(|r| PhaseCostRow {
                phase: r.phase,
                cost: cost_total!(r),
                total_input_tokens: r.total_input_tokens as u64,
                total_output_tokens: r.total_output_tokens as u64,
            })
            .collect())
    }

    /// Get latency stats by provider for the last N days.
    pub async fn get_provider_latency(&self, days: u32) -> Result<Vec<ProviderLatencyRow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let days_i = days as i32;
        let rows = qontinui_db::queries::token_analytics::get_provider_latency()
            .bind(&conn, &days_i)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query provider latency", &e))?;

        Ok(rows
            .into_iter()
            .map(|r| ProviderLatencyRow {
                provider_used: r.provider_used,
                avg_duration_ms: r.avg_duration_ms as u64,
                min_duration_ms: r.min_duration_ms as u64,
                max_duration_ms: r.max_duration_ms as u64,
                call_count: r.call_count as u64,
            })
            .collect())
    }

    /// Get per-task-run cost breakdown for the last N days.
    pub async fn get_task_run_costs(
        &self,
        days: u32,
        limit: u32,
    ) -> Result<Vec<TaskRunCostRow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let days_i = days as i32;
        let limit_i = limit as i64;
        let rows = qontinui_db::queries::token_analytics::get_task_run_costs()
            .bind(&conn, &days_i, &limit_i)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query task run costs", &e))?;

        Ok(rows
            .into_iter()
            .map(|r| TaskRunCostRow {
                task_run_id: r.task_run_id,
                cost: cost_total!(r),
                total_input_tokens: r.total_input_tokens as u64,
                total_output_tokens: r.total_output_tokens as u64,
                call_count: r.call_count as u64,
                started_at: r.started_at,
            })
            .collect())
    }

    /// Get an aggregate summary of token usage for the last N days.
    pub async fn get_token_usage_summary(&self, days: u32) -> Result<TokenUsageSummary, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let days_i = days as i32;

        let totals = qontinui_db::queries::token_analytics::get_token_usage_totals()
            .bind(&conn, &days_i)
            .one()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query token usage totals", &e))?;

        let unique_models = qontinui_db::queries::token_analytics::get_unique_models_count()
            .bind(&conn, &days_i)
            .one()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query unique models", &e))?;

        let unique_providers = qontinui_db::queries::token_analytics::get_unique_providers_count()
            .bind(&conn, &days_i)
            .one()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query unique providers", &e))?;

        let total_calls = totals.total_calls as u64;
        let cost = cost_total!(totals);
        // `total_cost_usd` is `None` without a priced call, so the divisor is
        // at least 1.
        let avg_cost_per_call_usd = cost
            .total_cost_usd
            .map(|usd| usd / totals.priced_calls as f64);

        Ok(TokenUsageSummary {
            cost,
            total_input_tokens: totals.total_input_tokens as u64,
            total_output_tokens: totals.total_output_tokens as u64,
            total_calls,
            unique_models: unique_models as u64,
            unique_providers: unique_providers as u64,
            avg_cost_per_call_usd,
            avg_duration_ms: Some(totals.avg_duration_ms as f64),
        })
    }

    /// Get cost breakdown by target app for the last N days.
    pub async fn get_cost_by_target_app(&self, days: u32) -> Result<Vec<TargetAppCostRow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let days_i = days as i32;
        let rows = qontinui_db::queries::token_analytics::get_cost_by_target_app()
            .bind(&conn, &days_i)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query cost by target app", &e))?;

        Ok(rows
            .into_iter()
            .map(|r| TargetAppCostRow {
                target_app: r.target_app,
                cost: cost_total!(r),
                total_input_tokens: r.total_input_tokens as u64,
                total_output_tokens: r.total_output_tokens as u64,
                call_count: r.call_count as u64,
                avg_duration_ms: Some(r.avg_duration_ms as u64),
            })
            .collect())
    }

    /// Get per-phase cost breakdown with cache metrics for the cost dashboard.
    ///
    /// Cost comes back at the precision each row carries: the sum of
    /// `cost_microusd` where the writer recorded it, and separately the sum of
    /// whole `cost_cents` for rows that have no precise figure (everything
    /// written before the precision column existed). The dashboard combines
    /// them in micro-USD (`commands::cost_dashboard::phase_cost_microusd`).
    /// Summing whole cents alone would turn a reported $0.0042 call into $0.00.
    /// `priced_rows` and `unpriced_rows` say whether those sums are the whole
    /// cost; the three provenance counts say where the figures came from
    /// (`cost_source`), so the dashboard can label them.
    pub async fn get_phase_cost_with_cache(
        &self,
        days: u32,
    ) -> Result<Vec<PhaseCacheCostRow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let since = (chrono::Utc::now() - chrono::Duration::days(days as i64)).to_rfc3339();
        let rows = conn
            .query(
                &format!(
                    r#"SELECT
                    phase,
                    COALESCE(SUM(input_tokens), 0)::bigint as input_tokens,
                    COALESCE(SUM(output_tokens), 0)::bigint as output_tokens,
                    COALESCE(SUM(cache_creation_tokens), 0)::bigint as cache_creation,
                    COALESCE(SUM(cache_read_tokens), 0)::bigint as cache_read,
                    COALESCE(SUM(cost_microusd), 0)::bigint as precise_microusd,
                    COALESCE(SUM(cost_cents) FILTER (WHERE cost_microusd IS NULL), 0)::bigint
                        as legacy_cents,
                    COUNT({ROW_COST_MICROUSD_SQL})::bigint as priced_rows,
                    COUNT(*) - COUNT({ROW_COST_MICROUSD_SQL}) as unpriced_rows,
                    COUNT(*) FILTER (WHERE cost_source = 'reported')::bigint as reported_rows,
                    COUNT(*) FILTER (WHERE cost_source = 'estimated')::bigint as estimated_rows,
                    COUNT(*) FILTER (WHERE cost_source IS NULL)::bigint as unknown_rows
                FROM phase_token_usage
                WHERE created_at > $1::text::timestamptz
                GROUP BY phase
                ORDER BY phase"#
                ),
                &[&since],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query phase cost with cache", &e))?;

        rows.iter()
            .map(|r| {
                Ok(PhaseCacheCostRow {
                    phase: r.try_get("phase")?,
                    input_tokens: r.try_get("input_tokens")?,
                    output_tokens: r.try_get("output_tokens")?,
                    cache_creation_tokens: r.try_get("cache_creation")?,
                    cache_read_tokens: r.try_get("cache_read")?,
                    precise_microusd: r.try_get("precise_microusd")?,
                    legacy_cents: r.try_get("legacy_cents")?,
                    priced_rows: r.try_get("priced_rows")?,
                    unpriced_rows: r.try_get("unpriced_rows")?,
                    reported_rows: r.try_get("reported_rows")?,
                    estimated_rows: r.try_get("estimated_rows")?,
                    unknown_rows: r.try_get("unknown_rows")?,
                })
            })
            .collect::<Result<_, tokio_postgres::Error>>()
            .map_err(|e| crate::database::pg::pg_err("PG decode phase cost with cache", &e))
    }

    /// Get cost breakdown by target page for the last N days.
    pub async fn get_cost_by_target_page(
        &self,
        days: u32,
    ) -> Result<Vec<TargetPageCostRow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let days_i = days as i32;
        let rows = qontinui_db::queries::token_analytics::get_cost_by_target_page()
            .bind(&conn, &days_i)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query cost by target page", &e))?;

        Ok(rows
            .into_iter()
            .map(|r| TargetPageCostRow {
                target_page_url: r.target_page_url,
                cost: cost_total!(r),
                total_input_tokens: r.total_input_tokens as u64,
                total_output_tokens: r.total_output_tokens as u64,
                call_count: r.call_count as u64,
            })
            .collect())
    }

    /// Get cache hit rate and estimated savings for a specific model since a given date.
    ///
    /// Returns `(avg_cache_hit_rate, avg_cache_savings_usd)`.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_model_cache_stats(
        &self,
        model_id: &str,
        period_start: &str,
    ) -> Result<(f64, f64), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_opt(
                "SELECT
                    COALESCE(SUM(cache_read_tokens), 0)::float8 as total_cache_read,
                    COALESCE(SUM(cache_creation_tokens), 0)::float8 as total_cache_create,
                    COALESCE(SUM(input_tokens), 0)::float8 as total_input
                FROM phase_token_usage
                WHERE model_used = $1 AND created_at >= $2::text::timestamptz",
                &[&model_id, &period_start],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("Failed to query model cache stats", &e))?;

        let (cache_read, cache_create, input): (f64, f64, f64) = match row {
            Some(r) => (r.get(0), r.get(1), r.get(2)),
            None => return Ok((0.0, 0.0)),
        };

        let total = cache_read + cache_create + input;
        let hit_rate = if total > 0.0 { cache_read / total } else { 0.0 };
        // Savings estimate: cache reads avoid ~90% of input cost.
        // Using ~$3/MTok Sonnet baseline => cache read saves $2.70/MTok.
        let savings = cache_read * 2.70 / 1_000_000.0;

        Ok((hit_rate, savings))
    }
}

#[cfg(test)]
mod tests {
    use crate::database::pg::token_usage::PhaseCost;
    use crate::database::pg::PgDb;
    use crate::database::token_analytics::CostTotal;

    const UNPRICED: PhaseCost = PhaseCost {
        cents: 0,
        microusd: None,
        source: None,
    };

    async fn create_task_run(pg: &PgDb, id: &str) {
        let conn = pg.pool().get().await.expect("PG pool");
        conn.execute(
            "INSERT INTO task_runs (id, task_name) VALUES ($1, 'token analytics test')",
            &[&id],
        )
        .await
        .expect("insert task_run fixture");
    }

    async fn record(pg: &PgDb, task_run_id: &str, model: &str, cost: PhaseCost) {
        pg.create_phase_token_usage_with_cache(
            task_run_id,
            "agentic",
            None,
            Some(1),
            Some(model),
            Some("claude_cli"),
            10,
            5,
            cost,
            Some(100),
            0,
            0,
            Some("app"),
            Some("/page"),
        )
        .await
        .expect("insert phase_token_usage row");
    }

    /// The single group every cost aggregate must return for one task run, one
    /// model, one phase, one app, one page and one day.
    async fn every_cost_aggregate(pg: &PgDb) -> Vec<(&'static str, CostTotal)> {
        macro_rules! only {
            ($name:literal, $rows:expr) => {{
                let mut rows = $rows.await.expect($name);
                assert_eq!(rows.len(), 1, "{} groups", $name);
                ($name, rows.remove(0).cost)
            }};
        }
        vec![
            only!("daily", pg.get_daily_cost(7)),
            only!("by_model", pg.get_cost_by_model(7)),
            only!("by_phase", pg.get_cost_by_phase(7)),
            only!("task_runs", pg.get_task_run_costs(7, 50)),
            only!("by_target_app", pg.get_cost_by_target_app(7)),
            only!("by_target_page", pg.get_cost_by_target_page(7)),
            (
                "summary",
                pg.get_token_usage_summary(7).await.expect("summary").cost,
            ),
        ]
    }

    #[tokio::test]
    async fn token_analytics_totals_keep_fractions_of_a_cent_and_count_unpriced_calls() {
        let pg = PgDb::new_for_test().await;
        create_task_run(&pg, "run").await;
        for _ in 0..4 {
            record(&pg, "run", "m", PhaseCost::reported(0.0042)).await;
        }
        record(&pg, "run", "m", PhaseCost::cents_only(7)).await;
        record(&pg, "run", "m", UNPRICED).await;

        for (name, cost) in every_cost_aggregate(&pg).await {
            assert_eq!(cost.total_cost_usd, Some(0.0868), "{name}");
            assert_eq!(cost.unpriced_calls, 1, "{name}");
            assert_eq!(cost.cost_provenance.reported_rows, 4, "{name}");
            assert_eq!(cost.cost_provenance.estimated_rows, 0, "{name}");
            assert_eq!(cost.cost_provenance.unknown_rows, 2, "{name}");
        }
        let summary = pg.get_token_usage_summary(7).await.expect("summary");
        assert_eq!(summary.total_calls, 6);
        let avg = summary.avg_cost_per_call_usd.expect("five priced calls");
        assert!((avg - 0.0868 / 5.0).abs() < 1e-12, "{avg}");

        let phases = pg.get_phase_cost_with_cache(7).await.expect("phases");
        assert_eq!(phases.len(), 1);
        assert_eq!(
            (phases[0].precise_microusd, phases[0].legacy_cents),
            (16_800, 7)
        );
        assert_eq!((phases[0].priced_rows, phases[0].unpriced_rows), (5, 1));
    }

    #[tokio::test]
    async fn token_analytics_totals_over_only_unpriced_calls_are_unknown() {
        let pg = PgDb::new_for_test().await;
        create_task_run(&pg, "run").await;
        record(&pg, "run", "m", UNPRICED).await;

        for (name, cost) in every_cost_aggregate(&pg).await {
            assert_eq!(cost.total_cost_usd, None, "{name}");
            assert_eq!(cost.unpriced_calls, 1, "{name}");
        }
        let summary = pg.get_token_usage_summary(7).await.expect("summary");
        assert_eq!(summary.avg_cost_per_call_usd, None);

        let phases = pg.get_phase_cost_with_cache(7).await.expect("phases");
        assert_eq!((phases[0].priced_rows, phases[0].unpriced_rows), (0, 1));
    }

    /// Ordered by the exact amount: the two sub-cent models both store 0 cents,
    /// and the unknown one comes after the free one.
    #[tokio::test]
    async fn token_analytics_groups_sort_by_exact_cost_with_unknown_last() {
        let pg = PgDb::new_for_test().await;
        for (model, cost) in [
            ("unknown", UNPRICED),
            ("free", PhaseCost::reported(0.0)),
            ("small", PhaseCost::reported(0.001)),
            ("legacy", PhaseCost::cents_only(1)),
            ("larger", PhaseCost::reported(0.004)),
        ] {
            create_task_run(&pg, model).await;
            record(&pg, model, model, cost).await;
        }
        let expected = ["legacy", "larger", "small", "free", "unknown"];
        let models: Vec<String> = pg
            .get_cost_by_model(7)
            .await
            .expect("by model")
            .into_iter()
            .map(|r| r.model_used)
            .collect();
        assert_eq!(models, expected);
        let runs: Vec<String> = pg
            .get_task_run_costs(7, 50)
            .await
            .expect("task runs")
            .into_iter()
            .map(|r| r.task_run_id)
            .collect();
        assert_eq!(runs, expected);
    }

    #[test]
    fn token_analytics_cost_fields_are_flat_on_the_wire() {
        let row = crate::database::token_analytics::DailyCostRow {
            date: "2026-01-01".to_string(),
            cost: CostTotal {
                total_cost_usd: None,
                unpriced_calls: 2,
                cost_provenance: Default::default(),
            },
            total_input_tokens: 1,
            total_output_tokens: 1,
            call_count: 2,
        };
        let json = serde_json::to_value(&row).expect("serialize");
        assert!(json["total_cost_usd"].is_null());
        assert_eq!(json["unpriced_calls"], 2);
        assert!(json.get("cost").is_none());
    }
}
