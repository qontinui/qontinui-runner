//! Round-trips of the readers that fold fix verdicts through
//! `reflection::fix_verdicts` (plan
//! 2026-11-09-reflection-reports-only-what-it-judged-and-the-dead-verifier-leaves-no-residue,
//! Phase 4), against a fresh harness database (`tests::disposable_pg`).
use super::tests::{cleanup, disposable_pg, insert_reflection_run, insert_run, unique_workflow};
use super::*;

/// A fix of `source_run` carrying `effectiveness` (`None` = unjudged),
/// created at the literal instant `created`, tagged with `agent` so a
/// global reader can find this arm's rows among peers'.
async fn plant_fix(
    pg: &PgDb,
    id: &str,
    source_run: &str,
    reflection_run: &str,
    effectiveness: Option<&str>,
    created: &str,
    agent: &str,
) {
    let conn = pg.pool.get().await.expect("PG pool");
    conn.execute(
        "INSERT INTO reflection_fixes \
             (id, source_task_run_id, reflection_task_run_id, fix_type, fix_description, \
              status, effectiveness, source_agent, applied_at, created_at) \
         VALUES ($1, $2, $3, 'context_addition', 'wfv-p4 verdict fixture', 'applied', $4, $5, \
                 $6::TEXT::timestamptz, $6::TEXT::timestamptz)",
        &[
            &id,
            &source_run,
            &reflection_run,
            &effectiveness,
            &agent,
            &created,
        ],
    )
    .await
    .expect("insert reflection_fixes fixture");
}

/// A workflow whose fixes nobody judged has no rate, counts nothing as
/// ineffective or regression, and reports every fix as unjudged.
#[tokio::test]
async fn pg_an_only_unjudged_workflow_has_no_rate_and_zero_ineffective() {
    let pg = disposable_pg().await;
    let wf = unique_workflow("unjudged");
    let reflection = insert_reflection_run(&pg, &wf).await;
    let run = format!("{wf}-r0");
    insert_run(&pg, &run, &wf, Some("2026-01-01T00:00:00Z")).await;
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    for n in 0..3 {
        plant_fix(
            &pg,
            &format!("{wf}-f{n}"),
            &run,
            &reflection,
            None,
            &created,
            &wf,
        )
        .await;
    }

    let report = pg
        .get_effectiveness_report(&wf)
        .await
        .expect("get_effectiveness_report");
    assert_eq!(report.total_fixes, 3);
    assert_eq!(report.unevaluated_count, 3);
    assert_eq!(report.effective_count, 0);
    assert_eq!(report.ineffective_count, 0);
    assert_eq!(report.regression_count, 0);
    assert_eq!(report.effectiveness_rate, None);

    let over_time = pg
        .get_effectiveness_over_time(&wf, "day", None)
        .await
        .expect("get_effectiveness_over_time");
    assert_eq!(over_time.buckets.len(), 1);
    let bucket = &over_time.buckets[0];
    assert_eq!(bucket.total, 3);
    assert_eq!(bucket.unjudged, 3);
    assert_eq!(bucket.ineffective, 0, "an unjudged fix is not ineffective");
    assert_eq!(bucket.regression, 0);
    assert_eq!(bucket.effectiveness_rate, None);
    cleanup(&pg, &wf).await;
}

/// One fix of each verdict plus an unjudged one: `caused_regression` lands
/// in `regression`, the rate is over the judged three, and the buckets add
/// up to the total.
#[tokio::test]
async fn pg_each_verdict_lands_in_its_own_bucket_and_the_rate_is_over_judged_fixes() {
    let pg = disposable_pg().await;
    let wf = unique_workflow("verdicts");
    let reflection = insert_reflection_run(&pg, &wf).await;
    let run = format!("{wf}-r0");
    insert_run(&pg, &run, &wf, Some("2026-01-01T00:00:00Z")).await;
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    for (name, verdict) in [
        ("e", Some("effective")),
        ("i", Some("ineffective")),
        ("r", Some("caused_regression")),
        ("c", Some("inconclusive")),
        ("u", None),
    ] {
        plant_fix(
            &pg,
            &format!("{wf}-{name}"),
            &run,
            &reflection,
            verdict,
            &created,
            &wf,
        )
        .await;
    }

    let report = pg
        .get_effectiveness_report(&wf)
        .await
        .expect("get_effectiveness_report");
    assert_eq!(report.total_fixes, 5);
    assert_eq!(report.effective_count, 1);
    assert_eq!(report.ineffective_count, 1);
    assert_eq!(report.regression_count, 1);
    assert_eq!(report.inconclusive_count, 1);
    assert_eq!(report.unevaluated_count, 1);
    assert_eq!(report.effectiveness_rate, Some(1.0 / 3.0));

    let over_time = pg
        .get_effectiveness_over_time(&wf, "day", None)
        .await
        .expect("get_effectiveness_over_time");
    assert_eq!(over_time.buckets.len(), 1);
    let bucket = &over_time.buckets[0];
    assert_eq!(
        (
            bucket.total,
            bucket.effective,
            bucket.ineffective,
            bucket.regression,
            bucket.inconclusive,
            bucket.unjudged
        ),
        (5, 1, 1, 1, 1, 1)
    );
    assert_eq!(bucket.effectiveness_rate, Some(1.0 / 3.0));
    cleanup(&pg, &wf).await;
}

