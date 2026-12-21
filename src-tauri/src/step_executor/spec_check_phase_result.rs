//! The `spec_check` step path's writer of
//! `project.workflow_verification_phase_results` (plan
//! `2026-11-19-delete-the-runner-ai-workflow-loop-engine`, decision D1).
//!
//! Until this module, the only production writer of that table was the AI
//! workflow loop (`unified_workflow_executor::evaluate_verification`), which
//! the plan deletes. Coord's spec-drift watcher
//! (`spec_matcher_drift_watcher.rs`) and the runner's own readers
//! (`commands/recap/step_builder.rs`, `mcp/task_run_queries.rs`) still read
//! it (`bin/qontinui_specs.rs` queries the table too, but filters on a
//! top-level `result_json.summary` key that neither the loop's rows nor
//! these carry, so it does not count them), so an automation (non-loop) run
//! that executes `spec_check` steps writes the row here instead.
//!
//! Row contract:
//! - ONE row per automation run, at `iteration = 0`
//!   ([`AUTOMATION_PHASE_RESULT_ITERATION`]); the table is unique on
//!   `(task_run_id, iteration)` and the store upserts on that key.
//! - `result_json` is a serialized [`VerificationPhaseResult`] (what the
//!   runner readers deserialize) whose `step_results` are the run's
//!   `spec_check` steps, each carrying the handler's `output_data` —
//!   `{page_id, spec_check_status, spec_check_result.summary.match_outcome}`
//!   is the part coord's drift watcher parses.
//!
//! This writer does NOT call `AITaskSyncService::sync_verification_result`:
//! that web endpoint is retired by the same plan (Phase 5.1).

use async_trait::async_trait;

use super::executor_types::{ExecutionResult, StepExecutionResult, VerificationPhaseResult};

/// The `step_type` the `spec_check` handler registers under.
pub(crate) const SPEC_CHECK_STEP_TYPE: &str = "spec_check";

/// The `iteration` an automation run's row is written at. Loop runs
/// numbered their rows from 1; an automation run has no iterations.
pub(crate) const AUTOMATION_PHASE_RESULT_ITERATION: u32 = 0;

/// Build the run's phase-result row from its collected step results.
///
/// Returns `None` when the run executed no `spec_check` step — such a run
/// writes no row. Pass/fail follows [`VerificationPhaseResult`]'s rule:
/// `all_passed` needs at least one required step to have run and every
/// required step to have passed (a step with no `required` stamp counts as
/// required, the config default).
pub(crate) fn build_spec_check_phase_result(
    steps: &[StepExecutionResult],
) -> Option<VerificationPhaseResult> {
    let spec_steps: Vec<StepExecutionResult> = steps
        .iter()
        .filter(|s| s.step_type == SPEC_CHECK_STEP_TYPE)
        .cloned()
        .collect();
    if spec_steps.is_empty() {
        return None;
    }

    let passed_steps = spec_steps.iter().filter(|s| s.success).count();
    let failed_steps = spec_steps.len() - passed_steps;
    let mut required = spec_steps
        .iter()
        .filter(|s| s.required.unwrap_or(true))
        .peekable();
    let any_required = required.peek().is_some();
    let all_passed = any_required && required.all(|s| s.success);
    let total_duration_ms = spec_steps.iter().map(|s| s.duration_ms).sum();

    Some(VerificationPhaseResult {
        iteration: AUTOMATION_PHASE_RESULT_ITERATION,
        all_passed,
        total_steps: spec_steps.len(),
        passed_steps,
        failed_steps,
        skipped_steps: 0,
        total_duration_ms,
        step_results: spec_steps,
        critical_failure: false,
        console_errors: None,
        app_health: None,
        browser_events: None,
        network_failures: None,
    })
}

/// Where the row is stored. Production is [`crate::database::pg::PgDb`];
/// the seam exists so the write path is testable without a database.
#[async_trait]
pub(crate) trait PhaseResultStore: Send + Sync {
    /// Upsert the row keyed on `(task_run_id, iteration)`; returns its id.
    async fn store_phase_result(
        &self,
        task_run_id: &str,
        iteration: u32,
        result_json: &serde_json::Value,
    ) -> Result<String, String>;
}

