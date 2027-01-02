//! PostgreSQL meta-optimizer operations.
//!
//! Provides CRUD for `meta_optimizer_runs` and `meta_optimizer_snapshots` using raw SQL.

use super::token_usage::ROW_COST_MICROUSD_SQL;
use super::PgDb;
use crate::meta_optimizer::snapshots::MetaOptimizerSnapshot;
use crate::meta_optimizer::types::MetaOptimizerRun;
use tracing::info;

/// One prompt sample: `(task_run_id, phase, agent_type, outcome_score,
/// outcome_status, iteration, cost_usd)`. The cost is `None` when unknown.
pub type PromptSampleRow = (String, String, String, f64, String, i64, Option<f64>);

/// Joins a run `tr` to its latest outcome `lo`. Nothing makes
/// `learning_outcomes.task_id` unique, and a plain join would repeat every usage
/// row of a run once per outcome.
const LATEST_OUTCOME_JOIN: &str = "LEFT JOIN LATERAL ( \
     SELECT o.composite_agentic_score, o.status, o.created_at \
       FROM learning_outcomes o \
      WHERE o.task_id = tr.id \
      ORDER BY o.created_at DESC, o.id DESC \
      LIMIT 1) lo ON true";

/// The meta-optimizer bridge's read of `project.comparison_runs`.
///
/// Kept as a named constant so a test can look at it. Two rules make that test
/// possible, and both are load-bearing — do not "tidy" either away:
///
/// 1. **Every column is alias-qualified**: `c.` for `comparison_runs`, `w.` for
///    `unified_workflows`. The test finds the columns to verify by scanning for
///    those prefixes, so an unqualified column is a column it cannot check.
/// 2. **`workflow_name` is a JOIN, not a column.** `comparison_runs` has never
///    carried one. `unified_workflows.id` is `uuid` and
///    `comparison_runs.workflow_id` is `text`, hence the `::text` on the join
///    predicate; `COALESCE` keeps the value NOT NULL when a run outlives the
///    workflow it compared, so the caller still decodes a `String`.
///
/// `search_path` is `project, public` on every pooled connection
/// (`database/pg/mod.rs`), so the bare table names resolve to `project`.
const BRIDGE_COMPARISON_SELECT: &str = "\
SELECT c.entries_json, \
       c.report, \
       c.status, \
       COALESCE(w.name, c.workflow_id) AS workflow_name, \
       c.variation_type \
  FROM comparison_runs c \
  LEFT JOIN unified_workflows w ON w.id::text = c.workflow_id \
 WHERE c.id = $1";

impl PgDb {
    // ========================================================================
    // Meta-Optimizer Runs
    // ========================================================================

    /// Create a new meta-optimizer run.
    pub async fn create_optimizer_run(
        &self,
        optimizer_type: &str,
        trigger_type: &str,
        task_run_id: Option<&str>,
    ) -> Result<String, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let id = format!("morun-{}", uuid::Uuid::new_v4());
        let now = chrono::Utc::now().to_rfc3339();

        conn.execute(
            r#"INSERT INTO meta_optimizer_runs
               (id, optimizer_type, trigger_type, runs_analyzed, recommendations_produced,
                task_run_id, status, created_at)
               VALUES ($1, $2, $3, 0, 0, $4, 'running', $5)"#,
            &[
                &id as &(dyn tokio_postgres::types::ToSql + Sync),
                &optimizer_type,
                &trigger_type,
                &task_run_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &now,
            ],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG create_optimizer_run", &e))?;

        info!(
            "Created PG meta-optimizer run {} (type={})",
            id, optimizer_type
        );
        Ok(id)
    }

    /// Complete a meta-optimizer run with results.
    pub async fn complete_optimizer_run(
        &self,
        run_id: &str,
        runs_analyzed: i64,
        recommendations_produced: i64,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let now = chrono::Utc::now().to_rfc3339();

        conn.execute(
            r#"UPDATE meta_optimizer_runs
               SET status = 'complete', runs_analyzed = $1::BIGINT, recommendations_produced = $2::BIGINT, completed_at = $3::TEXT::TIMESTAMPTZ
               WHERE id = $4"#,
            &[
                &runs_analyzed as &(dyn tokio_postgres::types::ToSql + Sync),
                &recommendations_produced,
                &now,
                &run_id,
            ],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG complete_optimizer_run", &e))?;

        Ok(())
    }

    /// Get recent meta-optimizer runs.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_recent_optimizer_runs(
        &self,
        limit: i64,
    ) -> Result<Vec<MetaOptimizerRun>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let rows = conn
            .query(
                r#"SELECT id, optimizer_type, trigger_type,
                          runs_analyzed::bigint, recommendations_produced::bigint,
                          task_run_id, status, created_at::TEXT, completed_at::TEXT
                   FROM meta_optimizer_runs
                   ORDER BY created_at DESC
                   LIMIT $1"#,
                &[&limit],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_recent_optimizer_runs", &e))?;

        Ok(rows
            .iter()
            .map(|r| MetaOptimizerRun {
                id: r.get(0),
                optimizer_type: r.get(1),
                trigger_type: r.get(2),
                runs_analyzed: r.get(3),
                recommendations_produced: r.get(4),
                task_run_id: r.get(5),
                status: r.get(6),
                created_at: r.get(7),
                completed_at: r.get(8),
            })
            .collect())
    }

    // ========================================================================
    // Meta-Optimizer Snapshots
    // ========================================================================

    /// Save a meta-optimizer snapshot.
    pub async fn save_optimizer_snapshot(
        &self,
        id: &str,
        snapshot_type: &str,
        period_start: &str,
        period_end: &str,
        metrics_json: &str,
        breakdown_json: Option<&str>,
        recommendation_id: Option<&str>,
        runs_included: i64,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let bd = breakdown_json.unwrap_or("{}");

        conn.execute(
            r#"INSERT INTO meta_optimizer_snapshots
               (id, snapshot_type, period_start, period_end, metrics_json, breakdown_json,
                recommendation_id, runs_included, created_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
            &[
                &id as &(dyn tokio_postgres::types::ToSql + Sync),
                &snapshot_type,
                &period_start,
                &period_end,
                &metrics_json,
                &bd,
                &recommendation_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &runs_included,
                &period_end,
            ],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG save_optimizer_snapshot", &e))?;

        info!(
            "Saved PG meta-optimizer snapshot {} (type={})",
            id, snapshot_type
        );
        Ok(())
    }

    /// Get the latest meta-optimizer snapshot.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_latest_optimizer_snapshot(
        &self,
    ) -> Result<Option<MetaOptimizerSnapshot>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let rows = conn
            .query(
                r#"SELECT id, snapshot_type, period_start, period_end, metrics_json,
                          breakdown_json, recommendation_id, runs_included, created_at::TEXT
                   FROM meta_optimizer_snapshots
                   ORDER BY created_at DESC
                   LIMIT 1"#,
                &[],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_latest_optimizer_snapshot", &e))?;

        Ok(rows.first().map(|r| MetaOptimizerSnapshot {
            id: r.get(0),
            snapshot_type: r.get(1),
            period_start: r.get(2),
            period_end: r.get(3),
            metrics_json: r.get(4),
            breakdown_json: r.get(5),
            recommendation_id: r.get(6),
            runs_included: r.get(7),
            created_at: r.get(8),
        }))
    }

    /// Update outcome_after_apply on a recommendation.
    pub async fn update_recommendation_outcome(
        &self,
        recommendation_id: &str,
        outcome_json: &str,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        conn.execute(
            "UPDATE meta_optimizer_recommendations SET outcome_after_apply = $1 WHERE id = $2",
            &[&outcome_json, &recommendation_id],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG update_recommendation_outcome", &e))?;
        Ok(())
    }

    /// Create a recommendation in PG.
    pub async fn create_recommendation(
        &self,
        id: &str,
        optimizer_type: &str,
        recommendation_type: &str,
        target_agent: Option<&str>,
        title: &str,
        description: &str,
        current_value: Option<&str>,
        recommended_value: Option<&str>,
        evidence: Option<&str>,
        confidence: f64,
        optimizer_run_id: Option<&str>,
        content_hash: &str,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            r#"INSERT INTO meta_optimizer_recommendations (id, optimizer_type, recommendation_type, target_agent, title, description, current_value, recommended_value, evidence, confidence, status, optimizer_run_id, created_at, content_hash) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'pending', $11, $12, $13) ON CONFLICT (id) DO NOTHING"#,
            &[&id as &(dyn tokio_postgres::types::ToSql + Sync), &optimizer_type, &recommendation_type, &target_agent as &(dyn tokio_postgres::types::ToSql + Sync), &title, &description, &current_value as &(dyn tokio_postgres::types::ToSql + Sync), &recommended_value as &(dyn tokio_postgres::types::ToSql + Sync), &evidence as &(dyn tokio_postgres::types::ToSql + Sync), &confidence, &optimizer_run_id as &(dyn tokio_postgres::types::ToSql + Sync), &now, &content_hash],
        ).await.map_err(|e| crate::database::pg::pg_err("PG create_recommendation", &e))?;
        Ok(())
    }

    /// Update recommendation status in PG.
    pub async fn update_recommendation_status(
        &self,
        recommendation_id: &str,
        status: &str,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute("UPDATE meta_optimizer_recommendations SET status = $1, applied_at = CASE WHEN $1 = 'applied' THEN $2 ELSE applied_at END WHERE id = $3", &[&status, &now, &recommendation_id]).await.map_err(|e| crate::database::pg::pg_err("PG update_recommendation_status", &e))?;
        Ok(())
    }

    /// Save an eval spec in PG.
    pub async fn save_eval_spec(
        &self,
        id: &str,
        name: &str,
        target_agent: &str,
        spec_json: &str,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(r#"INSERT INTO eval_specs (id, name, target_agent, spec_json, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $5) ON CONFLICT(id) DO UPDATE SET name = EXCLUDED.name, target_agent = EXCLUDED.target_agent, spec_json = EXCLUDED.spec_json, updated_at = EXCLUDED.updated_at"#, &[&id, &name, &target_agent, &spec_json, &now]).await.map_err(|e| crate::database::pg::pg_err("PG save_eval_spec", &e))?;
        Ok(())
    }

    /// Delete an eval spec in PG.
    pub async fn delete_eval_spec(&self, spec_id: &str) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        conn.execute("DELETE FROM eval_specs WHERE id = $1", &[&spec_id])
            .await
            .map_err(|e| crate::database::pg::pg_err("PG delete_eval_spec", &e))?;
        Ok(())
    }

    /// Save an eval result in PG.
    pub async fn save_eval_result(
        &self,
        id: &str,
        spec_id: &str,
        recommendation_id: Option<&str>,
        status: &str,
        result_json: &str,
        p_value: Option<f64>,
        trials_run: i64,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            r#"INSERT INTO eval_results (id, spec_id, recommendation_id, status, result_json, p_value, trials_run, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT(id) DO UPDATE SET status = EXCLUDED.status, result_json = EXCLUDED.result_json, p_value = EXCLUDED.p_value, trials_run = EXCLUDED.trials_run"#,
            &[&id as &(dyn tokio_postgres::types::ToSql + Sync), &spec_id, &recommendation_id as &(dyn tokio_postgres::types::ToSql + Sync), &status, &result_json, &p_value as &(dyn tokio_postgres::types::ToSql + Sync), &trials_run, &now],
        ).await.map_err(|e| crate::database::pg::pg_err("PG save_eval_result", &e))?;
        Ok(())
    }

    /// Attach eval result to a recommendation in PG.
    pub async fn attach_eval_result(
        &self,
        recommendation_id: &str,
        eval_result_id: &str,
        eval_status: &str,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        conn.execute("UPDATE meta_optimizer_recommendations SET eval_result_id = $1, eval_status = $2 WHERE id = $3", &[&eval_result_id, &eval_status, &recommendation_id]).await.map_err(|e| crate::database::pg::pg_err("PG attach_eval_result", &e))?;
        Ok(())
    }

    /// Save a golden dataset in PG.
    pub async fn save_golden_dataset(
        &self,
        id: &str,
        agent_type: &str,
        name: &str,
        entries_json: &str,
        entry_count: i64,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(r#"INSERT INTO golden_datasets (id, agent_type, name, entries_json, entry_count, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $6) ON CONFLICT(id) DO UPDATE SET name = EXCLUDED.name, entries_json = EXCLUDED.entries_json, entry_count = EXCLUDED.entry_count, updated_at = EXCLUDED.updated_at"#,
            &[&id as &(dyn tokio_postgres::types::ToSql + Sync), &agent_type, &name, &entries_json, &entry_count, &now]).await.map_err(|e| crate::database::pg::pg_err("PG save_golden_dataset", &e))?;
        Ok(())
    }