/// The failure analysis counts a NULL as unjudged, never effective, and its
/// rate is a percentage over judged fixes only.
#[tokio::test]
async fn pg_failure_analysis_never_counts_a_null_as_effective() {
    let pg = disposable_pg().await;
    let wf = unique_workflow("fa");
    let reflection = insert_reflection_run(&pg, &wf).await;
    let run = format!("{wf}-r0");
    insert_run(&pg, &run, &wf, Some("2026-01-01T00:00:00Z")).await;
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    // The agent tag is this arm's own group in the global analysis.
    let only_null = format!("{wf}-null");
    let mixed = format!("{wf}-mixed");
    for n in 0..2 {
        plant_fix(
            &pg,
            &format!("{wf}-n{n}"),
            &run,
            &reflection,
            None,
            &created,
            &only_null,
        )
        .await;
    }
    for (name, verdict) in [
        ("me", Some("effective")),
        ("mi", Some("ineffective")),
        ("mr", Some("caused_regression")),
        ("mr2", Some("caused_regression")),
        ("mc", Some("inconclusive")),
        ("mu", None),
    ] {
        plant_fix(
            &pg,
            &format!("{wf}-{name}"),
            &run,
            &reflection,
            verdict,
            &created,
            &mixed,
        )
        .await;
    }

    let analysis = pg
        .get_failure_analysis(
            "2020-01-01T00:00:00Z",
            &crate::meta_optimizer::types::WorkflowCategory::Main,
        )
        .await
        .expect("get_failure_analysis");
    let record = |agent: &str| {
        analysis
            .reflection_fix_effectiveness
            .iter()
            .find(|r| r.source_agent.as_deref() == Some(agent))
            .unwrap_or_else(|| panic!("no fix-effectiveness row for {agent}"))
    };

    let only_null = record(&only_null);
    assert_eq!(only_null.total, 2);
    assert_eq!(only_null.unjudged, 2);
    assert_eq!(only_null.effective, 0, "a NULL is never effective");
    assert_eq!(only_null.effectiveness_rate, None);

    let mixed = record(&mixed);
    assert_eq!(
        (
            mixed.total,
            mixed.effective,
            mixed.ineffective,
            mixed.caused_regression,
            mixed.inconclusive,
            mixed.unjudged
        ),
        (6, 1, 1, 2, 1, 1)
    );
    assert_eq!(mixed.effectiveness_rate, Some(25.0));
    cleanup(&pg, &wf).await;
}

/// The `(reason, count)` pairs of a failure analysis over everything planted.
async fn abort_reasons(pg: &PgDb) -> Vec<(String, i64)> {
    let mut reasons: Vec<(String, i64)> = pg
        .get_failure_analysis(
            "2020-01-01T00:00:00Z",
            &crate::meta_optimizer::types::WorkflowCategory::Main,
        )
        .await
        .expect("get_failure_analysis")
        .abort_reasons
        .into_iter()
        .map(|r| (r.reason, r.count))
        .collect();
    reasons.sort();
    reasons
}

/// A run stopped for cost is counted as that, in both forms its reason is
/// stored, and a run that only missed its goal as that.
#[tokio::test]
async fn pg_failure_analysis_names_a_cost_stop() {
    let pg = disposable_pg().await;
    let conn = pg.pool.get().await.expect("PG pool");
    conn.batch_execute(
        "INSERT INTO task_runs (id, task_name, workflow_name, status, goal_achieved, error_message) VALUES \
         ('cs-1', 'fixture', 'cs', 'failed', false, 'Stopped for cost. Stage 1: over budget'), \
         ('cs-2', 'fixture', 'cs', 'failed', false, 'Stage 1: STOPPED FOR COST after 2 iteration(s) - over budget'), \
         ('cs-3', 'fixture', 'cs', 'failed', false, NULL)",
    )
    .await
    .expect("insert task_runs fixtures");
    assert_eq!(
        abort_reasons(&pg).await,
        vec![
            ("cost_limit_reached".to_string(), 2),
            ("goal_not_achieved".to_string(), 1),
        ]
    );
}