#[async_trait]
impl PhaseResultStore for crate::database::pg::PgDb {
    async fn store_phase_result(
        &self,
        task_run_id: &str,
        iteration: u32,
        result_json: &serde_json::Value,
    ) -> Result<String, String> {
        self.store_verification_phase_result(task_run_id, iteration, result_json)
            .await
    }
}

/// Write the run's `spec_check` phase-result row, if it ran any
/// `spec_check` step. This is what the automation exits call once a run's
/// steps have finished.
///
/// Returns `Ok(None)` when no row was due, `Ok(Some(id))` when one was
/// written, and `Err` when building or storing it failed — the caller logs
/// that; a failed write never changes the run's own verdict.
pub(crate) async fn record_spec_check_phase_result(
    store: &dyn PhaseResultStore,
    task_run_id: &str,
    steps: &[StepExecutionResult],
) -> Result<Option<String>, String> {
    let Some(row) = build_spec_check_phase_result(steps) else {
        return Ok(None);
    };
    let result_json = serde_json::to_value(&row)
        .map_err(|e| format!("serialize spec_check phase result: {e}"))?;
    let id = store
        .store_phase_result(task_run_id, row.iteration, &result_json)
        .await?;
    tracing::info!(
        task_run_id,
        spec_check_steps = row.total_steps,
        all_passed = row.all_passed,
        "spec_check steps wrote workflow_verification_phase_results row {id}"
    );
    Ok(Some(id))
}

/// The task-run side of an automation run's exit. Production is
/// [`crate::database::pg::PgDb`]; the seam lets [`finish_automation_run`]
/// be tested without a database.
#[async_trait]
pub(crate) trait AutomationRunExitStore: PhaseResultStore {
    /// Mark the task run completed.
    async fn complete_task_run(&self, task_run_id: &str) -> Result<(), String>;
    /// Mark the task run failed with `error_message`.
    async fn fail_task_run(&self, task_run_id: &str, error_message: &str) -> Result<(), String>;
}

#[async_trait]
impl AutomationRunExitStore for crate::database::pg::PgDb {
    async fn complete_task_run(&self, task_run_id: &str) -> Result<(), String> {
        crate::database::pg::PgDb::complete_task_run(self, task_run_id).await
    }

    async fn fail_task_run(&self, task_run_id: &str, error_message: &str) -> Result<(), String> {
        crate::database::pg::PgDb::fail_task_run(self, task_run_id, error_message).await
    }
}