    /// Delete a golden dataset in PG.
    pub async fn delete_golden_dataset(&self, dataset_id: &str) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        conn.execute("DELETE FROM golden_datasets WHERE id = $1", &[&dataset_id])
            .await
            .map_err(|e| crate::database::pg::pg_err("PG delete_golden_dataset", &e))?;
        Ok(())
    }

    /// Save a robustness report in PG.
    pub async fn save_robustness_report(
        &self,
        id: &str,
        prompt_variant_id: Option<&str>,
        recommendation_id: Option<&str>,
        total_tests: i64,
        passed: i64,
        failed: i64,
        report_json: &str,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            r#"INSERT INTO robustness_reports (id, prompt_variant_id, recommendation_id, total_tests, passed, failed, report_json, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#,
            &[&id as &(dyn tokio_postgres::types::ToSql + Sync), &prompt_variant_id as &(dyn tokio_postgres::types::ToSql + Sync), &recommendation_id as &(dyn tokio_postgres::types::ToSql + Sync), &total_tests, &passed, &failed, &report_json, &now],
        ).await.map_err(|e| crate::database::pg::pg_err("PG save_robustness_report", &e))?;
        Ok(())
    }

    /// Update canary percentage in PG.
    pub async fn update_canary_percentage(
        &self,
        canary_id: &str,
        new_percentage: i64,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        conn.execute(
            "UPDATE canary_rollouts SET percentage = $1 WHERE id = $2 AND status = 'active'",
            &[&new_percentage, &canary_id],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG update_canary_percentage", &e))?;
        Ok(())
    }

    /// Get snapshots for a specific recommendation.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_snapshots_for_recommendation(
        &self,
        recommendation_id: &str,
    ) -> Result<Vec<MetaOptimizerSnapshot>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let rows = conn
            .query(
                r#"SELECT id, snapshot_type, period_start, period_end, metrics_json,
                          breakdown_json, recommendation_id, runs_included, created_at::TEXT
                   FROM meta_optimizer_snapshots
                   WHERE recommendation_id = $1
                   ORDER BY created_at DESC"#,
                &[&recommendation_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_snapshots_for_recommendation", &e))?;

        Ok(rows
            .iter()
            .map(|r| MetaOptimizerSnapshot {
                id: r.get(0),
                snapshot_type: r.get(1),
                period_start: r.get(2),
                period_end: r.get(3),
                metrics_json: r.get(4),
                breakdown_json: r.get(5),
                recommendation_id: r.get(6),
                runs_included: r.get(7),
                created_at: r.get(8),
            })
            .collect())
    }

    /// Get meta-optimizer run by its associated task_run_id.
    ///
    /// Returns (run_id, optimizer_type) if found.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_optimizer_run_by_task_run_id(
        &self,
        task_run_id: &str,
    ) -> Result<Option<(String, String)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let row = conn
            .query_opt(
                "SELECT id, optimizer_type FROM meta_optimizer_runs WHERE task_run_id = $1",
                &[&task_run_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_optimizer_run_by_task_run_id", &e))?;

        Ok(row.map(|r| (r.get::<_, String>(0), r.get::<_, String>(1))))
    }

    // ========================================================================
    // Recommendations — reads
    // ========================================================================

    /// Get a single recommendation by ID.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_recommendation(
        &self,
        recommendation_id: &str,
    ) -> Result<Option<crate::meta_optimizer::types::Recommendation>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_opt(
                r#"SELECT id, optimizer_type, recommendation_type, target_agent, title, description,
                      current_value, recommended_value, evidence, confidence, status,
                      applied_at::TEXT, outcome_after_apply, optimizer_run_id, created_at::TEXT,
                      eval_result_id, eval_status
               FROM meta_optimizer_recommendations WHERE id = $1"#,
                &[&recommendation_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_recommendation", &e))?;
        Ok(row.map(|r| crate::meta_optimizer::types::Recommendation {
            id: r.get(0),
            optimizer_type: r.get(1),
            recommendation_type: r.get(2),
            target_agent: r.get(3),
            title: r.get(4),
            description: r.get(5),
            current_value: r.get(6),
            recommended_value: r.get(7),
            evidence: r.get(8),
            confidence: r.get(9),
            status: r.get(10),
            applied_at: r.get(11),
            outcome_after_apply: r.get(12),
            optimizer_run_id: r.get(13),
            created_at: r.get(14),
            eval_result_id: r.get(15),
            eval_status: r.get(16),
        }))
    }

    /// List recommendations with optional filters.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_recommendations(
        &self,
        optimizer_type: Option<&str>,
        status: Option<&str>,
    ) -> Result<Vec<crate::meta_optimizer::types::Recommendation>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let mut sql = String::from(
            r#"SELECT id, optimizer_type, recommendation_type, target_agent, title, description,
                      current_value, recommended_value, evidence, confidence, status,
                      applied_at::TEXT, outcome_after_apply, optimizer_run_id, created_at::TEXT,
                      eval_result_id, eval_status
               FROM meta_optimizer_recommendations WHERE 1=1"#,
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        let mut idx = 1u32;
        if let Some(ot) = optimizer_type {
            sql.push_str(&format!(" AND optimizer_type = ${}", idx));
            params.push(Box::new(ot.to_string()));
            idx += 1;
        }
        if let Some(st) = status {
            sql.push_str(&format!(" AND status = ${}", idx));
            params.push(Box::new(st.to_string()));
        }
        sql.push_str(" ORDER BY created_at DESC");
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_recommendations", &e))?;
        Ok(rows
            .iter()
            .map(|r| crate::meta_optimizer::types::Recommendation {
                id: r.get(0),
                optimizer_type: r.get(1),
                recommendation_type: r.get(2),
                target_agent: r.get(3),
                title: r.get(4),
                description: r.get(5),
                current_value: r.get(6),
                recommended_value: r.get(7),
                evidence: r.get(8),
                confidence: r.get(9),
                status: r.get(10),
                applied_at: r.get(11),
                outcome_after_apply: r.get(12),
                optimizer_run_id: r.get(13),
                created_at: r.get(14),
                eval_result_id: r.get(15),
                eval_status: r.get(16),
            })
            .collect())
    }

    /// Check if a recommendation with the given content hash already exists in a non-terminal state.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn is_content_duplicate(&self, content_hash: &str) -> Result<bool, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn.query_one(
            "SELECT COUNT(*) FROM meta_optimizer_recommendations WHERE content_hash = $1 AND status IN ('pending', 'canary', 'applied')",
            &[&content_hash],
        ).await.map_err(|e| crate::database::pg::pg_err("PG is_content_duplicate", &e))?;
        let count: i64 = row.get(0);
        Ok(count > 0)
    }

    /// List all optimizer runs (most recent first, limit 100).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_optimizer_runs(&self) -> Result<Vec<MetaOptimizerRun>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT id, optimizer_type, trigger_type,
                      runs_analyzed::bigint, recommendations_produced::bigint,
                      task_run_id, status, created_at::TEXT, completed_at::TEXT
               FROM meta_optimizer_runs ORDER BY created_at DESC LIMIT 100"#,
                &[],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_optimizer_runs", &e))?;
        Ok(rows
            .iter()
            .map(|r| MetaOptimizerRun {
                id: r.get(0),
                optimizer_type: r.get(1),
                trigger_type: r.get(2),
                runs_analyzed: r.get(3),
                recommendations_produced: r.get(4),
                task_run_id: r.get(5),
                status: r.get(6),
                created_at: r.get(7),
                completed_at: r.get(8),
            })
            .collect())
    }

    /// List snapshots with optional type filter.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_snapshots(
        &self,
        snapshot_type: Option<&str>,
    ) -> Result<Vec<MetaOptimizerSnapshot>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = if let Some(st) = snapshot_type {
            conn.query(
                r#"SELECT id, snapshot_type, period_start, period_end, metrics_json,
                          breakdown_json, recommendation_id, runs_included, created_at::TEXT
                   FROM meta_optimizer_snapshots WHERE snapshot_type = $1
                   ORDER BY created_at DESC LIMIT 100"#,
                &[&st],
            )
            .await
        } else {
            conn.query(
                r#"SELECT id, snapshot_type, period_start, period_end, metrics_json,
                          breakdown_json, recommendation_id, runs_included, created_at::TEXT
                   FROM meta_optimizer_snapshots ORDER BY created_at DESC LIMIT 100"#,
                &[],
            )
            .await
        }
        .map_err(|e| crate::database::pg::pg_err("PG list_snapshots", &e))?;
        Ok(rows
            .iter()
            .map(|r| MetaOptimizerSnapshot {
                id: r.get(0),
                snapshot_type: r.get(1),
                period_start: r.get(2),
                period_end: r.get(3),
                metrics_json: r.get(4),
                breakdown_json: r.get(5),
                recommendation_id: r.get(6),
                runs_included: r.get(7),
                created_at: r.get(8),
            })
            .collect())
    }

    /// Get the latest baseline snapshot for a given type.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_latest_baseline_snapshot(
        &self,
        snapshot_type: &str,
    ) -> Result<Option<MetaOptimizerSnapshot>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_opt(
                r#"SELECT id, snapshot_type, period_start, period_end, metrics_json,
                      breakdown_json, recommendation_id, runs_included, created_at::TEXT
               FROM meta_optimizer_snapshots WHERE snapshot_type = $1
               ORDER BY created_at DESC LIMIT 1"#,
                &[&snapshot_type],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_latest_baseline_snapshot", &e))?;
        Ok(row.map(|r| MetaOptimizerSnapshot {
            id: r.get(0),
            snapshot_type: r.get(1),
            period_start: r.get(2),
            period_end: r.get(3),
            metrics_json: r.get(4),
            breakdown_json: r.get(5),
            recommendation_id: r.get(6),
            runs_included: r.get(7),
            created_at: r.get(8),
        }))
    }

    /// Count applied recommendations.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn count_applied_recommendations(&self) -> Result<i64, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_one(
                "SELECT COUNT(*) FROM meta_optimizer_recommendations WHERE status = 'applied'",
                &[],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG count_applied_recommendations", &e))?;
        Ok(row.get(0))
    }

    // ========================================================================
    // Eval specs — reads
    // ========================================================================

    /// List eval specs, optionally filtered by target agent.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_eval_specs(&self, target_agent: Option<&str>) -> Result<Vec<String>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = if let Some(ta) = target_agent {
            conn.query(
                "SELECT spec_json FROM eval_specs WHERE target_agent = $1 ORDER BY updated_at DESC",
                &[&ta],
            )
            .await
        } else {
            conn.query(
                "SELECT spec_json FROM eval_specs ORDER BY updated_at DESC",
                &[],
            )
            .await
        }
        .map_err(|e| crate::database::pg::pg_err("PG list_eval_specs", &e))?;
        Ok(rows.iter().map(|r| r.get::<_, String>(0)).collect())
    }

    /// Get a single eval spec by ID (returns the spec_json).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_eval_spec(&self, spec_id: &str) -> Result<Option<String>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_opt(
                "SELECT spec_json FROM eval_specs WHERE id = $1",
                &[&spec_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_eval_spec", &e))?;
        Ok(row.map(|r| r.get::<_, String>(0)))
    }

    /// List eval results, optionally filtered by spec or recommendation.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_eval_results(
        &self,
        spec_id: Option<&str>,
        recommendation_id: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let mut sql = String::from("SELECT result_json FROM eval_results WHERE 1=1");
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        let mut idx = 1u32;
        if let Some(s) = spec_id {
            sql.push_str(&format!(" AND spec_id = ${}", idx));
            params.push(Box::new(s.to_string()));
            idx += 1;
        }
        if let Some(r) = recommendation_id {
            sql.push_str(&format!(" AND recommendation_id = ${}", idx));
            params.push(Box::new(r.to_string()));
        }
        sql.push_str(" ORDER BY created_at DESC LIMIT 50");
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_eval_results", &e))?;
        Ok(rows.iter().map(|r| r.get::<_, String>(0)).collect())
    }

    // ========================================================================
    // Golden datasets — reads
    // ========================================================================

    /// List golden datasets, optionally filtered by agent type.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_golden_datasets(
        &self,
        agent_type: Option<&str>,
    ) -> Result<Vec<(String, String, String, String, String, String)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = if let Some(at) = agent_type {
            conn.query(
                "SELECT id, agent_type, name, entries_json, created_at, updated_at FROM golden_datasets WHERE agent_type = $1 ORDER BY updated_at DESC",
                &[&at],
            ).await
        } else {
            conn.query(
                "SELECT id, agent_type, name, entries_json, created_at, updated_at FROM golden_datasets ORDER BY updated_at DESC",
                &[],
            ).await
        }.map_err(|e| crate::database::pg::pg_err("PG list_golden_datasets", &e))?;
        Ok(rows
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5)))
            .collect())
    }

    // ========================================================================
    // Robustness reports — reads
    // ========================================================================

    /// List robustness reports, optionally filtered.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_robustness_reports(
        &self,
        prompt_variant_id: Option<&str>,
        recommendation_id: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let mut sql = String::from("SELECT report_json FROM robustness_reports WHERE 1=1");
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        let mut idx = 1u32;
        if let Some(v) = prompt_variant_id {
            sql.push_str(&format!(" AND prompt_variant_id = ${}", idx));
            params.push(Box::new(v.to_string()));
            idx += 1;
        }
        if let Some(r) = recommendation_id {
            sql.push_str(&format!(" AND recommendation_id = ${}", idx));
            params.push(Box::new(r.to_string()));
        }
        sql.push_str(" ORDER BY created_at DESC LIMIT 50");
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_robustness_reports", &e))?;
        Ok(rows.iter().map(|r| r.get::<_, String>(0)).collect())
    }

    // ========================================================================
    // Prompt evolution — reads
    // ========================================================================

    /// Check whether there is an active (no verdict yet) evolution entry for an agent type.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn has_active_evolution(&self, agent_type: &str) -> Result<bool, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn.query_one(
            "SELECT COUNT(*) FROM prompt_evolution WHERE agent_type = $1 AND canary_verdict IS NULL",
            &[&agent_type],
        ).await.map_err(|e| crate::database::pg::pg_err("PG has_active_evolution", &e))?;
        let count: i64 = row.get(0);
        Ok(count > 0)
    }

    /// Get the most recent rejected evolution entry for an agent type.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_latest_rejected_evolution(
        &self,
        agent_type: &str,
    ) -> Result<Option<crate::meta_optimizer::prompt_evolution::PromptEvolutionEntry>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_opt(
                r#"SELECT id, agent_type, parent_variant_id, variant_id, recommendation_id,
                      critique, changes_summary, canary_verdict, score_before, score_after,
                      baseline_prompt_hash, COALESCE(consecutive_rejections, 0), created_at::text
               FROM prompt_evolution
               WHERE agent_type = $1 AND canary_verdict = 'reject'
               ORDER BY created_at DESC LIMIT 1"#,
                &[&agent_type],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_latest_rejected_evolution", &e))?;
        Ok(row.map(
            |r| crate::meta_optimizer::prompt_evolution::PromptEvolutionEntry {
                id: r.get(0),
                agent_type: r.get(1),
                parent_variant_id: r.get(2),
                variant_id: r.get(3),
                recommendation_id: r.get(4),
                critique: r.get(5),
                changes_summary: r.get(6),
                canary_verdict: r.get(7),
                score_before: r.get(8),
                score_after: r.get(9),
                baseline_prompt_hash: r.get(10),
                consecutive_rejections: r.get::<_, Option<i32>>(11).unwrap_or(0),
                created_at: r.get(12),
            },
        ))
    }

    /// Check cooldown: returns true if an evolution entry exists within cutoff.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn is_in_evolution_cooldown(
        &self,
        agent_type: &str,
        cutoff: &str,
    ) -> Result<bool, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_one(
                "SELECT COUNT(*) FROM prompt_evolution WHERE agent_type = $1 AND created_at > $2",
                &[&agent_type, &cutoff],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG is_in_evolution_cooldown", &e))?;
        let count: i64 = row.get(0);
        Ok(count > 0)
    }

    /// Count consecutive recent rejections for an agent type.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn count_consecutive_rejections(&self, agent_type: &str) -> Result<i32, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT canary_verdict FROM prompt_evolution
               WHERE agent_type = $1 AND canary_verdict IS NOT NULL
               ORDER BY created_at DESC LIMIT 10"#,
                &[&agent_type],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG count_consecutive_rejections", &e))?;
        let mut count = 0i32;
        for r in &rows {
            let v: String = r.get(0);
            if v == "reject" {
                count += 1;
            } else {
                break;
            }
        }
        Ok(count)
    }

    /// Get rejected prompt contents for an agent type (for similarity comparison).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_rejected_prompt_contents(
        &self,
        agent_type: &str,
    ) -> Result<Vec<(String, String)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT pe.variant_id, pr.prompt_content
               FROM prompt_evolution pe
               INNER JOIN prompt_registry pr ON pr.id = pe.variant_id
               WHERE pe.agent_type = $1 AND pe.canary_verdict = 'reject'
               ORDER BY pe.created_at DESC LIMIT 10"#,
                &[&agent_type],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_rejected_prompt_contents", &e))?;
        Ok(rows
            .iter()
            .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
            .collect())
    }

    /// Check if baseline prompt has drifted.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn has_baseline_drifted(
        &self,
        agent_type: &str,
        current_hash: &str,
    ) -> Result<bool, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_opt(
                r#"SELECT baseline_prompt_hash FROM prompt_evolution
               WHERE agent_type = $1 AND canary_verdict IS NULL
               ORDER BY created_at DESC LIMIT 1"#,
                &[&agent_type],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG has_baseline_drifted", &e))?;
        match row {
            Some(r) => {
                let h: Option<String> = r.get(0);
                match h {
                    Some(ref hash) if !hash.is_empty() => Ok(hash != current_hash),
                    _ => Ok(false),
                }
            }
            None => Ok(false),
        }
    }

    // ========================================================================
    // Canary — reads
    // ========================================================================

    /// Get completed canary rollouts for history display.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_canary_history(&self, limit: i64) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT c.id, c.recommendation_id, c.percentage, c.status,
                      c.start_date::text, c.end_date::text,
                      c.baseline_run_count, c.canary_run_count,
                      c.baseline_metrics_json, c.canary_metrics_json, c.created_at::text,
                      r.title, r.target_agent, r.recommendation_type
               FROM canary_rollouts c
               LEFT JOIN meta_optimizer_recommendations r ON r.id = c.recommendation_id
               WHERE c.status IN ('promoted', 'rolled_back')
               ORDER BY c.end_date DESC
               LIMIT $1"#,
                &[&limit],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_canary_history", &e))?;
        Ok(rows
            .iter()
            .map(|row| {
                serde_json::json!({
                    "id": row.get::<_, String>(0),
                    "recommendation_id": row.get::<_, String>(1),
                    "percentage": row.get::<_, i64>(2),
                    "status": row.get::<_, String>(3),
                    "start_date": row.get::<_, Option<String>>(4),
                    "end_date": row.get::<_, Option<String>>(5),
                    "baseline_run_count": row.get::<_, i64>(6),
                    "canary_run_count": row.get::<_, i64>(7),
                    "baseline_metrics_json": row.get::<_, String>(8),
                    "canary_metrics_json": row.get::<_, String>(9),
                    "created_at": row.get::<_, Option<String>>(10),
                    "recommendation_title": row.get::<_, Option<String>>(11),
                    "target_agent": row.get::<_, Option<String>>(12),
                    "recommendation_type": row.get::<_, Option<String>>(13),
                })
            })
            .collect())
    }

    /// Probabilistic check: should this run use the canary config?
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn should_apply_canary(&self, recommendation_id: &str) -> Result<bool, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn.query_opt(
            "SELECT percentage FROM canary_rollouts WHERE recommendation_id = $1 AND status = 'active' LIMIT 1",
            &[&recommendation_id],
        ).await.map_err(|e| crate::database::pg::pg_err("PG should_apply_canary", &e))?;
        match row {
            Some(r) => {
                let percentage: i64 = r.get(0);
                if percentage <= 0 {
                    return Ok(false);
                }
                let roll: f64 = rand::random::<f64>() * 100.0;
                Ok(roll < percentage as f64)
            }
            None => Ok(false),
        }
    }

    // ========================================================================
    // Tiered query helpers for meta-optimizer API endpoints
    // ========================================================================

    /// Learning outcomes L0 summary: counts and averages grouped by status.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_learning_outcomes_l0(
        &self,
        status: Option<&str>,
        workflow_architecture: Option<&str>,
    ) -> Result<Vec<crate::meta_optimizer::types::LearningOutcomeSummaryL0>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let mut sql = String::from(
            r#"SELECT status,
                      COUNT(*)::bigint as run_count,
                      COALESCE(AVG(duration_secs), 0.0) as avg_duration_secs,
                      COALESCE(AVG(iterations::double precision), 0.0) as avg_iterations
               FROM learning_outcomes
               WHERE 1=1"#,
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        if let Some(s) = status {
            params.push(Box::new(s.to_string()));
            sql.push_str(&format!(" AND status = ${}", params.len()));
        }
        if let Some(wa) = workflow_architecture {
            params.push(Box::new(wa.to_string()));
            sql.push_str(&format!(" AND workflow_architecture = ${}", params.len()));
        }
        sql.push_str(" GROUP BY status ORDER BY run_count DESC");

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_learning_outcomes_l0", &e))?;

        Ok(rows
            .iter()
            .map(|r| crate::meta_optimizer::types::LearningOutcomeSummaryL0 {
                status: r.get(0),
                run_count: r.get(1),
                avg_duration_secs: r.get(2),
                avg_iterations: r.get(3),
            })
            .collect())
    }

    /// Learning outcomes L1 details.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_learning_outcomes_l1(
        &self,
        status: Option<&str>,
        workflow_architecture: Option<&str>,
        limit: u32,
    ) -> Result<Vec<crate::meta_optimizer::types::LearningOutcomeDetailL1>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let mut sql = String::from(
            r#"SELECT id, task_id, status, duration_secs, iterations::bigint,
                      workflow_architecture, error_type, created_at::TEXT
               FROM learning_outcomes WHERE 1=1"#,
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        if let Some(s) = status {
            params.push(Box::new(s.to_string()));
            sql.push_str(&format!(" AND status = ${}", params.len()));
        }
        if let Some(wa) = workflow_architecture {
            params.push(Box::new(wa.to_string()));
            sql.push_str(&format!(" AND workflow_architecture = ${}", params.len()));
        }
        sql.push_str(&format!(" ORDER BY created_at DESC LIMIT {}", limit));

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_learning_outcomes_l1", &e))?;

        Ok(rows
            .iter()
            .map(|r| crate::meta_optimizer::types::LearningOutcomeDetailL1 {
                id: r.get(0),
                task_id: r.get(1),
                status: r.get(2),
                duration_secs: r.get(3),
                iterations: r.get(4),
                workflow_architecture: r.get(5),
                error_type: r.get(6),
                created_at: r.get(7),
            })
            .collect())
    }

    /// Learning outcomes L2 full records.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_learning_outcomes_l2(
        &self,
        status: Option<&str>,
        workflow_architecture: Option<&str>,
        limit: u32,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let mut sql = String::from(
            r#"SELECT id, task_id, status, duration_secs, iterations, strategy,
                      tools_used, files_modified, error_type, error_message,
                      workflow_architecture, created_at::TEXT, step_count,
                      verification_step_count, agentic_step_count, has_ui_bridge,
                      technology_tags, domain_tags, complexity_tier
               FROM learning_outcomes WHERE 1=1"#,
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        if let Some(s) = status {
            params.push(Box::new(s.to_string()));
            sql.push_str(&format!(" AND status = ${}", params.len()));
        }
        if let Some(wa) = workflow_architecture {
            params.push(Box::new(wa.to_string()));
            sql.push_str(&format!(" AND workflow_architecture = ${}", params.len()));
        }
        sql.push_str(&format!(" ORDER BY created_at DESC LIMIT {}", limit));

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_learning_outcomes_l2", &e))?;

        Ok(rows.iter().map(|r| {
            let tech_tags: Option<String> = r.get(16);
            let domain_tags: Option<String> = r.get(17);
            serde_json::json!({
                "id": r.get::<_, String>(0),
                "task_id": r.get::<_, String>(1),
                "status": r.get::<_, String>(2),
                "duration_secs": r.get::<_, Option<f64>>(3),
                "iterations": r.get::<_, Option<i32>>(4),
                "strategy": r.get::<_, Option<String>>(5),
                "tools_used": r.get::<_, Option<String>>(6),
                "files_modified": r.get::<_, Option<String>>(7),
                "error_type": r.get::<_, Option<String>>(8),
                "error_message": r.get::<_, Option<String>>(9),
                "workflow_architecture": r.get::<_, Option<String>>(10),
                "created_at": r.get::<_, String>(11),
                "step_count": r.get::<_, Option<i64>>(12),
                "verification_step_count": r.get::<_, Option<i64>>(13),
                "agentic_step_count": r.get::<_, Option<i64>>(14),
                "has_ui_bridge": r.get::<_, Option<bool>>(15),
                "technology_tags": tech_tags.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()),
                "domain_tags": domain_tags.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()),
                "complexity_tier": r.get::<_, Option<String>>(18),
            })
        }).collect())
    }

    /// Generation feedback L0 summary.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_generation_feedback_l0(
        &self,
        feedback_type: Option<&str>,
    ) -> Result<Vec<crate::meta_optimizer::types::GenerationFeedbackSummaryL0>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let mut sql = String::from(
            r#"SELECT feedback_type,
                      COUNT(*)::bigint as total_count,
                      AVG(rating::double precision) as avg_rating
               FROM workflow_generation_feedback WHERE 1=1"#,
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        if let Some(ft) = feedback_type {
            params.push(Box::new(ft.to_string()));
            sql.push_str(&format!(" AND feedback_type = ${}", params.len()));
        }
        sql.push_str(" GROUP BY feedback_type ORDER BY total_count DESC");

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_generation_feedback_l0", &e))?;

        Ok(rows
            .iter()
            .map(
                |r| crate::meta_optimizer::types::GenerationFeedbackSummaryL0 {
                    feedback_type: r.get(0),
                    total_count: r.get(1),
                    avg_rating: r.get(2),
                },
            )
            .collect())
    }

    /// Generation feedback L1 details.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_generation_feedback_l1(
        &self,
        feedback_type: Option<&str>,
        limit: u32,
    ) -> Result<Vec<crate::meta_optimizer::types::GenerationFeedbackDetailL1>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let mut sql = String::from(
            r#"SELECT id, feedback_type, edited_field, rating::bigint,
                      workflow_category, created_at::TEXT
               FROM workflow_generation_feedback WHERE 1=1"#,
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        if let Some(ft) = feedback_type {
            params.push(Box::new(ft.to_string()));
            sql.push_str(&format!(" AND feedback_type = ${}", params.len()));
        }
        sql.push_str(&format!(" ORDER BY created_at DESC LIMIT {}", limit));

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_generation_feedback_l1", &e))?;

        Ok(rows
            .iter()
            .map(
                |r| crate::meta_optimizer::types::GenerationFeedbackDetailL1 {
                    id: r.get(0),
                    feedback_type: r.get(1),
                    edited_field: r.get(2),
                    rating: r.get(3),
                    workflow_category: r.get(4),
                    created_at: r.get(5),
                },
            )
            .collect())
    }

    /// Generation feedback L2 full records.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_generation_feedback_l2(
        &self,
        feedback_type: Option<&str>,
        limit: u32,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let mut sql = String::from(
            r#"SELECT id, workflow_id, task_run_id, feedback_type, edited_field,
                      old_value, new_value, delete_reason, rating, rating_comment,
                      workflow_category, workflow_description, created_at::TEXT
               FROM workflow_generation_feedback WHERE 1=1"#,
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        if let Some(ft) = feedback_type {
            params.push(Box::new(ft.to_string()));
            sql.push_str(&format!(" AND feedback_type = ${}", params.len()));
        }
        sql.push_str(&format!(" ORDER BY created_at DESC LIMIT {}", limit));

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_generation_feedback_l2", &e))?;

        Ok(rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.get::<_, String>(0),
                    "workflow_id": r.get::<_, uuid::Uuid>(1).to_string(),
                    "task_run_id": r.get::<_, Option<String>>(2),
                    "feedback_type": r.get::<_, String>(3),
                    "edited_field": r.get::<_, Option<String>>(4),
                    "old_value": r.get::<_, Option<String>>(5),
                    "new_value": r.get::<_, Option<String>>(6),
                    "delete_reason": r.get::<_, Option<String>>(7),
                    "rating": r.get::<_, Option<i32>>(8),
                    "rating_comment": r.get::<_, Option<String>>(9),
                    "workflow_category": r.get::<_, Option<String>>(10),
                    "workflow_description": r.get::<_, Option<String>>(11),
                    "created_at": r.get::<_, String>(12),
                })
            })
            .collect())
    }

    /// Reflection fixes L0 summary (for cross-workflow view).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_reflection_fixes_l0(
        &self,
        source_agent: Option<&str>,
    ) -> Result<Vec<crate::meta_optimizer::types::ReflectionFixSummaryL0>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let mut sql = String::from(
            r#"SELECT fix_type,
                      COUNT(*)::bigint as total_count,
                      SUM(CASE WHEN effectiveness = 'effective' THEN 1 ELSE 0 END)::bigint as effective_count
               FROM reflection_fixes WHERE 1=1"#,
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        if let Some(agent) = source_agent {
            params.push(Box::new(agent.to_string()));
            sql.push_str(&format!(" AND source_agent = ${}", params.len()));
        }
        sql.push_str(" GROUP BY fix_type ORDER BY total_count DESC");

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_reflection_fixes_l0", &e))?;

        Ok(rows
            .iter()
            .map(|r| crate::meta_optimizer::types::ReflectionFixSummaryL0 {
                fix_type: r.get(0),
                total_count: r.get(1),
                effective_count: r.get(2),
            })
            .collect())
    }

    /// Reflection fixes L1 details.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_reflection_fixes_l1(
        &self,
        source_agent: Option<&str>,
        limit: i64,
    ) -> Result<Vec<crate::meta_optimizer::types::ReflectionFixDetailL1>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let mut sql = String::from(
            r#"SELECT id, fix_type, fix_description, confidence,
                      effectiveness, source_agent, created_at::TEXT
               FROM reflection_fixes WHERE 1=1"#,
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        if let Some(agent) = source_agent {
            params.push(Box::new(agent.to_string()));
            sql.push_str(&format!(" AND source_agent = ${}", params.len()));
        }
        sql.push_str(&format!(" ORDER BY created_at DESC LIMIT {}", limit));

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_reflection_fixes_l1", &e))?;

        Ok(rows
            .iter()
            .map(|r| crate::meta_optimizer::types::ReflectionFixDetailL1 {
                id: r.get(0),
                fix_type: r.get(1),
                fix_description: r.get(2),
                confidence: r.get(3),
                effectiveness: r.get(4),
                source_agent: r.get(5),
                created_at: r.get(6),
            })
            .collect())
    }

    /// Reflection fixes L2 full records.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_reflection_fixes_l2(
        &self,
        source_agent: Option<&str>,
        limit: i64,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let mut sql = String::from(
            r#"SELECT id, source_task_run_id, reflection_task_run_id,
                      source_finding_id, source_knowledge_id,
                      fix_type, fix_description, file_changed,
                      old_value, new_value, confidence, status,
                      effectiveness, effectiveness_evidence,
                      applied_at::TEXT, evaluated_at::TEXT, created_at::TEXT,
                      content_hash, source_agent, reflection_scope,
                      project_path, reuse_count,
                      reasoning, alternatives_considered,
                      applicability_context
               FROM reflection_fixes WHERE 1=1"#,
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        if let Some(agent) = source_agent {
            params.push(Box::new(agent.to_string()));
            sql.push_str(&format!(" AND source_agent = ${}", params.len()));
        }
        sql.push_str(&format!(" ORDER BY created_at DESC LIMIT {}", limit));

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn
            .query(&sql, &param_refs)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_reflection_fixes_l2", &e))?;

        Ok(rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.get::<_, String>(0),
                    "source_task_run_id": r.get::<_, String>(1),
                    "reflection_task_run_id": r.get::<_, String>(2),
                    "source_finding_id": r.get::<_, Option<String>>(3),
                    "source_knowledge_id": r.get::<_, Option<String>>(4),
                    "fix_type": r.get::<_, String>(5),
                    "fix_description": r.get::<_, String>(6),
                    "file_changed": r.get::<_, Option<String>>(7),
                    "old_value": r.get::<_, Option<String>>(8),
                    "new_value": r.get::<_, Option<String>>(9),
                    "confidence": r.get::<_, String>(10),
                    "status": r.get::<_, String>(11),
                    "effectiveness": r.get::<_, Option<String>>(12),
                    "effectiveness_evidence": r.get::<_, Option<String>>(13),
                    "applied_at": r.get::<_, String>(14),
                    "evaluated_at": r.get::<_, Option<String>>(15),
                    "created_at": r.get::<_, String>(16),
                    "content_hash": r.get::<_, Option<String>>(17),
                    "source_agent": r.get::<_, Option<String>>(18),
                    "reflection_scope": r.get::<_, Option<String>>(19),
                    "project_path": r.get::<_, Option<String>>(20),
                    "reuse_count": r.get::<_, Option<i32>>(21),
                    "reasoning": r.get::<_, Option<String>>(22),
                    "alternatives_considered": r.get::<_, Option<String>>(23),
                    "applicability_context": r.get::<_, Option<String>>(24),
                })
            })
            .collect())
    }

    /// Get recommendation metadata (title, target_agent, type) for a recommendation ID.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_recommendation_metadata(
        &self,
        rec_id: &str,
    ) -> Result<Option<(Option<String>, Option<String>, Option<String>)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn.query_opt(
            "SELECT title, target_agent, recommendation_type FROM meta_optimizer_recommendations WHERE id = $1",
            &[&rec_id],
        ).await.map_err(|e| crate::database::pg::pg_err("PG get_recommendation_metadata", &e))?;

        Ok(row.map(|r| (r.get(0), r.get(1), r.get(2))))
    }

    /// Update evolution verdict by variant_id.
    pub async fn update_evolution_verdict_by_variant(
        &self,
        variant_id: &str,
        verdict: &str,
        score_after: Option<f64>,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        conn.execute(
            "UPDATE prompt_evolution SET canary_verdict = $1, score_after = $2 WHERE variant_id = $3 AND canary_verdict IS NULL",
            &[&verdict, &score_after as &(dyn tokio_postgres::types::ToSql + Sync), &variant_id],
        ).await.map_err(|e| crate::database::pg::pg_err("PG update_evolution_verdict_by_variant", &e))?;
        Ok(())
    }

    // =========================================================================
    // Optimizer Context (PG equivalent of meta_optimizer_api context builder)
    // =========================================================================

    /// PG equivalent of the optimizer context builder in meta_optimizer_api.rs.
    /// Returns a markdown-formatted context string for AI consumption.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_optimizer_context(&self, is_pipeline: bool) -> Result<String, String> {
        use std::fmt::Write;
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool: {}", e))?;
        let since = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
        let mut out = String::new();

        // 1. Performance Summary
        let result = conn
            .query_one(
                // SUM returns NULL (not 0) when zero rows match, which
                // panics on r.get::<_, i64>. COALESCE keeps the Rust side
                // NULL-free even if the `if total > 0` guard below drifts.
                r#"SELECT
                    COUNT(*) as total_runs,
                    COALESCE(SUM(CASE WHEN status='success' THEN 1 ELSE 0 END), 0)::BIGINT as successful,
                    COALESCE(SUM(CASE WHEN status='partial' THEN 1 ELSE 0 END), 0)::BIGINT as partial,
                    COALESCE(SUM(CASE WHEN status='failure' THEN 1 ELSE 0 END), 0)::BIGINT as failed,
                    COALESCE(ROUND(AVG(duration_secs)::numeric, 1), 0) as avg_duration,
                    COALESCE(ROUND(AVG(iterations)::numeric, 1), 0) as avg_iterations
                FROM learning_outcomes
                WHERE created_at > $1
                  AND (iterations IS NULL OR iterations > 0)"#,
                &[&since],
            )
            .await;

        if let Ok(row) = result {
            let total: i64 = row.get(0);
            if total > 0 {
                let success: i64 = row.get(1);
                let partial: i64 = row.get(2);
                let failed: i64 = row.get(3);
                let success_pct = 100.0 * success as f64 / total as f64;
                let partial_pct = 100.0 * partial as f64 / total as f64;
                let failed_pct = 100.0 * failed as f64 / total as f64;

                let _ = writeln!(out, "## Performance Summary (last 30 days)");
                let _ = writeln!(
                    out,
                    "- {} total runs: {} successful ({:.1}%), {} partial ({:.1}%), {} failed ({:.1}%)",
                    total, success, success_pct, partial, partial_pct, failed, failed_pct
                );
            }
        }

        // 2. Recent optimizer runs
        let runs = conn
            .query(
                r#"SELECT id, optimizer_type, status, runs_analyzed,
                          recommendations_produced, created_at::TEXT
                   FROM meta_optimizer_runs
                   ORDER BY created_at DESC LIMIT 5"#,
                &[],
            )
            .await
            .unwrap_or_default();

        if !runs.is_empty() {
            let _ = writeln!(out, "\n## Recent Optimizer Runs");
            for row in &runs {
                let opt_type: String = row.get(1);
                let status: String = row.get(2);
                let runs_analyzed: i32 = row.get(3);
                let recs: i32 = row.get(4);
                let _ = writeln!(
                    out,
                    "- {} optimizer: {} ({} runs analyzed, {} recommendations)",
                    opt_type, status, runs_analyzed, recs
                );
            }
        }

        // 3. Active recommendations
        let recs = conn
            .query(
                r#"SELECT optimizer_type, recommendation_type, title, status
                   FROM meta_optimizer_recommendations
                   WHERE status IN ('pending', 'applied')
                   ORDER BY created_at DESC LIMIT 10"#,
                &[],
            )
            .await
            .unwrap_or_default();

        if !recs.is_empty() {
            let _ = writeln!(out, "\n## Active Recommendations");
            for row in &recs {
                let opt_type: String = row.get(0);
                let title: String = row.get(2);
                let status: String = row.get(3);
                let _ = writeln!(out, "- [{}] {} ({})", opt_type, title, status);
            }
        }

        if out.is_empty() {
            let _ = writeln!(out, "No optimizer data available for the last 30 days.");
        }

        Ok(out)
    }

    /// PG equivalent of iteration history queries (L0 summary).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_iteration_history_l0(
        &self,
        limit: i64,
        status_filter: Option<&str>,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool: {}", e))?;

        let rows = if let Some(status) = status_filter {
            conn.query(
                r#"SELECT status, iteration_history
                   FROM task_runs
                   WHERE iteration_history IS NOT NULL
                     AND iteration_history != '[]'
                     AND status = $1
                   ORDER BY created_at DESC LIMIT $2"#,
                &[&status, &limit],
            )
            .await
        } else {
            conn.query(
                r#"SELECT status, iteration_history
                   FROM task_runs
                   WHERE iteration_history IS NOT NULL
                     AND iteration_history != '[]'
                   ORDER BY created_at DESC LIMIT $1"#,
                &[&limit],
            )
            .await
        }
        .map_err(|e| crate::database::pg::pg_err("PG iteration_history_l0", &e))?;

        // Group by status and compute aggregates
        let mut groups: std::collections::HashMap<String, Vec<Vec<serde_json::Value>>> =
            std::collections::HashMap::new();
        for row in &rows {
            let status: String = row.get(0);
            let history_json: String = row.get(1);
            if let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(&history_json) {
                groups.entry(status).or_default().push(entries);
            }
        }

        let mut summaries = Vec::new();
        for (status, runs) in &groups {
            let run_count = runs.len() as i64;
            let mut total_iterations: usize = 0;
            let mut total_confidence_delta: f64 = 0.0;
            let mut approach_counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for entries in runs {
                total_iterations += entries.len();
                for e in entries {
                    if let Some(d) = e.get("confidence_delta").and_then(|d| d.as_f64()) {
                        total_confidence_delta += d;
                    }
                    if let Some(a) = e.get("approach").and_then(|a| a.as_str()) {
                        *approach_counts.entry(a.to_string()).or_default() += 1;
                    }
                }
            }

            let avg_iterations = if run_count > 0 {
                total_iterations as f64 / run_count as f64
            } else {
                0.0
            };
            let avg_confidence_delta = if total_iterations > 0 {
                total_confidence_delta / total_iterations as f64
            } else {
                0.0
            };

            summaries.push(serde_json::json!({
                "status": status,
                "run_count": run_count,
                "avg_iterations": avg_iterations,
                "avg_confidence_delta": avg_confidence_delta,
                "top_approaches": approach_counts,
            }));
        }

        Ok(summaries)
    }

    /// PG equivalent of iteration history queries (L1 per-run details).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_iteration_history_l1(
        &self,
        limit: i64,
        status_filter: Option<&str>,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool: {}", e))?;

        let rows = if let Some(status) = status_filter {
            conn.query(
                r#"SELECT id, task_name, status, iteration_history, created_at
                   FROM task_runs
                   WHERE iteration_history IS NOT NULL
                     AND iteration_history != '[]'
                     AND status = $1
                   ORDER BY created_at DESC LIMIT $2"#,
                &[&status, &limit],
            )
            .await
        } else {
            conn.query(
                r#"SELECT id, task_name, status, iteration_history, created_at
                   FROM task_runs
                   WHERE iteration_history IS NOT NULL
                     AND iteration_history != '[]'
                   ORDER BY created_at DESC LIMIT $1"#,
                &[&limit],
            )
            .await
        }
        .map_err(|e| crate::database::pg::pg_err("PG iteration_history_l1", &e))?;

        let details: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| {
                let id: String = row.get(0);
                let task_name: String = row.get(1);
                let status: String = row.get(2);
                let history_json: String = row.get(3);
                let created_at: String = row.get(4);

                let entries: Vec<serde_json::Value> =
                    serde_json::from_str(&history_json).unwrap_or_default();
                let iteration_count = entries.len();
                let total_confidence_delta: f64 = entries
                    .iter()
                    .filter_map(|e| e.get("confidence_delta").and_then(|d| d.as_f64()))
                    .sum();
                let approaches: Vec<String> = entries
                    .iter()
                    .filter_map(|e| e.get("approach").and_then(|a| a.as_str()).map(String::from))
                    .collect();

                serde_json::json!({
                    "task_run_id": id,
                    "task_name": task_name,
                    "status": status,
                    "iteration_count": iteration_count,
                    "total_confidence_delta": total_confidence_delta,
                    "approaches": approaches,
                    "created_at": created_at,
                })
            })
            .collect();

        Ok(details)
    }

    /// PG equivalent of iteration history queries (L2 full raw data).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_iteration_history_l2(
        &self,
        limit: i64,
        status_filter: Option<&str>,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool: {}", e))?;

        let rows = if let Some(status) = status_filter {
            conn.query(
                r#"SELECT id, task_name, status, iteration_history, created_at
                   FROM task_runs
                   WHERE iteration_history IS NOT NULL
                     AND iteration_history != '[]'
                     AND status = $1
                   ORDER BY created_at DESC LIMIT $2"#,
                &[&status, &limit],
            )
            .await
        } else {
            conn.query(
                r#"SELECT id, task_name, status, iteration_history, created_at
                   FROM task_runs
                   WHERE iteration_history IS NOT NULL
                     AND iteration_history != '[]'
                   ORDER BY created_at DESC LIMIT $1"#,
                &[&limit],
            )
            .await
        }
        .map_err(|e| crate::database::pg::pg_err("PG iteration_history_l2", &e))?;

        let full: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| {
                let id: String = row.get(0);
                let task_name: String = row.get(1);
                let status: String = row.get(2);
                let history_json: String = row.get(3);
                let created_at: String = row.get(4);
                let entries: serde_json::Value =
                    serde_json::from_str(&history_json).unwrap_or_default();

                serde_json::json!({
                    "task_run_id": id,
                    "task_name": task_name,
                    "status": status,
                    "iteration_history": entries,
                    "created_at": created_at,
                })
            })
            .collect();

        Ok(full)
    }

    // ========================================================================
    // Cost optimizer — pipeline_agent_traces queries
    // ========================================================================

    /// Query per-agent token/cost averages over the last 30 days (non-zero tokens only).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn query_agent_cost_stats(
        &self,
        since: &str,
    ) -> Result<Vec<(String, i64, f64, f64, f64, f64)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT
                    agent_type,
                    COUNT(*)::bigint as run_count,
                    ROUND(AVG(tokens_in)::numeric, 0)::double precision as avg_tokens_in,
                    ROUND(AVG(tokens_out)::numeric, 0)::double precision as avg_tokens_out,
                    ROUND(AVG(cost_usd)::numeric, 6)::double precision as avg_cost,
                    ROUND(SUM(cost_usd)::numeric, 4)::double precision as total_cost
                FROM pipeline_agent_traces
                WHERE created_at > $1
                    AND (tokens_in > 0 OR tokens_out > 0)
                GROUP BY agent_type
                ORDER BY total_cost DESC"#,
                &[&since],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query_agent_cost_stats", &e))?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<_, String>(0),
                    r.get::<_, i64>(1),
                    r.get::<_, f64>(2),
                    r.get::<_, f64>(3),
                    r.get::<_, f64>(4),
                    r.get::<_, f64>(5),
                )
            })
            .collect())
    }

    /// Query agents that have traces but zero tokens (instrumentation gap).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn query_zero_token_agents(&self, since: &str) -> Result<Vec<(String, i64)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT agent_type, COUNT(*)::bigint as run_count
                FROM pipeline_agent_traces
                WHERE created_at > $1
                    AND tokens_in = 0 AND tokens_out = 0
                GROUP BY agent_type
                HAVING COUNT(*) >= 5
                ORDER BY run_count DESC"#,
                &[&since],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query_zero_token_agents", &e))?;
        Ok(rows
            .iter()
            .map(|r| (r.get::<_, String>(0), r.get::<_, i64>(1)))
            .collect())
    }

    /// Query agents that primarily use CLI sessions (expensive) vs API.
    ///
    /// Joins `pipeline_agent_traces` with `iteration_logs` to detect high-cost
    /// CLI provider usage. Returns `(agent_type, cli_runs, total_runs, avg_cli_cost, avg_api_cost)`.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn query_cli_heavy_agents(
        &self,
        since: &str,
    ) -> Result<Vec<(String, i64, i64, f64, f64)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        // Check if iteration_logs table exists (graceful if not yet migrated)
        let exists: bool = conn
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM information_schema.tables WHERE table_name = 'iteration_logs')",
                &[],
            )
            .await
            .map(|r| r.get::<_, bool>(0))
            .unwrap_or(false);

        if !exists {
            return Ok(Vec::new());
        }

        let rows = conn
            .query(
                r#"SELECT
                    pat.agent_type,
                    SUM(CASE WHEN il.provider_used LIKE '%cli%' THEN 1 ELSE 0 END)::bigint AS cli_runs,
                    COUNT(*)::bigint AS total_runs,
                    COALESCE(AVG(CASE WHEN il.provider_used LIKE '%cli%' THEN pat.cost_usd END), 0)::double precision AS avg_cli_cost,
                    COALESCE(AVG(CASE WHEN il.provider_used NOT LIKE '%cli%' THEN pat.cost_usd END), 0)::double precision AS avg_api_cost
                FROM pipeline_agent_traces pat
                LEFT JOIN iteration_logs il ON il.task_run_id = pat.task_run_id
                WHERE pat.created_at > $1
                    AND (pat.tokens_in > 0 OR pat.tokens_out > 0)
                GROUP BY pat.agent_type
                HAVING COUNT(*) >= 5"#,
                &[&since],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query_cli_heavy_agents", &e))?;

        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<_, String>(0),
                    r.get::<_, i64>(1),
                    r.get::<_, i64>(2),
                    r.get::<_, f64>(3),
                    r.get::<_, f64>(4),
                )
            })
            .collect())
    }

    /// Compare cost over recent vs previous 15-day window.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn compute_cost_trend(&self, mid: &str, start: &str) -> Result<(f64, f64), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let recent_row = conn
            .query_one(
                "SELECT COALESCE(SUM(cost_usd), 0)::double precision FROM pipeline_agent_traces WHERE created_at > $1",
                &[&mid],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG compute_cost_trend recent", &e))?;
        let recent_cost: f64 = recent_row.get(0);

        let previous_row = conn
            .query_one(
                "SELECT COALESCE(SUM(cost_usd), 0)::double precision FROM pipeline_agent_traces WHERE created_at > $1 AND created_at <= $2",
                &[&start, &mid],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG compute_cost_trend previous", &e))?;
        let previous_cost: f64 = previous_row.get(0);
        Ok((recent_cost, previous_cost))
    }

    // ========================================================================
    // Comparison bridge query — see BRIDGE_COMPARISON_SELECT below
    // ========================================================================

    /// Load a comparison run by ID, for the meta-optimizer bridge.
    ///
    /// Every column this touches is alias-qualified — `c.` for
    /// `comparison_runs`, `w.` for `unified_workflows` — and
    /// [`tests::bridge_query_names_only_real_columns`] scans
    /// [`BRIDGE_COMPARISON_SELECT`] for those prefixes and checks each
    /// identifier against the vendored `schema.pg.sql.generated`. That test is
    /// the gate this query never had: it is an inline string, so Clorinde's
    /// validation of `queries/**` cannot see it, which is how it referenced
    /// three columns the table never carried until 2026-09-05.
    pub async fn get_comparison_run_for_bridge(
        &self,
        comparison_id: &str,
    ) -> Result<Option<(String, Option<String>, String, String, String)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_opt(BRIDGE_COMPARISON_SELECT, &[&comparison_id])
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_comparison_run_for_bridge", &e))?;
        let Some(r) = row else {
            return Ok(None);
        };
        let get = |idx: usize| -> Result<String, String> {
            r.try_get::<_, String>(idx)
                .map_err(|e| format!("PG get_comparison_run_for_bridge column {}: {}", idx, e))
        };
        Ok(Some((
            get(0)?,
            r.try_get::<_, Option<String>>(1)
                .map_err(|e| format!("PG get_comparison_run_for_bridge column 1: {}", e))?,
            get(2)?,
            get(3)?,
            get(4)?,
        )))
    }

    // ========================================================================
    // Parser — auto-apply queries
    // ========================================================================

    /// Auto-reject finding recommendations.
    pub async fn reject_finding_recommendations(
        &self,
        optimizer_run_id: Option<&str>,
    ) -> Result<i64, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let affected = conn
            .execute(
                r#"UPDATE meta_optimizer_recommendations
                   SET status = 'rejected',
                       outcome_after_apply = 'Auto-rejected: findings are diagnostic observations, not actionable changes'
                   WHERE status = 'pending'
                     AND recommendation_type = 'finding'
                     AND ($1::text IS NULL OR optimizer_run_id = $1)"#,
                &[&optimizer_run_id as &(dyn tokio_postgres::types::ToSql + Sync)],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG reject_finding_recommendations", &e))?;
        Ok(affected as i64)
    }

    /// Query pending recommendations by type and min confidence.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn query_pending_recommendations_by_type(
        &self,
        recommendation_types: &[&str],
        min_confidence: f64,
        optimizer_run_id: Option<&str>,
    ) -> Result<Vec<(String, f64)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let types_str: Vec<String> = recommendation_types.iter().map(|s| s.to_string()).collect();
        // Build IN clause dynamically
        let placeholders: Vec<String> = (0..types_str.len())
            .map(|i| format!("${}", i + 3))
            .collect();
        let in_clause = placeholders.join(", ");
        let sql = format!(
            r#"SELECT id, confidence FROM meta_optimizer_recommendations
               WHERE status = 'pending'
                 AND recommendation_type IN ({})
                 AND confidence >= $1
                 AND ($2::text IS NULL OR optimizer_run_id = $2)
               ORDER BY confidence DESC"#,
            in_clause
        );

        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        params.push(Box::new(min_confidence));
        params.push(Box::new(
            optimizer_run_id.map(|s| s.to_string()) as Option<String>
        ));
        for t in &types_str {
            params.push(Box::new(t.clone()));
        }
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = conn.query(&sql, &param_refs).await.map_err(|e| {
            crate::database::pg::pg_err("PG query_pending_recommendations_by_type", &e)
        })?;
        Ok(rows
            .iter()
            .map(|r| (r.get::<_, String>(0), r.get::<_, f64>(1)))
            .collect())
    }

    /// Count rejected recommendations with a given title.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn count_rejected_by_title(&self, title: &str) -> Result<i64, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_one(
                "SELECT COUNT(*)::bigint FROM meta_optimizer_recommendations WHERE title = $1 AND status = 'rejected'",
                &[&title],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG count_rejected_by_title", &e))?;
        Ok(row.get(0))
    }

    // ========================================================================
    // Golden dataset — build from history (pipeline_agent_traces)
    // ========================================================================

    /// Query recent successful pipeline traces for golden dataset building.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn query_golden_entries_from_traces(
        &self,
        agent_type: &str,
        since: &str,
        limit: i64,
    ) -> Result<Vec<(String, String, i64, bool)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT pat.task_run_id, tr.name, pat.duration_ms, pat.success
                   FROM pipeline_agent_traces pat
                   JOIN task_runs tr ON pat.task_run_id = tr.id
                   WHERE pat.agent_type = $1
                     AND pat.success = true
                     AND pat.created_at > $2
                   ORDER BY pat.created_at DESC
                   LIMIT $3"#,
                &[&agent_type, &since, &limit],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query_golden_entries_from_traces", &e))?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<_, String>(0),
                    r.get::<_, String>(1),
                    r.get::<_, i64>(2),
                    r.get::<_, bool>(3),
                )
            })
            .collect())
    }

    /// List golden datasets for a specific agent type (for robustness regression cases).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn query_golden_datasets_by_agent(
        &self,
        agent_type: &str,
    ) -> Result<Vec<(String, String, String, String, String, String)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT id, agent_type, name, entries_json, created_at, updated_at
                   FROM golden_datasets WHERE agent_type = $1 ORDER BY updated_at DESC"#,
                &[&agent_type],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG query_golden_datasets_by_agent", &e))?;
        Ok(rows
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5)))
            .collect())
    }

    // ========================================================================
    // Trigger — optimizer run count
    // ========================================================================

    /// Count optimizer runs for a given type (for style rotation).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn count_optimizer_runs_by_type(&self, optimizer_type: &str) -> Result<i64, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_one(
                "SELECT COUNT(*)::bigint FROM meta_optimizer_runs WHERE optimizer_type = $1",
                &[&optimizer_type],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG count_optimizer_runs_by_type", &e))?;
        Ok(row.get(0))
    }

    // ========================================================================
    // Recommendations — agentic score evaluation
    // ========================================================================

    /// Get pre/post agentic scores for a recommendation.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_agentic_score_evaluation(
        &self,
        applied_at: &str,
    ) -> Result<Option<(f64, f64, i64)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        // Count post-apply runs
        let post_count_row = conn
            .query_one(
                r#"SELECT COUNT(*)::bigint FROM learning_outcomes
                   WHERE created_at > $1 AND composite_agentic_score IS NOT NULL
                     AND (iterations IS NULL OR iterations > 0)"#,
                &[&applied_at],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG agentic score post count", &e))?;
        let post_count: i64 = post_count_row.get(0);

        if post_count < 5 {
            return Ok(None);
        }

        // Pre-apply average
        let pre_row = conn
            .query_one(
                r#"SELECT AVG(composite_agentic_score)::double precision FROM learning_outcomes
                   WHERE created_at <= $1 AND composite_agentic_score IS NOT NULL
                     AND (iterations IS NULL OR iterations > 0)"#,
                &[&applied_at],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG agentic score pre avg", &e))?;
        let pre_avg: Option<f64> = pre_row.get(0);

        // Post-apply average
        let post_row = conn
            .query_one(
                r#"SELECT AVG(composite_agentic_score)::double precision FROM learning_outcomes
                   WHERE created_at > $1 AND composite_agentic_score IS NOT NULL
                     AND (iterations IS NULL OR iterations > 0)"#,
                &[&applied_at],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG agentic score post avg", &e))?;
        let post_avg: Option<f64> = post_row.get(0);

        match (pre_avg, post_avg) {
            (Some(pre), Some(post)) if pre > 0.0 => Ok(Some((pre, post, post_count))),
            _ => Ok(None),
        }
    }

    /// Update recommendation outcome with agentic score evaluation.
    pub async fn update_recommendation_outcome_json(
        &self,
        recommendation_id: &str,
        outcome_json: &str,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        conn.execute(
            "UPDATE meta_optimizer_recommendations SET outcome_after_apply = $1 WHERE id = $2",
            &[&outcome_json, &recommendation_id],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG update_recommendation_outcome_json", &e))?;
        Ok(())
    }

    /// Update recommendation status with applied_at timestamp.
    pub async fn apply_recommendation_with_timestamp(
        &self,
        recommendation_id: &str,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE meta_optimizer_recommendations SET status = 'applied', applied_at = $1 WHERE id = $2 AND status IN ('pending', 'canary')",
            &[&now, &recommendation_id],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG apply_recommendation_with_timestamp", &e))?;
        Ok(())
    }

    // ========================================================================
    // Snapshot capture (PG-primary)
    // ========================================================================

    /// Capture a performance snapshot from learning_outcomes + phase_token_usage (PG-primary).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn pg_capture_snapshot(
        &self,
        snapshot_type: &str,
        recommendation_id: Option<&str>,
        lookback_days: i64,
        category_filter: &str,
    ) -> Result<MetaOptimizerSnapshot, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let id = format!("mos-{}", uuid::Uuid::new_v4());
        let now = chrono::Utc::now();
        let period_end = now.to_rfc3339();
        let period_start = (now - chrono::Duration::days(lookback_days)).to_rfc3339();

        // Aggregate metrics from learning_outcomes
        let agg_sql = format!(
            // COALESCE on every SUM — unguarded query_one with no rows would
            // otherwise panic on r.get::<_, i64> reads at lines 2542–2544.
            r#"SELECT
                   COUNT(*),
                   COALESCE(SUM(CASE WHEN lo.status = 'success' THEN 1 ELSE 0 END), 0)::BIGINT,
                   COALESCE(SUM(CASE WHEN lo.status = 'failure' THEN 1 ELSE 0 END), 0)::BIGINT,
                   COALESCE(SUM(CASE WHEN lo.status = 'partial' THEN 1 ELSE 0 END), 0)::BIGINT,
                   COALESCE(AVG(lo.duration_secs), 0.0),
                   COALESCE(AVG(lo.iterations::double precision), 0.0)
               FROM learning_outcomes lo
               JOIN task_runs tr ON lo.task_id = tr.id
               WHERE lo.created_at > $1::text::timestamptz
                 AND (lo.iterations IS NULL OR lo.iterations > 0){}"#,
            category_filter
        );
        let agg_row = conn
            .query_one(&agg_sql, &[&period_start])
            .await
            .map_err(|e| crate::database::pg::pg_err("PG capture_snapshot agg", &e))?;
        let total_runs: i64 = agg_row.get(0);
        let successful_runs: i64 = agg_row.get(1);
        let failed_runs: i64 = agg_row.get(2);
        let partial_runs: i64 = agg_row.get(3);
        let avg_duration: f64 = agg_row.get(4);
        let avg_iterations: f64 = agg_row.get(5);

        let success_rate = if total_runs > 0 {
            successful_runs as f64 / total_runs as f64
        } else {
            0.0
        };

        // Average cost per run
        let cost_sql = format!(
            // A run with no priced row sums to NULL, which `AVG` leaves out:
            // it counts as unknown, not as free. NULL overall when no run has a
            // known cost. `SUM` over bigint is numeric and stays so through
            // `AVG`, which `f64` refuses, hence the cast. The runs are made
            // distinct before the join: a run may have several outcomes, and
            // each would count its usage again.
            r#"SELECT (AVG(run_microusd) / 10000.0)::double precision FROM (
                   SELECT SUM({ROW_COST_MICROUSD_SQL}) as run_microusd
                   FROM (
                       SELECT DISTINCT lo.task_id
                       FROM learning_outcomes lo
                       JOIN task_runs tr ON lo.task_id = tr.id
                       WHERE lo.created_at > $1::text::timestamptz{}
                   ) runs
                   JOIN phase_token_usage ptu ON ptu.task_run_id = runs.task_id
                   GROUP BY runs.task_id
               ) sub"#,
            category_filter
        );
        let cost_row = conn
            .query_one(&cost_sql, &[&period_start])
            .await
            .map_err(|e| crate::database::pg::pg_err("PG capture_snapshot cost", &e))?;
        let avg_cost_cents: Option<f64> = cost_row
            .try_get(0)
            .map_err(|e| crate::database::pg::pg_err("PG capture_snapshot decode cost", &e))?;

        // Spec compliance average
        let sc_row = conn
            .query_one(
                "SELECT AVG(overall_score) FROM spec_compliance_results WHERE created_at > $1::text::timestamptz",
                &[&period_start],
            )
            .await
            .ok();
        let avg_spec_compliance: Option<f64> = sc_row.and_then(|r| r.get(0));

        // Composite agentic score average
        let cas_row = conn.query_one(
            "SELECT AVG(composite_agentic_score) FROM learning_outcomes WHERE created_at > $1::text::timestamptz AND composite_agentic_score IS NOT NULL",
            &[&period_start],
        ).await.ok();
        let avg_composite_agentic_score: Option<f64> = cas_row.and_then(|r| r.get(0));

        let metrics = crate::meta_optimizer::snapshots::SnapshotMetrics {
            success_rate,
            avg_duration_secs: avg_duration,
            avg_iterations,
            avg_cost_cents,
            total_runs,
            successful_runs,
            failed_runs,
            partial_runs,
            avg_spec_compliance,
            avg_composite_agentic_score,
        };
        let metrics_json = serde_json::to_string(&metrics)
            .map_err(|e| format!("Failed to serialize metrics: {}", e))?;

        // Per-architecture breakdown
        let breakdown_sql = format!(
            // `bigint * 100.0` is numeric (the literal is a numeric constant),
            // and `numeric / bigint` stays numeric — so `sr` needed the cast
            // even though both its inputs are integral. `avg_dur` and
            // `avg_iter` are already float8 (`duration_secs` is `double
            // precision`; `iterations` is pre-cast), so they are left alone.
            r#"SELECT lo.workflow_architecture, COUNT(*) as cnt,
                      (SUM(CASE WHEN lo.status = 'success' THEN 1 ELSE 0 END) * 100.0 / COUNT(*))::double precision as sr,
                      AVG(lo.duration_secs) as avg_dur,
                      AVG(lo.iterations::double precision) as avg_iter
               FROM learning_outcomes lo
               JOIN task_runs tr ON lo.task_id = tr.id
               WHERE lo.created_at > $1::text::timestamptz AND lo.workflow_architecture IS NOT NULL
                 AND (lo.iterations IS NULL OR lo.iterations > 0){}
               GROUP BY lo.workflow_architecture"#,
            category_filter
        );
        let breakdown_rows = conn
            .query(&breakdown_sql, &[&period_start])
            .await
            .map_err(|e| crate::database::pg::pg_err("PG capture_snapshot breakdown", &e))?;
        let breakdown_json: Option<String> = if breakdown_rows.is_empty() {
            None
        } else {
            let entries: Vec<serde_json::Value> = breakdown_rows
                .iter()
                .map(|row| {
                    serde_json::json!({
                        "architecture": row.get::<_, String>(0),
                        "count": row.get::<_, i64>(1),
                        "success_rate": row.get::<_, f64>(2),
                        "avg_duration_secs": row.get::<_, Option<f64>>(3),
                        "avg_iterations": row.get::<_, Option<f64>>(4),
                    })
                })
                .collect();
            Some(
                serde_json::to_string(&entries)
                    .map_err(|e| format!("Failed to serialize breakdown: {}", e))?,
            )
        };

        // Insert snapshot row
        conn.execute(
            r#"INSERT INTO meta_optimizer_snapshots
               (id, snapshot_type, period_start, period_end, metrics_json, breakdown_json,
                recommendation_id, runs_included, created_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9::text::timestamptz)"#,
            &[
                &id as &(dyn tokio_postgres::types::ToSql + Sync),
                &snapshot_type,
                &period_start,
                &period_end,
                &metrics_json,
                &breakdown_json as &(dyn tokio_postgres::types::ToSql + Sync),
                &recommendation_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &total_runs,
                &period_end,
            ],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG capture_snapshot insert", &e))?;

        info!(
            "PG: Captured {} snapshot {} ({} runs, success_rate={:.1}%)",
            snapshot_type,
            id,
            total_runs,
            success_rate * 100.0
        );

        Ok(MetaOptimizerSnapshot {
            id,
            snapshot_type: snapshot_type.to_string(),
            period_start,
            period_end: period_end.clone(),
            metrics_json,
            breakdown_json,
            recommendation_id: recommendation_id.map(|s| s.to_string()),
            runs_included: total_runs,
            created_at: period_end,
        })
    }

    /// Get recommendation target_agent and applied_at for outcome evaluation.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_recommendation_outcome_info(
        &self,
        recommendation_id: &str,
    ) -> Result<(Option<String>, Option<String>), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn.query_one(
            "SELECT target_agent, applied_at::TEXT FROM meta_optimizer_recommendations WHERE id = $1",
            &[&recommendation_id],
        ).await.map_err(|e| crate::database::pg::pg_err("Recommendation not found", &e))?;
        Ok((row.get(0), row.get(1)))
    }

    /// Get a post_apply snapshot for a recommendation.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_post_apply_snapshot(
        &self,
        recommendation_id: &str,
    ) -> Result<Option<MetaOptimizerSnapshot>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_opt(
                r#"SELECT id, snapshot_type, period_start, period_end, metrics_json,
                      breakdown_json, recommendation_id, runs_included, created_at::TEXT
               FROM meta_optimizer_snapshots
               WHERE recommendation_id = $1 AND snapshot_type = 'post_apply'
               ORDER BY created_at DESC LIMIT 1"#,
                &[&recommendation_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_post_apply_snapshot", &e))?;
        Ok(row.map(|r| MetaOptimizerSnapshot {
            id: r.get(0),
            snapshot_type: r.get(1),
            period_start: r.get(2),
            period_end: r.get(3),
            metrics_json: r.get(4),
            breakdown_json: r.get(5),
            recommendation_id: r.get(6),
            runs_included: r.get(7),
            created_at: r.get(8),
        }))
    }

    /// Get agent trace aggregates for a time period (PG equivalent of pipeline_traces::get_agent_aggregates_for_period).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_agent_aggregates_for_period(
        &self,
        agent_type: &str,
        start: &str,
        end: &str,
    ) -> Result<Option<crate::database::pipeline_traces::AgentTraceAggregate>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_one(
                // `pipeline_agent_traces.duration_ms` is `bigint`, so
                // `AVG(duration_ms)` is numeric and `AgentTraceAggregate`'s
                // `f64` cannot take it. `cost_usd` is already `double
                // precision` and `tokens_in`/`tokens_out` are pre-cast, so
                // those three are left as they are.
                //
                // `downstream_success` is `boolean`; `boolean = 1` has no
                // operator in Postgres, so this statement failed to parse and
                // the whole function returned an Err on every call — which is
                // what kept the numeric defect above invisible. A NULL
                // `downstream_success` falls through `NOT NULL` to `ELSE 0`,
                // matching what `= 0` was reaching for.
                r#"SELECT
                agent_type,
                COUNT(*) as run_count,
                AVG(duration_ms)::double precision as avg_duration_ms,
                AVG(cost_usd) as avg_cost_usd,
                SUM(CASE WHEN downstream_success THEN 1 ELSE 0 END) as success_count,
                SUM(CASE WHEN NOT downstream_success THEN 1 ELSE 0 END) as failure_count,
                AVG(tokens_in::double precision) as avg_tokens_in,
                AVG(tokens_out::double precision) as avg_tokens_out
            FROM pipeline_agent_traces
            WHERE agent_type = $1 AND created_at >= $2 AND created_at <= $3"#,
                &[&agent_type, &start, &end],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_agent_aggregates_for_period", &e))?;
        let run_count: i64 = row.get(1);
        if run_count == 0 {
            return Ok(None);
        }
        Ok(Some(
            crate::database::pipeline_traces::AgentTraceAggregate {
                agent_type: row.get(0),
                run_count,
                avg_duration_ms: row.get(2),
                avg_cost_usd: row.get(3),
                success_count: row.get(4),
                failure_count: row.get(5),
                avg_tokens_in: row.get(6),
                avg_tokens_out: row.get(7),
            },
        ))
    }

    /// Record prompt evolution with full parameters (including baseline_prompt_hash and consecutive_rejections).
    pub async fn record_prompt_evolution_full(
        &self,
        id: &str,
        agent_type: &str,
        parent_variant_id: Option<&str>,
        variant_id: &str,
        recommendation_id: Option<&str>,
        critique: Option<&str>,
        changes_summary: Option<&str>,
        score_before: Option<f64>,
        baseline_prompt_hash: Option<&str>,
        consecutive_rejections: i32,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            r#"INSERT INTO prompt_evolution
               (id, agent_type, parent_variant_id, variant_id, recommendation_id,
                critique, changes_summary, canary_verdict, score_before, score_after,
                baseline_prompt_hash, consecutive_rejections, created_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, $8, NULL, $9, $10, $11)
               ON CONFLICT (id) DO NOTHING"#,
            &[
                &id as &(dyn tokio_postgres::types::ToSql + Sync),
                &agent_type,
                &parent_variant_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &variant_id,
                &recommendation_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &critique as &(dyn tokio_postgres::types::ToSql + Sync),
                &changes_summary as &(dyn tokio_postgres::types::ToSql + Sync),
                &score_before as &(dyn tokio_postgres::types::ToSql + Sync),
                &baseline_prompt_hash as &(dyn tokio_postgres::types::ToSql + Sync),
                &consecutive_rejections,
                &now,
            ],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG record_prompt_evolution_full", &e))?;
        info!(
            "PG: Recorded prompt evolution {} for agent {} (consecutive_rejections={})",
            id, agent_type, consecutive_rejections
        );
        Ok(())
    }

    /// Look up recommendation_id for a variant (used by update_verdict_by_variant dual-write).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_recommendation_id_for_variant(
        &self,
        variant_id: &str,
        verdict: &str,
    ) -> Result<Option<String>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn.query_opt(
            "SELECT recommendation_id FROM prompt_evolution WHERE variant_id = $1 AND canary_verdict = $2 ORDER BY created_at DESC LIMIT 1",
            &[&variant_id, &verdict],
        ).await.map_err(|e| crate::database::pg::pg_err("PG get_recommendation_id_for_variant", &e))?;
        Ok(row.and_then(|r| r.get(0)))
    }

    // ========================================================================
    // Trigger — should_launch_optimizer (PG-primary)
    // ========================================================================

    /// Check whether a specific optimizer should be launched (PG version).
    ///
    /// Guards:
    /// 1. No optimizer of this type already running
    /// 2. Meta-optimizer enabled in settings
    /// 3. Threshold met: completed runs since last optimizer run >= N
    /// 4. Source run is not meta_optimizer/fixer/reflection/follow_up
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn should_launch_optimizer(
        &self,
        optimizer_type: &str,
        source_task_run_id: &str,
    ) -> Result<bool, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        // Guard 0: Check if any meta-optimizer is already running
        let row = conn.query_one(
            "SELECT COUNT(*) > 0 FROM task_runs WHERE status = 'running' AND is_meta_optimizer = true AND workflow_type = 'unified'",
            &[],
        ).await.map_err(|e| crate::database::pg::pg_err("PG should_launch", &e))?;
        let has_running: bool = row.get(0);
        if has_running {
            return Ok(false);
        }

        // Guard 1: Source must not be a meta-optimizer, fixer, reflection, or follow-up run
        let row = conn
            .query_opt(
                r#"SELECT (COALESCE(is_meta_optimizer, false)
                    OR COALESCE(is_fixer, false)
                    OR COALESCE(is_reflection, false)
                    OR COALESCE(is_follow_up, false))
               FROM task_runs WHERE id = $1"#,
                &[&source_task_run_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG should_launch", &e))?;
        let is_excluded: bool = row.map(|r| r.get(0)).unwrap_or(true);
        if is_excluded {
            return Ok(false);
        }

        // Guard 2: Meta-optimizer must be enabled in settings
        let dev_mode_row = conn
            .query_opt("SELECT value FROM settings WHERE key = 'dev_mode'", &[])
            .await
            .map_err(|e| crate::database::pg::pg_err("PG should_launch", &e))?;

        let (enabled, threshold) = match dev_mode_row {
            Some(r) => {
                let val: String = r.get(0);
                let parsed = serde_json::from_str::<serde_json::Value>(&val).ok();
                let en = parsed
                    .as_ref()
                    .and_then(|v| v.get("meta_optimizer_enabled"))
                    .and_then(|v| {
                        v.as_bool()
                            .or_else(|| v.as_str().map(|s| s == "true" || s == "1"))
                    })
                    .unwrap_or(true);
                let th = parsed
                    .as_ref()
                    .and_then(|v| v.get("meta_optimizer_threshold"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(2);
                (en, th)
            }
            None => (true, 2i64),
        };
        if !enabled {
            return Ok(false);
        }

        // Guard 3: Threshold check
        let last_run_row = conn.query_opt(
            "SELECT MAX(created_at)::TEXT FROM meta_optimizer_runs WHERE optimizer_type = $1 AND status = 'complete'",
            &[&optimizer_type],
        ).await.map_err(|e| crate::database::pg::pg_err("PG should_launch", &e))?;
        let last_optimizer_run_at: Option<String> = last_run_row.and_then(|r| r.get(0));

        let completed_since: i64 = if let Some(ref since) = last_optimizer_run_at {
            let row = conn
                .query_one(
                    r#"SELECT COUNT(*) FROM task_runs
                   WHERE status IN ('complete', 'failed')
                     AND COALESCE(is_meta_optimizer, false) = false
                     AND COALESCE(is_fixer, false) = false
                     AND COALESCE(is_reflection, false) = false
                     AND COALESCE(is_follow_up, false) = false
                     AND workflow_type = 'unified'
                     AND created_at > $1"#,
                    &[since],
                )
                .await
                .map_err(|e| crate::database::pg::pg_err("PG should_launch", &e))?;
            row.get(0)
        } else {
            let row = conn
                .query_one(
                    r#"SELECT COUNT(*) FROM task_runs
                   WHERE status IN ('complete', 'failed')
                     AND COALESCE(is_meta_optimizer, false) = false
                     AND COALESCE(is_fixer, false) = false
                     AND COALESCE(is_reflection, false) = false
                     AND COALESCE(is_follow_up, false) = false
                     AND workflow_type = 'unified'"#,
                    &[],
                )
                .await
                .map_err(|e| crate::database::pg::pg_err("PG should_launch", &e))?;
            row.get(0)
        };

        Ok(completed_since >= threshold)
    }

    // ========================================================================
    // Golden dataset — build from history (PG-primary)
    // ========================================================================

    /// Query golden entries from pipeline_agent_traces + task_runs.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn build_golden_entries_from_history(
        &self,
        agent_type: &str,
        max_entries: i64,
    ) -> Result<Vec<(String, String, i64, bool)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let period_start = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();

        let rows = conn
            .query(
                r#"SELECT pat.task_run_id, tr.task_name, pat.duration_ms, pat.downstream_success
               FROM pipeline_agent_traces pat
               JOIN task_runs tr ON pat.task_run_id = tr.id
               WHERE pat.agent_type = $1
                 AND pat.downstream_success = true
                 AND pat.created_at > $2
               ORDER BY pat.created_at DESC
               LIMIT $3"#,
                &[&agent_type, &period_start, &max_entries],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG build_golden_entries", &e))?;

        Ok(rows
            .iter()
            .map(|r| {
                let task_run_id: String = r.get(0);
                let task_name: String = r.get(1);
                let duration_ms: i64 = r.get(2);
                let success: bool = r.get::<_, Option<bool>>(3).unwrap_or(false);
                (task_run_id, task_name, duration_ms, success)
            })
            .collect())
    }

    // ========================================================================
    // Prompt extraction — PG-primary queries
    // ========================================================================

    /// Extract prompt samples from recent runs (PG version).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn extract_prompt_samples(&self, limit: i64) -> Result<Vec<PromptSampleRow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let rows = conn
            .query(
                &format!(
                    r#"SELECT
                   ptu.task_run_id,
                   ptu.phase,
                   COALESCE(tr.workflow_name, ptu.phase) AS agent_type,
                   COALESCE(lo.composite_agentic_score, 0.0) AS outcome_score,
                   COALESCE(lo.status, tr.status) AS outcome_status,
                   COALESCE(ptu.iteration, 0)::bigint AS iteration,
                   ({ROW_COST_MICROUSD_SQL})::float8 / 1000000.0 AS cost_usd
               FROM phase_token_usage ptu
               INNER JOIN task_runs tr ON tr.id = ptu.task_run_id
               {LATEST_OUTCOME_JOIN}
               WHERE tr.status IN ('complete', 'failed')
                 AND COALESCE(tr.is_meta_optimizer, false) = false
                 AND COALESCE(tr.is_fixer, false) = false
                 AND COALESCE(tr.is_reflection, false) = false
                 AND COALESCE(tr.is_follow_up, false) = false
                 AND ptu.phase IN ('generation', 'verification', 'agentic')
               ORDER BY outcome_score ASC
               LIMIT $1"#
                ),
                &[&limit],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG extract_prompt_samples", &e))?;

        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<_, String>(0),
                    r.get::<_, String>(1),
                    r.get::<_, String>(2),
                    r.get::<_, f64>(3),
                    r.get::<_, String>(4),
                    r.get::<_, i64>(5),
                    r.get::<_, Option<f64>>(6),
                )
            })
            .collect())
    }

    /// Collect failure and success evidence samples for a specific prompt group (PG version).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn collect_evidence_samples(
        &self,
        phase: &str,
        agent_type: &str,
        max_failures: i64,
        max_successes: i64,
    ) -> Result<(Vec<PromptSampleRow>, Vec<PromptSampleRow>), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        let agent_filter = if agent_type.is_empty() {
            String::new()
        } else {
            " AND COALESCE(tr.workflow_name, ptu.phase) = $3".to_string()
        };

        // Failures (score < 0.5)
        let fail_sql = format!(
            r#"SELECT
                   ptu.task_run_id,
                   ptu.phase,
                   COALESCE(tr.workflow_name, ptu.phase),
                   COALESCE(lo.composite_agentic_score, 0.0),
                   COALESCE(lo.status, tr.status),
                   COALESCE(ptu.iteration, 0)::bigint,
                   ({ROW_COST_MICROUSD_SQL})::float8 / 1000000.0
               FROM phase_token_usage ptu
               INNER JOIN task_runs tr ON tr.id = ptu.task_run_id
               {LATEST_OUTCOME_JOIN}
               WHERE ptu.phase = $1
                 AND tr.status IN ('complete', 'failed')
                 AND COALESCE(tr.is_meta_optimizer, false) = false
                 AND COALESCE(tr.is_fixer, false) = false
                 AND COALESCE(lo.composite_agentic_score, 0.0) < 0.5
                 {}
               ORDER BY lo.created_at DESC
               LIMIT $2"#,
            agent_filter
        );

        let failures: Vec<PromptSampleRow> = if agent_type.is_empty() {
            let rows = conn
                .query(&fail_sql, &[&phase, &max_failures])
                .await
                .map_err(|e| crate::database::pg::pg_err("PG failures query", &e))?;
            rows.iter()
                .map(|r| {
                    (
                        r.get(0),
                        r.get(1),
                        r.get(2),
                        r.get(3),
                        r.get(4),
                        r.get(5),
                        r.get(6),
                    )
                })
                .collect()
        } else {
            let rows = conn
                .query(&fail_sql, &[&phase, &max_failures, &agent_type])
                .await
                .map_err(|e| crate::database::pg::pg_err("PG failures query", &e))?;
            rows.iter()
                .map(|r| {
                    (
                        r.get(0),
                        r.get(1),
                        r.get(2),
                        r.get(3),
                        r.get(4),
                        r.get(5),
                        r.get(6),
                    )
                })
                .collect()
        };

        // Successes (score > 0.8)
        let success_sql = format!(
            r#"SELECT
                   ptu.task_run_id,
                   ptu.phase,
                   COALESCE(tr.workflow_name, ptu.phase),
                   COALESCE(lo.composite_agentic_score, 0.0),
                   COALESCE(lo.status, tr.status),
                   COALESCE(ptu.iteration, 0)::bigint,
                   ({ROW_COST_MICROUSD_SQL})::float8 / 1000000.0
               FROM phase_token_usage ptu
               INNER JOIN task_runs tr ON tr.id = ptu.task_run_id
               {LATEST_OUTCOME_JOIN}
               WHERE ptu.phase = $1
                 AND tr.status IN ('complete', 'failed')
                 AND COALESCE(tr.is_meta_optimizer, false) = false
                 AND COALESCE(tr.is_fixer, false) = false
                 AND COALESCE(lo.composite_agentic_score, 0.0) > 0.8
                 {}
               ORDER BY lo.created_at DESC
               LIMIT $2"#,
            agent_filter
        );

        let successes: Vec<PromptSampleRow> = if agent_type.is_empty() {
            let rows = conn
                .query(&success_sql, &[&phase, &max_successes])
                .await
                .map_err(|e| crate::database::pg::pg_err("PG successes query", &e))?;
            rows.iter()
                .map(|r| {
                    (
                        r.get(0),
                        r.get(1),
                        r.get(2),
                        r.get(3),
                        r.get(4),
                        r.get(5),
                        r.get(6),
                    )
                })
                .collect()
        } else {
            let rows = conn
                .query(&success_sql, &[&phase, &max_successes, &agent_type])
                .await
                .map_err(|e| crate::database::pg::pg_err("PG successes query", &e))?;
            rows.iter()
                .map(|r| {
                    (
                        r.get(0),
                        r.get(1),
                        r.get(2),
                        r.get(3),
                        r.get(4),
                        r.get(5),
                        r.get(6),
                    )
                })
                .collect()
        };

        Ok((failures, successes))
    }

    // ========================================================================
    // Comparison bridge — most recent active workflow
    // ========================================================================

    /// Get the most recently updated workflow ID.
    ///
    /// `unified_workflows` has no soft-delete column (no `is_deleted` /
    /// `deleted_at` — see `workflows.rs`'s `search_unified_workflows_for_examples`
    /// and `dag_sync.rs`'s `export_workflow_as_yaml` for the same phantom-column
    /// bug on this table), so there is nothing to filter by "active" here.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_most_recent_workflow_id(&self) -> Result<Option<String>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_opt(
                "SELECT id FROM unified_workflows ORDER BY updated_at DESC LIMIT 1",
                &[],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_most_recent_workflow_id", &e))?;
        Ok(row.map(|r| r.get::<_, uuid::Uuid>(0).to_string()))
    }

    // ========================================================================
    // Failure analysis — PG-primary complex analytics
    // ========================================================================

    /// Get comprehensive failure analysis over a time period (PG version).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_failure_analysis(
        &self,
        since: &str,
        category: &crate::meta_optimizer::types::WorkflowCategory,
    ) -> Result<crate::meta_optimizer::failure_analysis::FailureAnalysis, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let filter = category.pg_sql_filter("tr");
        let task_runs_filter = category.pg_sql_filter("task_runs");

        // Run totals
        let total_runs: i64 = conn
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM task_runs WHERE created_at > $1{}",
                    task_runs_filter.replace("task_runs.", "")
                ),
                &[&since],
            )
            .await
            .map(|r| r.get(0))
            .unwrap_or(0);

        let failed_runs: i64 = conn.query_one(
            &format!("SELECT COUNT(*) FROM task_runs WHERE status IN ('failed', 'stopped') AND created_at > $1{}", task_runs_filter.replace("task_runs.", "")),
            &[&since],
        ).await.map(|r| r.get(0)).unwrap_or(0);

        let failure_rate = if total_runs > 0 {
            100.0 * failed_runs as f64 / total_runs as f64
        } else {
            0.0
        };

        // Abort reasons from learning_outcomes
        let mut abort_reasons: Vec<crate::meta_optimizer::failure_analysis::AbortReason> =
            Vec::new();
        if let Ok(rows) = conn
            .query(
                &format!(
                    r#"SELECT
                     CASE
                         WHEN lo.status = 'partial' THEN 'stopped_by_user'
                         WHEN lo.error_type IS NOT NULL THEN lo.error_type
                         ELSE 'unknown_failure'
                     END as reason,
                     COUNT(*) as count
                 FROM learning_outcomes lo
                 JOIN task_runs tr ON lo.task_id = tr.id
                 WHERE lo.status != 'success' AND lo.created_at > $1{}
                 GROUP BY reason
                 ORDER BY count DESC"#,
                    filter
                ),
                &[&since],
            )
            .await
        {
            for r in &rows {
                abort_reasons.push(crate::meta_optimizer::failure_analysis::AbortReason {
                    reason: r.get(0),
                    count: r.get(1),
                    percentage: 0.0,
                });
            }
        }

        // Abort reasons from task_runs
        if let Ok(rows) = conn.query(
            &format!(
                r#"SELECT
                     CASE
                         WHEN error_message LIKE '%max iterations%' OR error_message LIKE '%max_iterations%' OR error_message LIKE '%iteration budget%' OR error_message LIKE '%iterations exhausted%' THEN 'max_iterations_reached'
                         WHEN error_message LIKE '%Max sessions%' OR error_message LIKE '%sessions exhausted%' THEN 'max_sessions_reached'
                         WHEN error_message LIKE '%setup failed%' THEN 'setup_failure'
                         WHEN error_message LIKE '%Unfixable errors%' THEN 'unfixable_errors'
                         WHEN error_message LIKE '%stopped%' OR status = 'stopped' THEN 'stopped_by_user'
                         WHEN error_message LIKE '%Critical failure%' OR error_message LIKE '%critical%' THEN 'critical_failure'
                         WHEN error_message LIKE '%no iterations ran%' THEN 'zero_iterations'
                         WHEN error_message LIKE '%interrupted%' OR error_message LIKE '%restart%' THEN 'interrupted'
                         WHEN error_message IS NOT NULL THEN 'runtime_error'
                         WHEN goal_achieved = 0 THEN 'goal_not_achieved'
                         ELSE 'unknown'
                     END as reason,
                     COUNT(*) as count
                 FROM task_runs
                 WHERE status IN ('failed', 'stopped') AND created_at > $1{}
                 GROUP BY reason
                 ORDER BY count DESC"#,
                task_runs_filter
            ),
            &[&since],
        ).await {
            for r in &rows {
                let reason: String = r.get(0);
                let count: i64 = r.get(1);
                if let Some(existing) = abort_reasons.iter_mut().find(|a| a.reason == reason) {
                    existing.count += count;
                } else {
                    abort_reasons.push(crate::meta_optimizer::failure_analysis::AbortReason {
                        reason, count, percentage: 0.0,
                    });
                }
            }
        }
        let total_abort: i64 = abort_reasons.iter().map(|r| r.count).sum();
        if total_abort > 0 {
            for r in &mut abort_reasons {
                r.percentage = 100.0 * r.count as f64 / total_abort as f64;
            }
        }
        abort_reasons.sort_by_key(|r| std::cmp::Reverse(r.count));

        // Verification failures
        let mut verification_failures = Vec::new();
        if let Ok(rows) = conn.query(
            &format!(
                // `iteration` is `integer` and is read as `i64`, which accepts
                // only int8. `ROUND(numeric, 1)` is numeric — `100.0` is a
                // numeric constant, so the whole expression leaves the integer
                // domain — and `Option<f64>` rescues a NULL, never a wrong
                // type. The cast goes OUTSIDE the ROUND so `NULLIF` can still
                // legitimately yield NULL. `total_steps`/`failed_steps` are
                // `integer`, so their bare `SUM`s are already `bigint`.
                r#"SELECT vpr.iteration::bigint,
                     SUM(vpr.total_steps) as total_checks,
                     SUM(vpr.failed_steps) as failed_checks,
                     ROUND(100.0 * SUM(vpr.failed_steps) / NULLIF(SUM(vpr.total_steps), 0), 1)::double precision as failure_rate,
                     SUM(CASE WHEN vpr.critical_failure THEN 1 ELSE 0 END) as critical_failure_count
                 FROM workflow_verification_phase_results vpr
                 JOIN task_runs tr ON vpr.task_run_id = tr.id
                 WHERE vpr.created_at > $1{}
                 GROUP BY vpr.iteration ORDER BY vpr.iteration"#,
                filter
            ),
            &[&since],
        ).await {
            for r in &rows {
                verification_failures.push(crate::meta_optimizer::failure_analysis::VerificationFailurePattern {
                    iteration: r.get::<_, i64>(0),
                    total_checks: r.get::<_, i64>(1),
                    failed_checks: r.get::<_, i64>(2),
                    failure_rate: r.get::<_, Option<f64>>(3).unwrap_or(0.0),
                    critical_failure_count: r.get::<_, i64>(4),
                });
            }
        }

        // Finding distribution
        let mut finding_distribution = Vec::new();
        if let Ok(rows) = conn
            .query(
                &format!(
                    r#"SELECT trf.category, COUNT(*) as count
                 FROM task_run_findings trf
                 JOIN task_runs tr ON trf.task_run_id = tr.id
                 WHERE trf.detected_at > $1{}
                 GROUP BY trf.category ORDER BY count DESC"#,
                    filter
                ),
                &[&since],
            )
            .await
        {
            for r in &rows {
                finding_distribution.push(crate::meta_optimizer::failure_analysis::CategoryCount {
                    category: r.get(0),
                    count: r.get(1),
                });
            }
        }

        // Severity distribution
        let mut severity_distribution = Vec::new();
        if let Ok(rows) = conn
            .query(
                &format!(
                    r#"SELECT trf.severity, COUNT(*) as count
                 FROM task_run_findings trf
                 JOIN task_runs tr ON trf.task_run_id = tr.id
                 WHERE trf.detected_at > $1{}
                 GROUP BY trf.severity
                 ORDER BY CASE trf.severity
                     WHEN 'critical' THEN 1 WHEN 'high' THEN 2 WHEN 'medium' THEN 3
                     WHEN 'low' THEN 4 WHEN 'info' THEN 5 END"#,
                    filter
                ),
                &[&since],
            )
            .await
        {
            for r in &rows {
                severity_distribution.push(
                    crate::meta_optimizer::failure_analysis::CategoryCount {
                        category: r.get(0),
                        count: r.get(1),
                    },
                );
            }
        }

        // Fix effectiveness: counted by verdict in SQL and folded through
        // `FixVerdictCounts`. A NULL is unjudged, never effective.
        let mut reflection_fix_effectiveness = Vec::new();
        let fix_rows = conn
            .query(
                &format!(
                    r#"SELECT fix_type, source_agent, {}
             FROM reflection_fixes
             WHERE created_at > $1::TEXT::timestamptz
             GROUP BY fix_type, source_agent ORDER BY COUNT(*) DESC"#,
                    crate::reflection::fix_verdicts::COUNT_COLUMNS
                ),
                &[&since],
            )
            .await
            .map_err(|e| format!("get_failure_analysis: fix effectiveness query: {e}"))?;
        for r in &fix_rows {
            let counts = crate::reflection::fix_verdicts::FixVerdictCounts::from_row(r, 2)
                .map_err(|e| format!("get_failure_analysis: fix effectiveness row: {e}"))?;
            let fix_type: String = r
                .try_get(0)
                .map_err(|e| format!("get_failure_analysis: fix_type: {e}"))?;
            let source_agent: Option<String> = r
                .try_get(1)
                .map_err(|e| format!("get_failure_analysis: source_agent: {e}"))?;
            reflection_fix_effectiveness.push(
                crate::meta_optimizer::failure_analysis::FixEffectivenessRecord {
                    fix_type,
                    source_agent,
                    total: counts.total(),
                    effective: counts.effective,
                    ineffective: counts.ineffective,
                    caused_regression: counts.caused_regression,
                    inconclusive: counts.inconclusive,
                    unjudged: counts.unjudged,
                    effectiveness_rate: counts.effective_rate().map(|rate| rate * 100.0),
                },
            );
        }

        // Generation quality
        let mut generation_quality =
            crate::meta_optimizer::failure_analysis::GenerationQualityMetrics {
                total_feedback: 0,
                edits: 0,
                deletes: 0,
                avg_rating: None,
                most_edited_fields: Vec::new(),
                delete_reasons: Vec::new(),
            };
        if let Ok(r) = conn
            .query_one(
                // COALESCE on both SUMs — unguarded query_one panics on r.get::<_, i64>
                // at lines 3498–3499 when the date filter matches zero rows.
                r#"SELECT COUNT(*),
                          COALESCE(SUM(CASE WHEN feedback_type = 'edit' THEN 1 ELSE 0 END), 0)::BIGINT,
                          COALESCE(SUM(CASE WHEN feedback_type = 'delete' THEN 1 ELSE 0 END), 0)::BIGINT,
                          AVG(CASE WHEN feedback_type = 'rating' THEN rating END)::double precision
             FROM workflow_generation_feedback WHERE created_at > $1"#,
                &[&since],
            )
            .await
        {
            generation_quality.total_feedback = r.get(0);
            generation_quality.edits = r.get(1);
            generation_quality.deletes = r.get(2);
            // AVG over integer rating returns numeric in PG; cast ::double precision in SQL,
            // but still use try_get to avoid panic on unexpected type.
            generation_quality.avg_rating = r.try_get(3).unwrap_or_else(|e| {
                tracing::warn!("collect_generation_quality: col 3 (avg_rating) decode error: {}", e);
                None
            });
        }
        if let Ok(rows) = conn
            .query(
                r#"SELECT edited_field, COUNT(*) FROM workflow_generation_feedback
             WHERE feedback_type = 'edit' AND edited_field IS NOT NULL AND created_at > $1
             GROUP BY edited_field ORDER BY COUNT(*) DESC LIMIT 10"#,
                &[&since],
            )
            .await
        {
            generation_quality.most_edited_fields = rows
                .iter()
                .map(|r| crate::meta_optimizer::failure_analysis::CategoryCount {
                    category: r.get(0),
                    count: r.get(1),
                })
                .collect();
        }
        if let Ok(rows) = conn.query(
            r#"SELECT COALESCE(delete_reason, 'unspecified'), COUNT(*) FROM workflow_generation_feedback
             WHERE feedback_type = 'delete' AND created_at > $1
             GROUP BY COALESCE(delete_reason, 'unspecified') ORDER BY COUNT(*) DESC"#,
            &[&since],
        ).await {
            generation_quality.delete_reasons = rows.iter().map(|r| crate::meta_optimizer::failure_analysis::CategoryCount {
                category: r.get(0), count: r.get(1),
            }).collect();
        }

        // Pipeline agent failures
        let mut pipeline_agent_failures = Vec::new();
        if let Ok(rows) = conn
            .query(
                &format!(
                    r#"SELECT pat.agent_type,
                     COUNT(*) as total_runs,
                     SUM(CASE WHEN pat.downstream_success = false THEN 1 ELSE 0 END) as failures,
                     -- bigint column, so the bare AVG is numeric; cost_usd is
                     -- already double precision and needs nothing.
                     AVG(pat.duration_ms)::double precision as avg_duration_ms,
                     AVG(pat.cost_usd) as avg_cost_usd
                 FROM pipeline_agent_traces pat
                 JOIN task_runs tr ON pat.task_run_id = tr.id
                 WHERE pat.created_at > $1 AND pat.downstream_success IS NOT NULL{}
                 GROUP BY pat.agent_type ORDER BY pat.agent_type"#,
                    filter
                ),
                &[&since],
            )
            .await
        {
            for r in &rows {
                let total_runs: i64 = r.get(1);
                let failures: i64 = r.get(2);
                pipeline_agent_failures.push(
                    crate::meta_optimizer::failure_analysis::PipelineAgentFailureRecord {
                        agent_type: r.get(0),
                        total_runs,
                        failures,
                        failure_rate: if total_runs > 0 {
                            100.0 * failures as f64 / total_runs as f64
                        } else {
                            0.0
                        },
                        avg_duration_ms: r.get::<_, Option<f64>>(3).unwrap_or(0.0),
                        avg_cost_usd: r.get::<_, Option<f64>>(4).unwrap_or(0.0),
                    },
                );
            }
        }

        // Recurring issues
        let mut recurring_issues = Vec::new();
        if let Ok(rows) = conn
            .query(
                &format!(
                    r#"SELECT trf.signature_hash, trf.title, trf.category, trf.severity,
                     -- MAX preserves its input type and detected_at is
                     -- timestamptz; RecurringIssue.last_seen is a String.
                     COUNT(*) as occurrence_count, MAX(trf.detected_at)::TEXT as last_seen
                 FROM task_run_findings trf
                 JOIN task_runs tr ON trf.task_run_id = tr.id
                 WHERE trf.detected_at > $1 AND trf.signature_hash IS NOT NULL{}
                 GROUP BY trf.signature_hash, trf.title, trf.category, trf.severity
                 HAVING COUNT(*) >= 2 ORDER BY occurrence_count DESC LIMIT 20"#,
                    filter
                ),
                &[&since],
            )
            .await
        {
            for r in &rows {
                recurring_issues.push(crate::meta_optimizer::failure_analysis::RecurringIssue {
                    signature_hash: r.get(0),
                    title: r.get(1),
                    category: r.get(2),
                    severity: r.get(3),
                    occurrence_count: r.get(4),
                    last_seen: r.get(5),
                });
            }
        }

        Ok(crate::meta_optimizer::failure_analysis::FailureAnalysis {
            period_days: 0, // caller sets this
            total_runs,
            failed_runs,
            failure_rate,
            abort_reasons,
            verification_failures,
            finding_distribution,
            severity_distribution,
            reflection_fix_effectiveness,
            generation_quality,
            pipeline_agent_failures,
            recurring_issues,
            agentic_metric_summary: Vec::new(), // caller fills this
        })
    }

    // ========================================================================
    // Duel Pools (Prompt Duel Optimizer)
    // ========================================================================

    /// Create a new duel pool for pairwise prompt comparison.
    pub async fn create_duel_pool(
        &self,
        id: &str,
        agent_type: &str,
        config_json: &str,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            r#"INSERT INTO duel_pools (id, agent_type, status, generation, config_json, created_at)
               VALUES ($1, $2, 'active', 0, $3, $4)"#,
            &[&id, &agent_type, &config_json, &now],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG create_duel_pool", &e))?;
        Ok(())
    }

    /// Add a candidate to a duel pool.
    pub async fn add_duel_candidate(
        &self,
        id: &str,
        pool_id: &str,
        prompt_content: &str,
        variant_id: Option<&str>,
        generation: i32,
        parent_id: Option<&str>,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            r#"INSERT INTO duel_candidates
               (id, pool_id, prompt_content, variant_id, generation, parent_id,
                copeland_score, alpha, beta, status, created_at)
               VALUES ($1, $2, $3, $4, $5, $6, 0.0, 1.0, 1.0, 'active', $7)"#,
            &[
                &id,
                &pool_id,
                &prompt_content,
                &variant_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &generation,
                &parent_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &now,
            ],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG add_duel_candidate", &e))?;
        Ok(())
    }

    /// Record a duel result.
    pub async fn record_duel_result(
        &self,
        id: &str,
        pool_id: &str,
        candidate_a_id: &str,
        candidate_b_id: &str,
        winner_id: &str,
        judge_rationale: Option<&str>,
        position_swapped: bool,
        confidence: f64,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            r#"INSERT INTO duel_results
               (id, pool_id, candidate_a_id, candidate_b_id, winner_id,
                judge_rationale, position_swapped, confidence, created_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
            &[
                &id,
                &pool_id,
                &candidate_a_id,
                &candidate_b_id,
                &winner_id,
                &judge_rationale as &(dyn tokio_postgres::types::ToSql + Sync),
                &position_swapped,
                &confidence,
                &now,
            ],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG record_duel_result", &e))?;
        Ok(())
    }

    /// Update candidate scores and posteriors after duels.
    /// Each tuple: (candidate_id, copeland_score, alpha, beta)
    pub async fn update_candidate_scores(
        &self,
        pool_id: &str,
        scores: &[(String, f64, f64, f64)],
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        for (candidate_id, copeland, alpha, beta) in scores {
            conn.execute(
                "UPDATE duel_candidates SET copeland_score = $1, alpha = $2, beta = $3 WHERE id = $4 AND pool_id = $5",
                &[copeland, alpha, beta, candidate_id, &pool_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG update_candidate_scores", &e))?;
        }
        Ok(())
    }

    /// Get the active duel pool for an agent type (if any).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_active_duel_pool(
        &self,
        agent_type: &str,
    ) -> Result<Option<(String, String, i32)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                "SELECT id, config_json, generation FROM duel_pools WHERE agent_type = $1 AND status = 'active' ORDER BY created_at DESC LIMIT 1",
                &[&agent_type],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_active_duel_pool", &e))?;
        if let Some(row) = rows.first() {
            Ok(Some((row.get(0), row.get(1), row.get(2))))
        } else {
            Ok(None)
        }
    }

    /// Get all active candidates in a pool.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_pool_candidates(
        &self,
        pool_id: &str,
    ) -> Result<Vec<(String, String, f64, f64, f64)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT id, prompt_content, copeland_score, alpha, beta
                   FROM duel_candidates
                   WHERE pool_id = $1 AND status = 'active'
                   ORDER BY copeland_score DESC"#,
                &[&pool_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_pool_candidates", &e))?;
        Ok(rows
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
            .collect())
    }

    /// Prune candidates from a pool by setting status to 'pruned'.
    pub async fn prune_candidates(
        &self,
        pool_id: &str,
        keep_ids: &[String],
    ) -> Result<usize, String> {
        if keep_ids.is_empty() {
            return Ok(0);
        }
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;

        // Build a parameterized IN clause
        let placeholders: Vec<String> = (2..=keep_ids.len() + 1)
            .map(|i| format!("${}", i))
            .collect();
        let sql = format!(
            "UPDATE duel_candidates SET status = 'pruned' WHERE pool_id = $1 AND status = 'active' AND id NOT IN ({})",
            placeholders.join(", ")
        );

        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&pool_id];
        for id in keep_ids {
            params.push(id);
        }

        let updated = conn
            .execute_raw(&sql, params)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG prune_candidates", &e))?;

        Ok(updated as usize)
    }

    /// Complete a duel pool.
    pub async fn complete_duel_pool(&self, pool_id: &str) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE duel_pools SET status = 'completed', completed_at = $1 WHERE id = $2",
            &[&now, &pool_id],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG complete_duel_pool", &e))?;
        Ok(())
    }

    // ========================================================================
    // Beam Search Runs
    // ========================================================================

    /// Create a new beam search run.
    pub async fn create_beam_search_run(
        &self,
        id: &str,
        agent_type: &str,
        pool_id: Option<&str>,
        config_json: &str,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            r#"INSERT INTO beam_search_runs (id, agent_type, pool_id, config_json, generation, status, created_at)
               VALUES ($1, $2, $3, $4, 0, 'running', $5)"#,
            &[
                &id,
                &agent_type,
                &pool_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &config_json,
                &now,
            ],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG create_beam_search_run", &e))?;
        Ok(())
    }

    /// Add a beam candidate.
    pub async fn add_beam_candidate(
        &self,
        id: &str,
        beam_run_id: &str,
        parent_id: Option<&str>,
        prompt_content: &str,
        critique: Option<&str>,
        changes_summary: Option<&str>,
        generation: i32,
        thinking_style: Option<&str>,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            r#"INSERT INTO beam_candidates
               (id, beam_run_id, parent_id, prompt_content, critique, changes_summary,
                generation, thinking_style, status, created_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'active', $9)"#,
            &[
                &id,
                &beam_run_id,
                &parent_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &prompt_content,
                &critique as &(dyn tokio_postgres::types::ToSql + Sync),
                &changes_summary as &(dyn tokio_postgres::types::ToSql + Sync),
                &generation,
                &thinking_style as &(dyn tokio_postgres::types::ToSql + Sync),
                &now,
            ],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG add_beam_candidate", &e))?;
        Ok(())
    }

    /// Complete a beam search run.
    pub async fn complete_beam_search_run(
        &self,
        id: &str,
        final_generation: i32,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE beam_search_runs SET status = 'completed', generation = $1, completed_at = $2 WHERE id = $3",
            &[&final_generation, &now, &id],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG complete_beam_search_run", &e))?;
        Ok(())
    }

    // ========================================================================
    // Resource Versions (immutable snapshots)
    // ========================================================================

    /// Create a new immutable resource version.
    pub async fn create_resource_version(
        &self,
        id: &str,
        resource_type: &str,
        resource_key: &str,
        version: i64,
        content_hash: &str,
        content: &str,
        metadata_json: Option<&str>,
    ) -> Result<(), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            r#"INSERT INTO resource_versions
               (id, resource_type, resource_key, version, content_hash, content, metadata_json, created_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#,
            &[
                &id,
                &resource_type,
                &resource_key,
                &version,
                &content_hash,
                &content,
                &metadata_json as &(dyn tokio_postgres::types::ToSql + Sync),
                &now,
            ],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG create_resource_version", &e))?;
        Ok(())
    }

    /// Get a specific version of a resource.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_resource_version(
        &self,
        resource_type: &str,
        resource_key: &str,
        version: i64,
    ) -> Result<Option<crate::meta_optimizer::resource_versioning::ResourceVersion>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT id, resource_type, resource_key, version, content_hash, content, metadata_json, created_at::text
                   FROM resource_versions
                   WHERE resource_type = $1 AND resource_key = $2 AND version = $3"#,
                &[&resource_type, &resource_key, &version],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_resource_version", &e))?;
        Ok(rows.first().map(
            |r| crate::meta_optimizer::resource_versioning::ResourceVersion {
                id: r.get(0),
                resource_type: r.get(1),
                resource_key: r.get(2),
                version: r.get(3),
                content_hash: r.get(4),
                content: r.get(5),
                metadata_json: r.get(6),
                created_at: r.get::<_, Option<String>>(7).unwrap_or_default(),
            },
        ))
    }

    /// Get the latest version of a resource.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_latest_resource_version(
        &self,
        resource_type: &str,
        resource_key: &str,
    ) -> Result<Option<crate::meta_optimizer::resource_versioning::ResourceVersion>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                r#"SELECT id, resource_type, resource_key, version, content_hash, content, metadata_json, created_at::text
                   FROM resource_versions
                   WHERE resource_type = $1 AND resource_key = $2
                   ORDER BY version DESC
                   LIMIT 1"#,
                &[&resource_type, &resource_key],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_latest_resource_version", &e))?;
        Ok(rows.first().map(
            |r| crate::meta_optimizer::resource_versioning::ResourceVersion {
                id: r.get(0),
                resource_type: r.get(1),
                resource_key: r.get(2),
                version: r.get(3),
                content_hash: r.get(4),
                content: r.get(5),
                metadata_json: r.get(6),
                created_at: r.get::<_, Option<String>>(7).unwrap_or_default(),
            },
        ))
    }

    // ========================================================================
    // Read-only listing helpers for HTTP API (duel pools, beam runs, spans)
    // ========================================================================

    /// List duel pools, optionally filtered by agent_type / status.
    /// Returns rows shaped as JSON-friendly tuples:
    /// (id, agent_type, status, generation, config_json, created_at, completed_at)
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_duel_pools(
        &self,
        agent_type: Option<&str>,
        status: Option<&str>,
        limit: i64,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let mut sql = String::from(
            "SELECT id, agent_type, status, generation, config_json, \
             created_at::text, completed_at::text \
             FROM duel_pools WHERE 1=1",
        );
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = Vec::new();
        let agent_owned;
        let status_owned;
        if let Some(a) = agent_type {
            agent_owned = a.to_string();
            sql.push_str(&format!(" AND agent_type = ${}", params.len() + 1));
            params.push(&agent_owned);
        }
        if let Some(s) = status {
            status_owned = s.to_string();
            sql.push_str(&format!(" AND status = ${}", params.len() + 1));
            params.push(&status_owned);
        }
        sql.push_str(&format!(
            " ORDER BY created_at DESC LIMIT ${}",
            params.len() + 1
        ));
        params.push(&limit);
        let rows = conn
            .query(sql.as_str(), &params[..])
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_duel_pools", &e))?;
        Ok(rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.get::<_, String>(0),
                    "agent_type": r.get::<_, String>(1),
                    "status": r.get::<_, String>(2),
                    "generation": r.get::<_, i32>(3),
                    "config_json": r.get::<_, String>(4),
                    "created_at": r.get::<_, Option<String>>(5).unwrap_or_default(),
                    "completed_at": r.get::<_, Option<String>>(6).unwrap_or_default(),
                })
            })
            .collect())
    }

    /// Get a single duel pool by id.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_duel_pool(&self, pool_id: &str) -> Result<Option<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                "SELECT id, agent_type, status, generation, config_json, \
                 created_at::text, completed_at::text \
                 FROM duel_pools WHERE id = $1",
                &[&pool_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_duel_pool", &e))?;
        Ok(rows.first().map(|r| {
            serde_json::json!({
                "id": r.get::<_, String>(0),
                "agent_type": r.get::<_, String>(1),
                "status": r.get::<_, String>(2),
                "generation": r.get::<_, i32>(3),
                "config_json": r.get::<_, String>(4),
                "created_at": r.get::<_, Option<String>>(5).unwrap_or_default(),
                "completed_at": r.get::<_, Option<String>>(6).unwrap_or_default(),
            })
        }))
    }

    /// List all candidates for a duel pool (any status).
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_pool_candidates_full(
        &self,
        pool_id: &str,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                "SELECT id, pool_id, prompt_content, variant_id, generation, parent_id, \
                 copeland_score, alpha, beta, status, created_at::text \
                 FROM duel_candidates WHERE pool_id = $1 \
                 ORDER BY copeland_score DESC NULLS LAST, created_at ASC",
                &[&pool_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_pool_candidates_full", &e))?;
        Ok(rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.get::<_, String>(0),
                    "pool_id": r.get::<_, String>(1),
                    "prompt_content": r.get::<_, String>(2),
                    "variant_id": r.get::<_, Option<String>>(3),
                    "generation": r.get::<_, i32>(4),
                    "parent_id": r.get::<_, Option<String>>(5),
                    "copeland_score": r.get::<_, f64>(6),
                    "alpha": r.get::<_, f64>(7),
                    "beta": r.get::<_, f64>(8),
                    "status": r.get::<_, String>(9),
                    "created_at": r.get::<_, Option<String>>(10).unwrap_or_default(),
                })
            })
            .collect())
    }

    /// List duel results for a pool.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_duel_results(
        &self,
        pool_id: &str,
        limit: i64,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                "SELECT id, pool_id, candidate_a_id, candidate_b_id, winner_id, \
                 judge_rationale, position_swapped, confidence, created_at::text \
                 FROM duel_results WHERE pool_id = $1 \
                 ORDER BY created_at DESC LIMIT $2",
                &[&pool_id, &limit],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_duel_results", &e))?;
        Ok(rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.get::<_, String>(0),
                    "pool_id": r.get::<_, String>(1),
                    "candidate_a_id": r.get::<_, String>(2),
                    "candidate_b_id": r.get::<_, String>(3),
                    "winner_id": r.get::<_, String>(4),
                    "judge_rationale": r.get::<_, Option<String>>(5),
                    "position_swapped": r.get::<_, bool>(6),
                    "confidence": r.get::<_, f64>(7),
                    "created_at": r.get::<_, Option<String>>(8).unwrap_or_default(),
                })
            })
            .collect())
    }

    /// List beam search runs.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_beam_search_runs(
        &self,
        agent_type: Option<&str>,
        limit: i64,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let mut sql = String::from(
            "SELECT id, agent_type, pool_id, config_json, generation, status, \
             created_at::text, completed_at::text FROM beam_search_runs WHERE 1=1",
        );
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = Vec::new();
        let agent_owned;
        if let Some(a) = agent_type {
            agent_owned = a.to_string();
            sql.push_str(&format!(" AND agent_type = ${}", params.len() + 1));
            params.push(&agent_owned);
        }
        sql.push_str(&format!(
            " ORDER BY created_at DESC LIMIT ${}",
            params.len() + 1
        ));
        params.push(&limit);
        let rows = conn
            .query(sql.as_str(), &params[..])
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_beam_search_runs", &e))?;
        Ok(rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.get::<_, String>(0),
                    "agent_type": r.get::<_, String>(1),
                    "pool_id": r.get::<_, Option<String>>(2),
                    "config_json": r.get::<_, String>(3),
                    "generation": r.get::<_, i32>(4),
                    "status": r.get::<_, String>(5),
                    "created_at": r.get::<_, Option<String>>(6).unwrap_or_default(),
                    "completed_at": r.get::<_, Option<String>>(7).unwrap_or_default(),
                })
            })
            .collect())
    }

    /// List beam candidates for a run.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_beam_candidates(
        &self,
        beam_run_id: &str,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = conn
            .query(
                "SELECT id, beam_run_id, parent_id, prompt_content, critique, \
                 changes_summary, generation, thinking_style, status, created_at::text \
                 FROM beam_candidates WHERE beam_run_id = $1 \
                 ORDER BY generation ASC, created_at ASC",
                &[&beam_run_id],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_beam_candidates", &e))?;
        Ok(rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.get::<_, String>(0),
                    "beam_run_id": r.get::<_, String>(1),
                    "parent_id": r.get::<_, Option<String>>(2),
                    "prompt_content": r.get::<_, String>(3),
                    "critique": r.get::<_, Option<String>>(4),
                    "changes_summary": r.get::<_, Option<String>>(5),
                    "generation": r.get::<_, i32>(6),
                    "thinking_style": r.get::<_, Option<String>>(7),
                    "status": r.get::<_, String>(8),
                    "created_at": r.get::<_, Option<String>>(9).unwrap_or_default(),
                })
            })
            .collect())
    }

    /// List span events, filtered by execution_id and/or trace_id.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn list_span_events(
        &self,
        execution_id: Option<&str>,
        trace_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let mut sql = String::from(
            "SELECT id, execution_id, trace_id, agent_type, event_type, step_index, \
             metric_name, reward_value, data_key, data_json, role, content, created_at::text \
             FROM span_events WHERE 1=1",
        );
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = Vec::new();
        let exec_owned;
        let trace_owned;
        if let Some(e) = execution_id {
            exec_owned = e.to_string();
            sql.push_str(&format!(" AND execution_id = ${}", params.len() + 1));
            params.push(&exec_owned);
        }
        if let Some(t) = trace_id {
            trace_owned = t.to_string();
            sql.push_str(&format!(" AND trace_id = ${}", params.len() + 1));
            params.push(&trace_owned);
        }
        sql.push_str(&format!(
            " ORDER BY created_at ASC, step_index ASC LIMIT ${}",
            params.len() + 1
        ));
        params.push(&limit);
        let rows = conn
            .query(sql.as_str(), &params[..])
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_span_events", &e))?;
        Ok(rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.get::<_, String>(0),
                    "execution_id": r.get::<_, String>(1),
                    "trace_id": r.get::<_, String>(2),
                    "agent_type": r.get::<_, String>(3),
                    "event_type": r.get::<_, String>(4),
                    "step_index": r.get::<_, i32>(5),
                    "metric_name": r.get::<_, Option<String>>(6),
                    "reward_value": r.get::<_, Option<f64>>(7),
                    "data_key": r.get::<_, Option<String>>(8),
                    "data_json": r.get::<_, Option<String>>(9),
                    "role": r.get::<_, Option<String>>(10),
                    "content": r.get::<_, Option<String>>(11),
                    "created_at": r.get::<_, Option<String>>(12).unwrap_or_default(),
                })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::{PgDb, BRIDGE_COMPARISON_SELECT};
    use crate::database::pg::schema_oracle::{aliased_identifiers, declared_columns};

    /// The five columns the bridge referenced for months and `project.comparison_runs`
    /// never had. Named explicitly so the regression cannot come back under the
    /// original spelling even if the scanner below is ever weakened.
    const PHANTOM_COLUMNS: [&str; 5] = [
        "comparison_report",
        "recommendation_json",
        "workflow_name",
        "recommendation_id",
        "source",
    ];

    /// The gate the inline bridge query never had.
    ///
    /// It derives what to check from the query text itself rather than from a
    /// hand-kept list, so a future edit that reintroduces a column the table
    /// does not have fails here without anyone remembering to update anything.
    #[test]
    fn bridge_query_names_only_real_columns() {
        for (alias, table) in [
            ("c", "project.comparison_runs"),
            ("w", "project.unified_workflows"),
        ] {
            let declared = declared_columns(table);
            let referenced = aliased_identifiers(BRIDGE_COMPARISON_SELECT, alias);
            assert!(
                !referenced.is_empty(),
                "the bridge query references no `{}.` column — either the alias changed or the \
                 columns stopped being qualified, and this test can no longer see them",
                alias
            );
            for column in referenced {
                assert!(
                    declared.contains(&column),
                    "the bridge query selects `{}.{}`, which {} does not have. Declared columns: {:?}",
                    alias,
                    column,
                    table,
                    declared
                );
            }
        }
    }

    /// The specific regression: none of the five phantom columns may reappear.
    #[test]
    fn bridge_query_carries_no_phantom_column() {
        for phantom in PHANTOM_COLUMNS {
            let referenced_as_column = aliased_identifiers(BRIDGE_COMPARISON_SELECT, "c")
                .into_iter()
                .any(|c| c == phantom);
            assert!(
                !referenced_as_column,
                "`comparison_runs.{}` is back in the bridge query; that column has never existed \
                 in any alembic revision",
                phantom
            );
        }
    }

    /// Per-run cost of the sample: four calls of $0.0042 (each stored as 0
    /// cents), one legacy row of 7 cents and one call of unknown cost.
    async fn seed_costs(pg: &PgDb) {
        use crate::database::pg::token_usage::PhaseCost;

        let conn = pg.pool().get().await.expect("PG pool");
        for run in ["mixed", "unpriced"] {
            conn.execute(
                "INSERT INTO task_runs (id, task_name, status) VALUES ($1, 't', 'complete')",
                &[&run],
            )
            .await
            .expect("insert task_run");
            conn.execute(
                "INSERT INTO learning_outcomes \
                     (id, task_id, status, workflow_architecture, composite_agentic_score) \
                 VALUES ($1, $1, 'success', 'dag', 0.1)",
                &[&run],
            )
            .await
            .expect("insert learning_outcome");
        }
        let record = |run: &'static str, cost: PhaseCost| {
            pg.create_phase_token_usage_with_cache(
                run,
                "agentic",
                None,
                Some(2),
                None,
                None,
                10,
                5,
                cost,
                None,
                0,
                0,
                None,
                None,
            )
        };
        for _ in 0..4 {
            record("mixed", PhaseCost::reported(0.0042))
                .await
                .expect("sub-cent");
        }
        record("mixed", PhaseCost::cents_only(7))
            .await
            .expect("legacy");
        for run in ["mixed", "unpriced"] {
            record(run, PhaseCost::cents_only(0))
                .await
                .expect("unpriced");
        }
    }

    /// The first assertion is that the capture runs at all: its time bounds
    /// were bound as text against timestamptz columns, which tokio-postgres
    /// refuses. The run of unknown cost is left out of the average; it used to
    /// count as a free run.
    #[tokio::test]
    async fn meta_optimizer_snapshot_cost_averages_runs_of_known_cost() {
        let pg = PgDb::new_for_test().await;
        let metrics = |json: &str| -> crate::meta_optimizer::snapshots::SnapshotMetrics {
            serde_json::from_str(json).expect("metrics json")
        };

        let empty = pg
            .pg_capture_snapshot("periodic", None, 7, "")
            .await
            .expect("capture over no runs");
        assert_eq!(metrics(&empty.metrics_json).avg_cost_cents, None);

        seed_costs(&pg).await;
        let captured = pg
            .pg_capture_snapshot("periodic", None, 7, "")
            .await
            .expect("capture");
        let captured = metrics(&captured.metrics_json);
        assert_eq!(captured.total_runs, 2);
        let avg = captured.avg_cost_cents.expect("one run of known cost");
        assert!((avg - 8.68).abs() < 1e-9, "{avg}");
    }

    #[tokio::test]
    async fn meta_optimizer_prompt_samples_carry_the_exact_cost_or_none() {
        let pg = PgDb::new_for_test().await;
        seed_costs(&pg).await;
        let costs = |rows: Vec<super::PromptSampleRow>| {
            assert!(rows.iter().all(|r| r.5 == 2), "iteration decodes");
            let mut costs: Vec<Option<f64>> = rows.into_iter().map(|r| r.6).collect();
            costs.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
            costs
        };
        let expected = vec![
            None,
            None,
            Some(0.0042),
            Some(0.0042),
            Some(0.0042),
            Some(0.0042),
            Some(0.07),
        ];

        let samples = pg.extract_prompt_samples(50).await.expect("samples");
        assert_eq!(costs(samples), expected);

        let (failures, successes) = pg
            .collect_evidence_samples("agentic", "", 50, 50)
            .await
            .expect("evidence");
        assert_eq!(costs(failures), expected);
        assert!(successes.is_empty());

        // The same rows through the success arm.
        let conn = pg.pool().get().await.expect("PG pool");
        conn.execute(
            "UPDATE learning_outcomes SET composite_agentic_score = 0.9",
            &[],
        )
        .await
        .expect("raise scores");
        let (failures, successes) = pg
            .collect_evidence_samples("agentic", "agentic", 50, 50)
            .await
            .expect("evidence");
        assert!(failures.is_empty());
        assert_eq!(costs(successes), expected);
    }

    /// An earlier outcome of the "mixed" run, which scored differently.
    async fn add_second_outcome(pg: &PgDb) {
        let conn = pg.pool().get().await.expect("PG pool");
        conn.execute(
            "INSERT INTO learning_outcomes \
                 (id, task_id, status, composite_agentic_score, created_at) \
             VALUES ('mixed-earlier', 'mixed', 'failure', 0.9, NOW() - INTERVAL '1 hour')",
            &[],
        )
        .await
        .expect("insert second outcome");
    }

    #[tokio::test]
    async fn meta_optimizer_second_outcome_of_a_run_does_not_double_its_cost() {
        let pg = PgDb::new_for_test().await;
        seed_costs(&pg).await;
        add_second_outcome(&pg).await;
        let captured = pg
            .pg_capture_snapshot("periodic", None, 7, "")
            .await
            .expect("capture");
        let metrics: crate::meta_optimizer::snapshots::SnapshotMetrics =
            serde_json::from_str(&captured.metrics_json).expect("metrics json");
        let avg = metrics.avg_cost_cents.expect("one run of known cost");
        assert!((avg - 8.68).abs() < 1e-9, "{avg}");
    }

    /// Seven usage rows stay seven samples, scored by the latest outcome.
    #[tokio::test]
    async fn meta_optimizer_second_outcome_of_a_run_does_not_repeat_its_samples() {
        let pg = PgDb::new_for_test().await;
        seed_costs(&pg).await;
        add_second_outcome(&pg).await;

        let samples = pg.extract_prompt_samples(50).await.expect("samples");
        assert_eq!(samples.len(), 7);
        assert!(samples.iter().all(|s| s.3 == 0.1 && s.4 == "success"));

        let (failures, successes) = pg
            .collect_evidence_samples("agentic", "", 50, 50)
            .await
            .expect("evidence");
        assert_eq!(failures.len(), 7);
        assert!(successes.is_empty(), "the 0.9 outcome is not the latest");
    }
}
