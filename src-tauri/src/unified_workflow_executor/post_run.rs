//! The AI work a finished run starts on its own, and the rule that a run
//! stopped at its cost limit starts none of it.

use std::sync::Arc;
use std::time::Duration;

use tauri::Manager;
use tracing::{debug, info, warn};

use super::loop_controller::LoopController;
use super::types::LoopConfig;
use crate::database::pg::PgDb;
use crate::doctor::DoctorHandle;

/// One kind of AI work started when a run ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PostRunLaunch {
    Summary,
    LlmJudges,
    ProjectReflection,
    WorkflowReflection,
    UiBridgeReflection,
    FollowUp,
    Fixer,
    MetaOptimizer,
    MemoryConsolidation,
    GeneratedWorkflow,
}

/// The facts about a finished run that decide what it launches.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FinishedRun {
    pub cost_stopped: bool,
    pub is_generation: bool,
    pub is_dev_mode: bool,
    pub overall_passed: bool,
    pub auto_run_generated: bool,
}

/// What to start, and what was due but is withheld because of a cost stop.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PostRunAiLaunches {
    pub start: Vec<PostRunLaunch>,
    pub withheld: Vec<PostRunLaunch>,
}

impl PostRunAiLaunches {
    pub fn starts(&self, launch: PostRunLaunch) -> bool {
        self.start.contains(&launch)
    }
}

/// A cost stop means the user's limit is spent, so nothing here may spend more
/// without being asked.
pub(crate) fn post_run_ai_launches(run: FinishedRun) -> PostRunAiLaunches {
    use PostRunLaunch::*;
    let failed_dev = run.is_dev_mode && !run.overall_passed;
    let due: Vec<_> = [
        (Summary, true),
        (LlmJudges, true),
        (ProjectReflection, !run.is_generation),
        (WorkflowReflection, run.is_dev_mode),
        (UiBridgeReflection, !run.is_dev_mode),
        (FollowUp, run.is_dev_mode),
        (Fixer, failed_dev),
        (MetaOptimizer, failed_dev),
        (MemoryConsolidation, true),
        (GeneratedWorkflow, run.auto_run_generated),
    ]
    .into_iter()
    .filter_map(|(launch, due)| due.then_some(launch))
    .collect();
    if run.cost_stopped {
        PostRunAiLaunches {
            start: Vec::new(),
            withheld: due,
        }
    } else {
        PostRunAiLaunches {
            start: due,
            withheld: Vec::new(),
        }
    }
}

/// Give a finished run its summary. A run stopped for cost gets a fixed text
/// that says so; any other run gets an AI summary, written in the background.
pub(crate) async fn summarize_run(
    pg: &PgDb,
    execution_id: &str,
    cost_stop: Option<&str>,
    doctor: Option<DoctorHandle>,
    model: Option<String>,
    provider: Option<String>,
) {
    if let Some(reason) = cost_stop {
        let text = format!(
            "The run stopped at its cost limit. {reason}. \
             No AI summary was made, because that would cost more."
        );
        // `goal_achieved` stays unset: a cost stop does not decide it.
        let now = chrono::Utc::now().to_rfc3339();
        if let Err(e) = pg
            .update_task_summary(execution_id, Some(&text), None, None, &now)
            .await
        {
            warn!(
                "Run {}: cannot store its cost-stop summary: {}",
                execution_id, e
            );
        }
        return;
    }
    let id = execution_id.to_string();
    tokio::spawn(async move {
        match crate::summary_generator::generate_task_summary_async(
            id.clone(),
            doctor,
            model,
            provider,
        )
        .await
        {
            Ok(result) => info!(
                "Summary generated for {}: goal_achieved={}",
                id, result.goal_achieved
            ),
            Err(e) => warn!("Summary generation failed for {}: {}", id, e),
        }
    });
}