/// The bookkeeping an automation run does once its steps have finished,
/// shared by both automation exits in `mcp/unified_workflows.rs`
/// (`run_unified_workflow` and `execute_inline_workflow`):
///
/// 1. write the run's `spec_check` phase-result row (D1), then
/// 2. mark the task run completed, or failed with the first failing step's
///    error.
///
/// Every failure is logged, never propagated: neither write changes the
/// run's own verdict. Those entry points own an `ApiState` (and with it a
/// `tauri::AppHandle`) no test can build, so the behavior is pinned here and
/// the entry points' use of it by a source-wiring test in
/// `mcp::unified_workflows`.
pub(crate) async fn finish_automation_run<S: AutomationRunExitStore>(
    store: &S,
    task_run_id: &str,
    result: &ExecutionResult,
) {
    if let Err(e) = record_spec_check_phase_result(store, task_run_id, &result.steps).await {
        tracing::warn!(
            "Failed to write spec_check phase result for {}: {}",
            task_run_id,
            e
        );
    }

    if result.success {
        if let Err(e) = store.complete_task_run(task_run_id).await {
            tracing::warn!(
                "Failed to mark task_run {} as completed: {}",
                task_run_id,
                e
            );
        }
    } else {
        let error_msg = result
            .steps
            .iter()
            .find(|s| !s.success)
            .and_then(|s| s.error.as_deref())
            .unwrap_or("Unknown error");
        if let Err(e) = store.fail_task_run(task_run_id, error_msg).await {
            tracing::warn!("Failed to mark task_run {} as failed: {}", task_run_id, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step_executor::executor::{completed_step_result, CompletedStep};
    use crate::step_executor::executor_types::ExecutionStepConfig;
    use crate::step_executor::handlers::spec_check::matched_output_data;
    use qontinui_types::spec_check::{
        BridgeFingerprint, MatchOutcome, SpecCheckResult, SpecCheckSummary, ThresholdConfig,
    };
    use serde_json::{json, Value};
    use std::sync::Mutex;

    /// Records every write instead of touching a database.
    #[derive(Default)]
    struct RecordingStore {
        writes: Mutex<Vec<(String, u32, Value)>>,
    }

    #[async_trait]
    impl PhaseResultStore for RecordingStore {
        async fn store_phase_result(
            &self,
            task_run_id: &str,
            iteration: u32,
            result_json: &Value,
        ) -> Result<String, String> {
            self.writes.lock().expect("writes lock").push((
                task_run_id.to_string(),
                iteration,
                result_json.clone(),
            ));
            Ok("row-id".to_string())
        }
    }

    #[allow(clippy::useless_conversion)] // spec_content_hash: String or Option<String>
    fn spec_result(page_id: &str, outcome: MatchOutcome, rate: f32) -> SpecCheckResult {
        SpecCheckResult {
            result_schema_version: 1,
            snapshot_id: "snap-1".into(),
            snapshot_sha256: None,
            spec_content_hash: String::new().into(),
            spec_version: "1.0".into(),
            page_id: page_id.into(),
            state_results: vec![],
            summary: SpecCheckSummary {
                match_outcome: outcome,
                overall_match_rate: rate,
                severity_counts: Default::default(),
                recommended_state: None,
                recommendation_reason: None,
            },
            bridge_fingerprint: BridgeFingerprint {
                app_id: "qontinui-web".into(),
                app_version: None,
                route: None,
                bridge_version: None,
                snapshot_timestamp: String::new(),
                element_count: 0,
            },
            evaluated_at: String::new(),
            warnings: vec![],
            classification: ThresholdConfig::default().classify_match_rate(rate),
            thresholds_used: ThresholdConfig::default(),
        }
    }

    /// A step result built the way `execute_steps_with_log_sources` builds
    /// it — through the executor's own `completed_step_result`, so its
    /// `output_data` retention decision is the one under test.
    fn step_result(
        index: usize,
        step_type: &str,
        success: bool,
        output_data: Option<Value>,
    ) -> StepExecutionResult {
        let step = ExecutionStepConfig {
            id: Some(format!("step-{index}")),
            name: Some(format!("{step_type} {index}")),
            step_type: step_type.to_string(),
            ..Default::default()
        };
        completed_step_result(
            index,
            &step,
            format!("{step_type} {index}"),
            CompletedStep {
                success,
                error: (!success).then(|| "failed".to_string()),
                screenshot_path: None,
                output_data,
                started_at: String::new(),
                ended_at: String::new(),
                duration_ms: 10,
            },
        )
    }

    #[test]
    fn executor_keeps_output_data_only_for_spec_check_steps() {
        let payload = json!({"spec_check_status": "ok", "page_id": "p"});
        let kept = step_result(0, SPEC_CHECK_STEP_TYPE, true, Some(payload.clone()));
        assert_eq!(kept.output_data, Some(payload));

        let dropped = step_result(1, "ui_bridge", true, Some(json!({"body": "large"})));
        assert_eq!(dropped.output_data, None);
    }

    /// Coord's reader, restated: `spec_matcher_drift_watcher::extract_outcomes`
    /// (qontinui-coord) walks `result_json.step_results[].output_data`, keeps
    /// only `spec_check_status == "ok"`, and reads `page_id` plus
    /// `spec_check_result.summary.match_outcome`.
    fn coord_extract_outcomes(result_json: &Value) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let Some(steps) = result_json.get("step_results").and_then(|v| v.as_array()) else {
            return out;
        };
        for step in steps {
            let Some(od) = step.get("output_data") else {
                continue;
            };
            if od.get("spec_check_status").and_then(|v| v.as_str()) != Some("ok") {
                continue;
            }
            let Some(page_id) = od.get("page_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(outcome) = od
                .get("spec_check_result")
                .and_then(|r| r.get("summary"))
                .and_then(|s| s.get("match_outcome"))
                .and_then(|m| m.as_str())
            else {
                continue;
            };
            out.push((page_id.to_string(), outcome.to_string()));
        }
        out
    }

    /// Plan `2026-11-19-delete-the-runner-ai-workflow-loop-engine`, Phase 2
    /// Arming: a `spec_check` step writes the `workflow_verification_phase_results`
    /// row coord's drift watcher reads — once, at iteration 0, through the
    /// function the automation exit calls.
    #[tokio::test]
    async fn spec_check_writes_phase_result() {
        let full = spec_result("settings-general", MatchOutcome::FullMatch, 1.0);
        let partial = spec_result("active-runs", MatchOutcome::PartialMatch, 0.5);
        let steps = vec![
            step_result(0, "shell_command", true, Some(json!({"stdout": "ok"}))),
            step_result(
                1,
                SPEC_CHECK_STEP_TYPE,
                true,
                Some(matched_output_data("settings-general", &full, None)),
            ),
            step_result(
                2,
                SPEC_CHECK_STEP_TYPE,
                false,
                Some(matched_output_data("active-runs", &partial, None)),
            ),
            // The matcher never ran: present in the row, ignored by coord.
            step_result(
                3,
                SPEC_CHECK_STEP_TYPE,
                true,
                Some(json!({
                    "spec_check_status": "snapshot-unavailable",
                    "cause": "self-call-failed",
                    "page_id": "home",
                })),
            ),
        ];

        let store = RecordingStore::default();
        let written = record_spec_check_phase_result(&store, "task-run-1", &steps)
            .await
            .expect("write succeeds");
        assert_eq!(written.as_deref(), Some("row-id"));

        let writes = store.writes.lock().expect("writes lock");
        assert_eq!(writes.len(), 1, "exactly one row per automation run");
        let (task_run_id, iteration, result_json) = &writes[0];
        assert_eq!(task_run_id, "task-run-1");
        assert_eq!(*iteration, AUTOMATION_PHASE_RESULT_ITERATION);
        assert_eq!(*iteration, 0);

        // Coord's drift watcher reads exactly the matched spec_check steps.
        assert_eq!(
            coord_extract_outcomes(result_json),
            vec![
                ("settings-general".to_string(), "full_match".to_string()),
                ("active-runs".to_string(), "partial_match".to_string()),
            ]
        );

        // The runner's readers deserialize the row as a VerificationPhaseResult,
        // and the store's summary columns come from these top-level fields.
        let row: VerificationPhaseResult =
            serde_json::from_value(result_json.clone()).expect("row is a VerificationPhaseResult");
        assert_eq!(row.iteration, 0);
        assert_eq!(row.total_steps, 3, "only spec_check steps are in the row");
        assert!(row.step_results.iter().all(|s| s.step_type == "spec_check"));
        assert_eq!(row.passed_steps, 2);
        assert_eq!(row.failed_steps, 1);
        assert!(
            !row.all_passed,
            "a failed required spec_check fails the row"
        );
        assert_eq!(result_json["total_duration_ms"], json!(30));
    }

    #[tokio::test]
    async fn a_run_without_spec_check_steps_writes_no_row() {
        let steps = vec![step_result(0, "shell_command", true, None)];
        let store = RecordingStore::default();
        let written = record_spec_check_phase_result(&store, "task-run-2", &steps)
            .await
            .expect("no write is not an error");
        assert_eq!(written, None);
        assert!(store.writes.lock().expect("writes lock").is_empty());
    }

    /// Records the automation exit's writes, in order.
    #[derive(Default)]
    struct ExitRecordingStore {
        events: Mutex<Vec<String>>,
    }

    impl ExitRecordingStore {
        fn events(&self) -> Vec<String> {
            self.events.lock().expect("events lock").clone()
        }
    }

    #[async_trait]
    impl PhaseResultStore for ExitRecordingStore {
        async fn store_phase_result(
            &self,
            task_run_id: &str,
            iteration: u32,
            result_json: &Value,
        ) -> Result<String, String> {
            let pages: Vec<String> = result_json["step_results"]
                .as_array()
                .expect("step_results")
                .iter()
                .map(|s| {
                    s["output_data"]["page_id"]
                        .as_str()
                        .unwrap_or("")
                        .to_string()
                })
                .collect();
            self.events.lock().expect("events lock").push(format!(
                "phase_result {task_run_id} iteration={iteration} pages={pages:?}"
            ));
            Ok("row-id".to_string())
        }
    }

    #[async_trait]
    impl AutomationRunExitStore for ExitRecordingStore {
        async fn complete_task_run(&self, task_run_id: &str) -> Result<(), String> {
            self.events
                .lock()
                .expect("events lock")
                .push(format!("complete {task_run_id}"));
            Ok(())
        }

        async fn fail_task_run(
            &self,
            task_run_id: &str,
            error_message: &str,
        ) -> Result<(), String> {
            self.events
                .lock()
                .expect("events lock")
                .push(format!("fail {task_run_id}: {error_message}"));
            Ok(())
        }
    }

    fn execution_result(success: bool, steps: Vec<StepExecutionResult>) -> ExecutionResult {
        let successful_steps = steps.iter().filter(|s| s.success).count();
        ExecutionResult {
            success,
            total_steps: steps.len(),
            successful_steps,
            failed_steps: steps.len() - successful_steps,
            total_duration_ms: 0,
            steps,
            captured_logs: None,
            captured_runner_logs: None,
            verification_passed: None,
            loop_result: None,
            task_summary: None,
        }
    }

    /// Plan `2026-11-19-delete-the-runner-ai-workflow-loop-engine`, Phase 2
    /// Arming, through the automation exit itself: `finish_automation_run` is
    /// what `run_unified_workflow` and `execute_inline_workflow` call once
    /// their steps finish (pinned by
    /// `mcp::unified_workflows::tests::both_automation_exits_finish_through_finish_automation_run`).
    /// Deleting the `record_spec_check_phase_result` call from it drops the
    /// `phase_result` event and fails this test.
    #[tokio::test]
    async fn automation_exit_writes_spec_check_phase_result_then_completes_the_run() {
        let full = spec_result("settings-general", MatchOutcome::FullMatch, 1.0);
        let result = execution_result(
            true,
            vec![
                step_result(0, "shell_command", true, Some(json!({"stdout": "ok"}))),
                step_result(
                    1,
                    SPEC_CHECK_STEP_TYPE,
                    true,
                    Some(matched_output_data("settings-general", &full, None)),
                ),
            ],
        );

        let store = ExitRecordingStore::default();
        finish_automation_run(&store, "task-run-exit-1", &result).await;

        assert_eq!(
            store.events(),
            vec![
                "phase_result task-run-exit-1 iteration=0 pages=[\"settings-general\"]".to_string(),
                "complete task-run-exit-1".to_string(),
            ],
            "the phase-result row is written once, before the run is completed"
        );
    }

    /// A failed run still writes its `spec_check` row (the drift watcher
    /// wants the partial match precisely when the run failed), then fails the
    /// task run with the first failing step's error.
    #[tokio::test]
    async fn failed_automation_exit_still_writes_the_phase_result_then_fails_the_run() {
        let partial = spec_result("active-runs", MatchOutcome::PartialMatch, 0.5);
        let result = execution_result(
            false,
            vec![step_result(
                0,
                SPEC_CHECK_STEP_TYPE,
                false,
                Some(matched_output_data("active-runs", &partial, None)),
            )],
        );

        let store = ExitRecordingStore::default();
        finish_automation_run(&store, "task-run-exit-2", &result).await;

        assert_eq!(
            store.events(),
            vec![
                "phase_result task-run-exit-2 iteration=0 pages=[\"active-runs\"]".to_string(),
                "fail task-run-exit-2: failed".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn automation_exit_without_spec_check_steps_only_completes_the_run() {
        let result = execution_result(true, vec![step_result(0, "shell_command", true, None)]);
        let store = ExitRecordingStore::default();
        finish_automation_run(&store, "task-run-exit-3", &result).await;
        assert_eq!(store.events(), vec!["complete task-run-exit-3".to_string()]);
    }

    #[test]
    fn all_passed_needs_a_required_step_and_every_required_step_passing() {
        let ok = step_result(0, SPEC_CHECK_STEP_TYPE, true, None);
        let row = build_spec_check_phase_result(std::slice::from_ref(&ok)).expect("row");
        assert!(row.all_passed);

        let mut optional_fail = step_result(1, SPEC_CHECK_STEP_TYPE, false, None);
        optional_fail.required = Some(false);
        let row = build_spec_check_phase_result(&[ok.clone(), optional_fail.clone()]).expect("row");
        assert!(row.all_passed, "an optional failure does not fail the row");

        let row = build_spec_check_phase_result(&[optional_fail]).expect("row");
        assert!(!row.all_passed, "no required step ran, so nothing passed");
    }
}