/// A failed run that also left a failed learning outcome is one failure, not
/// two. An outcome whose run did not fail is still counted from its own row.
#[tokio::test]
async fn pg_failure_analysis_counts_each_run_once() {
    let pg = disposable_pg().await;
    let conn = pg.pool.get().await.expect("PG pool");
    conn.batch_execute(
        "INSERT INTO task_runs (id, task_name, workflow_name, status, goal_achieved, error_message) VALUES \
         ('co-1', 'fixture', 'co', 'failed', false, 'Stopped for cost. Stage 1: over budget'), \
         ('co-2', 'fixture', 'co', 'complete', true, NULL); \
         INSERT INTO learning_outcomes (id, task_id, status, error_type) VALUES \
         ('co-o1', 'co-1', 'failure', 'runtime_error'), \
         ('co-o2', 'co-2', 'failure', 'flaky_check')",
    )
    .await
    .expect("insert fixtures");
    assert_eq!(
        abort_reasons(&pg).await,
        vec![
            ("cost_limit_reached".to_string(), 1),
            ("flaky_check".to_string(), 1),
        ]
    );
}

/// Every section of the analysis reads its rows: a query or a column that
/// does not decode is an error now, so each one is planted once.
#[tokio::test]
async fn pg_failure_analysis_reads_every_section() {
    let pg = disposable_pg().await;
    let conn = pg.pool.get().await.expect("PG pool");
    conn.batch_execute(
        "INSERT INTO task_runs (id, task_name, workflow_name, status) VALUES \
         ('rs-1', 'fixture', 'rs', 'failed'), ('rs-2', 'fixture', 'rs', 'complete'); \
         INSERT INTO workflow_verification_phase_results \
             (id, task_run_id, iteration, all_passed, total_steps, passed_steps, failed_steps, \
              skipped_steps, total_duration_ms, critical_failure, result_json) \
         VALUES (gen_random_uuid(), 'rs-1', 1, false, 4, 3, 1, 0, 10, true, '{}'); \
         INSERT INTO task_run_findings \
             (id, task_run_id, category, severity, signature_hash, title, description, detected_in_session) \
         VALUES ('rs-f1', 'rs-1', 'test_failure', 'high', 'sig', 'same title', 'd', 1), \
                ('rs-f2', 'rs-1', 'test_failure', 'high', 'sig', 'same title', 'd', 1); \
         INSERT INTO unified_workflows (id, name) \
         VALUES ('00000000-0000-0000-0000-000000000001', 'rs'); \
         INSERT INTO workflow_generation_feedback \
             (id, workflow_id, feedback_type, edited_field, delete_reason, rating) \
         VALUES (gen_random_uuid(), '00000000-0000-0000-0000-000000000001', 'edit', 'goal', NULL, NULL), \
                (gen_random_uuid(), '00000000-0000-0000-0000-000000000001', 'delete', NULL, 'unused', NULL), \
                (gen_random_uuid(), '00000000-0000-0000-0000-000000000001', 'rating', NULL, NULL, 4); \
         INSERT INTO pipeline_agent_traces \
             (id, task_run_id, agent_type, agent_id, run_id, duration_ms, cost_usd, downstream_success) \
         VALUES ('rs-t1', 'rs-1', 'locator', 'locator_0', 'rs-1', 30, 0.5, false)",
    )
    .await
    .expect("insert fixtures");

    let analysis = pg
        .get_failure_analysis(
            "2020-01-01T00:00:00Z",
            &crate::meta_optimizer::types::WorkflowCategory::Main,
        )
        .await
        .expect("get_failure_analysis");
    assert_eq!((analysis.total_runs, analysis.failed_runs), (2, 1));
    assert_eq!(analysis.failure_rate, 50.0);

    let checks = &analysis.verification_failures[0];
    assert_eq!((checks.iteration, checks.total_checks), (1, 4));
    assert_eq!(
        (checks.failed_checks, checks.critical_failure_count),
        (1, 1)
    );
    assert_eq!(checks.failure_rate, 25.0);

    let category = &analysis.finding_distribution[0];
    assert_eq!(
        (category.category.as_str(), category.count),
        ("test_failure", 2)
    );
    let severity = &analysis.severity_distribution[0];
    assert_eq!((severity.category.as_str(), severity.count), ("high", 2));
    assert_eq!(analysis.recurring_issues[0].occurrence_count, 2);

    let feedback = &analysis.generation_quality;
    assert_eq!(
        (feedback.total_feedback, feedback.edits, feedback.deletes),
        (3, 1, 1)
    );
    assert_eq!(feedback.avg_rating, Some(4.0));
    assert_eq!(feedback.most_edited_fields[0].category, "goal");
    assert_eq!(feedback.delete_reasons[0].category, "unused");

    let locator = &analysis.pipeline_agent_failures[0];
    assert_eq!((locator.total_runs, locator.failures), (1, 1));
    assert_eq!((locator.avg_duration_ms, locator.avg_cost_usd), (30.0, 0.5));
}