impl LoopController {
    /// Start one follow-on workflow of a finished run, in the background.
    /// [`PostRunLaunch::Summary`] and [`PostRunLaunch::LlmJudges`] need values
    /// only the run has, so their own steps start them.
    pub(super) fn start_post_run_launch(&self, launch: PostRunLaunch, config: &LoopConfig) {
        let source = config.execution_id.clone();
        match launch {
            PostRunLaunch::Summary | PostRunLaunch::LlmJudges => {}
            PostRunLaunch::ProjectReflection => {
                let deps = self.reflection_deps();
                launch_after(5, "project reflection", source, move |id| {
                    crate::reflection::trigger::launch_project_reflection(deps, id)
                });
            }
            PostRunLaunch::WorkflowReflection => {
                let deps = self.reflection_deps();
                launch_after(10, "reflection", source, move |id| {
                    crate::reflection::trigger::launch_reflection(deps, id)
                });
            }
            PostRunLaunch::UiBridgeReflection => {
                let deps = self.reflection_deps();
                launch_after(15, "UI Bridge reflection", source, move |id| {
                    crate::reflection::trigger::launch_ui_bridge_reflection(deps, id)
                });
            }
            // After the reflections, which it reads.
            PostRunLaunch::FollowUp => {
                let deps = crate::follow_up::trigger::FollowUpDeps {
                    app_state: self.app_state.clone(),
                    config_storage: self.config_storage.clone(),
                    app_handle: self.app_handle.clone(),
                    pid_tracker: self.pid_tracker.clone(),
                    session_manager: self.session_manager(),
                };
                launch_after(20, "follow-up", source, move |id| {
                    crate::follow_up::trigger::launch_follow_up(deps, id)
                });
            }
            PostRunLaunch::Fixer => {
                let deps = crate::fixer::trigger::FixerDeps {
                    app_state: self.app_state.clone(),
                    config_storage: self.config_storage.clone(),
                    app_handle: self.app_handle.clone(),
                    pid_tracker: self.pid_tracker.clone(),
                    session_manager: self.session_manager(),
                };
                let launched = crate::fixer::trigger::launch_fixer(deps, source.clone());
                log_launch("fixer", &source, launched);
            }
            PostRunLaunch::MetaOptimizer => {
                let deps = crate::meta_optimizer::types::MetaOptimizerDeps {
                    app_state: self.app_state.clone(),
                    config_storage: self.config_storage.clone(),
                    app_handle: self.app_handle.clone(),
                    pid_tracker: self.pid_tracker.clone(),
                    session_manager: self.session_manager(),
                };
                match crate::meta_optimizer::trigger::check_and_launch_optimizers(deps, source) {
                    Ok(ids) => {
                        for id in &ids {
                            info!("Launched meta-optimizer {}", id);
                        }
                    }
                    Err(e) => warn!("Meta-optimizer trigger failed: {}", e),
                }
            }
            PostRunLaunch::MemoryConsolidation => {
                tokio::spawn(consolidate_memory(self.app_state.pg_db.clone()));
            }
            PostRunLaunch::GeneratedWorkflow => {
                let deps = super::auto_run::AutoRunDeps {
                    app_state: self.app_state.clone(),
                    config_storage: self.config_storage.clone(),
                    app_handle: self.app_handle.clone(),
                    pid_tracker: self.pid_tracker.clone(),
                };
                launch_after(3, "generated workflow", source, move |id| {
                    super::auto_run::launch_generated_workflow(deps, &id)
                });
            }
        }
    }

    fn session_manager(&self) -> Option<Arc<crate::claude_session::SessionManager>> {
        self.app_handle
            .try_state::<Arc<crate::claude_session::SessionManager>>()
            .map(|s| s.inner().clone())
    }

    fn reflection_deps(&self) -> crate::reflection::trigger::ReflectionDeps {
        crate::reflection::trigger::ReflectionDeps {
            app_state: self.app_state.clone(),
            config_storage: self.config_storage.clone(),
            app_handle: self.app_handle.clone(),
            pid_tracker: self.pid_tracker.clone(),
            session_manager: self.session_manager(),
        }
    }
}

fn launch_after(
    delay_secs: u64,
    what: &'static str,
    source: String,
    launch: impl FnOnce(String) -> Result<String, String> + Send + 'static,
) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
        let launched = launch(source.clone());
        log_launch(what, &source, launched);
    });
}

fn log_launch(what: &str, source: &str, launched: Result<String, String>) {
    match launched {
        Ok(id) if id == "skipped" => debug!("Skipped {} for {}", what, source),
        Ok(id) => info!("Launched {} {} for completed run {}", what, id, source),
        Err(e) => warn!("Failed to launch {} for {}: {}", what, source, e),
    }
}

async fn consolidate_memory(pg: Arc<PgDb>) {
    use crate::memory::consolidation;
    let settings = crate::settings::load_settings();
    let config: consolidation::ConsolidationConfig = (&settings.memory_consolidation).into();
    if !consolidation::can_run_consolidation(&pg, config.cooldown_hours).await {
        return;
    }
    let pending = pg
        .get_observations_for_consolidation(1)
        .await
        .map(|obs| obs.len())
        .unwrap_or(0);
    if pending == 0 {
        return;
    }
    info!("Triggering background memory consolidation");
    match consolidation::run_consolidation(&pg, &config).await {
        Ok(stats) => info!(
            "Memory consolidation complete: {} models created, {} archived",
            stats.models_created, stats.observations_archived
        ),
        Err(e) => warn!("Memory consolidation failed: {}", e),
    }
}

#[cfg(test)]
mod tests {
    use super::PostRunLaunch::*;
    use super::*;
    use crate::unified_workflow_executor::session_spend::test_support::TestRun;

    fn finished(is_generation: bool, is_dev_mode: bool, overall_passed: bool) -> FinishedRun {
        FinishedRun {
            cost_stopped: false,
            is_generation,
            is_dev_mode,
            overall_passed,
            auto_run_generated: false,
        }
    }

    #[test]
    fn each_kind_of_run_starts_its_own_follow_on_work() {
        let production = vec![
            Summary,
            LlmJudges,
            ProjectReflection,
            UiBridgeReflection,
            MemoryConsolidation,
        ];
        let production_generation =
            vec![Summary, LlmJudges, UiBridgeReflection, MemoryConsolidation];
        let dev_passed = vec![
            Summary,
            LlmJudges,
            ProjectReflection,
            WorkflowReflection,
            FollowUp,
            MemoryConsolidation,
        ];
        let dev_failed = vec![
            Summary,
            LlmJudges,
            ProjectReflection,
            WorkflowReflection,
            FollowUp,
            Fixer,
            MetaOptimizer,
            MemoryConsolidation,
        ];
        let without = |launches: &[PostRunLaunch], gone: PostRunLaunch| -> Vec<PostRunLaunch> {
            launches.iter().copied().filter(|l| *l != gone).collect()
        };
        for (run, expected) in [
            (finished(false, false, true), production.clone()),
            (finished(false, false, false), production),
            (finished(true, false, true), production_generation.clone()),
            (finished(true, false, false), production_generation),
            (finished(false, true, true), dev_passed.clone()),
            (
                finished(true, true, true),
                without(&dev_passed, ProjectReflection),
            ),
            (finished(false, true, false), dev_failed.clone()),
            (
                finished(true, true, false),
                without(&dev_failed, ProjectReflection),
            ),
        ] {
            for auto_run_generated in [false, true] {
                let run = FinishedRun {
                    auto_run_generated,
                    ..run
                };
                let mut expected = expected.clone();
                if auto_run_generated {
                    expected.push(GeneratedWorkflow);
                }
                let launches = post_run_ai_launches(run);
                assert_eq!(launches.start, expected, "{run:?}");
                assert_eq!(launches.withheld, vec![], "{run:?}");

                let stopped = post_run_ai_launches(FinishedRun {
                    cost_stopped: true,
                    ..run
                });
                assert_eq!(stopped.start, vec![], "{run:?}");
                assert_eq!(stopped.withheld, expected, "{run:?}");
            }
        }
    }

    /// The launchers are reachable only through the list above.
    #[test]
    fn the_run_loop_starts_no_post_run_ai_work_directly() {
        let source = include_str!("loop_controller.rs");
        for call in [
            "launch_project_reflection(",
            "launch_reflection(",
            "launch_ui_bridge_reflection(",
            "launch_follow_up(",
            "launch_fixer(",
            "check_and_launch_optimizers(",
            "run_consolidation(",
            "launch_generated_workflow(",
            "generate_task_summary_async(",
        ] {
            assert!(!source.contains(call), "loop_controller.rs calls {call}");
        }
    }

    #[tokio::test]
    async fn a_cost_stop_stores_a_fixed_summary_with_no_goal_verdict() {
        let run = TestRun::new(5.0).await;
        summarize_run(
            &run.pg,
            &run.id,
            Some("Stage 2: over budget"),
            None,
            None,
            None,
        )
        .await;
        let conn = run.pg.pool().get().await.expect("PG pool");
        let row = conn
            .query_one(
                "SELECT summary, goal_achieved FROM task_runs WHERE id = $1",
                &[&run.id],
            )
            .await
            .expect("read run");
        let summary: Option<String> = row.try_get("summary").expect("summary");
        let summary = summary.expect("a summary is stored");
        assert!(summary.contains("cost limit"), "{summary}");
        assert!(summary.contains("Stage 2: over budget"), "{summary}");
        assert_eq!(
            row.try_get::<_, Option<bool>>("goal_achieved")
                .expect("goal_achieved"),
            None
        );
    }
}
