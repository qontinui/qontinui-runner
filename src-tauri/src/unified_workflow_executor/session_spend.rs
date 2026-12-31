//! The one place a workflow phase accounts for a paid AI call.
//!
//! [`SpendAccount::record`] writes the durable `phase_token_usage` row, charges
//! the run's budget, consults the cost circuit breaker and answers what the
//! call cost and whether the run must stop. The setup, agentic and completion
//! phases account for every AI call here, failed ones included: a session that
//! ended badly was still billed. Brain calls and the step handlers' AI
//! evaluations do not come through here and are not recorded.

use tracing::{error, info, warn};

use super::phase_helpers::resolve_phase_cost;
use super::phases::agentic::budget_stop_decision;
use crate::cost_management::budget::BudgetResult;
use crate::cost_management::circuit_breaker::CircuitBreakerResult;
use crate::cost_management::RunCostTrackers;
use crate::database::pg::PgDb;
use crate::event_system::EventBroadcaster;
use crate::unified_ai_session::AiSessionResult;

/// The model a call is charged as when nothing says which one ran. It feeds
/// the budget only, so the cap does not go blind; the ledger keeps NULL.
const FALLBACK_CHARGE_MODEL: &str = "claude-sonnet-4-20250514";

/// What a provider said about one call. `None` is "not reported".
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CallUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub reported_cost_usd: Option<f64>,
    /// The model the provider says ran.
    pub main_model: Option<String>,
    /// The usage may cover several model calls: a CLI process, or a call that
    /// was retried.
    pub several_calls: bool,
}

impl CallUsage {
    /// Whether the call is known to have used anything worth a ledger row.
    fn is_billed(&self) -> bool {
        [
            self.input_tokens,
            self.output_tokens,
            self.cache_creation_tokens,
            self.cache_read_tokens,
        ]
        .iter()
        .any(|t| t.unwrap_or(0) > 0)
            || self
                .reported_cost_usd
                .is_some_and(|c| c.is_finite() && c > 0.0)
    }
}

impl From<&crate::ai_provider::AiResponse> for CallUsage {
    fn from(response: &crate::ai_provider::AiResponse) -> Self {
        Self {
            input_tokens: response.input_tokens,
            output_tokens: response.output_tokens,
            cache_creation_tokens: response.cache_creation_tokens,
            cache_read_tokens: response.cache_read_tokens,
            reported_cost_usd: response.reported_cost_usd,
            main_model: response.main_model.clone(),
            several_calls: response.several_calls,
        }
    }
}

impl From<&AiSessionResult> for CallUsage {
    fn from(result: &AiSessionResult) -> Self {
        Self {
            input_tokens: result.input_tokens,
            output_tokens: result.output_tokens,
            cache_creation_tokens: result.cache_creation_tokens,
            cache_read_tokens: result.cache_read_tokens,
            reported_cost_usd: result.reported_cost_usd,
            main_model: result.main_model.clone(),
            several_calls: false,
        }
    }
}

/// What one or more calls used and cost, as the ledger has it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SessionSpend {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Sum of the calls whose cost is known; `None` when none is.
    pub cost_usd: Option<f64>,
}

impl SessionSpend {
    /// Input tokens, output tokens and cost for an agent trace, whose columns
    /// cannot hold "unknown": an unknown value is written as 0, and an unknown
    /// cost is logged.
    pub fn for_trace(&self, agent: &str) -> (u64, u64, f64) {
        let (input, output) = (
            self.input_tokens.unwrap_or(0),
            self.output_tokens.unwrap_or(0),
        );
        if self.cost_usd.is_none() && input + output > 0 {
            warn!("Trace of {}: cost unknown, stored as 0", agent);
        }
        (input, output, self.cost_usd.unwrap_or(0.0))
    }

    pub fn add(&mut self, other: SessionSpend) {
        fn plus<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a + b),
                (a, b) => a.or(b),
            }
        }
        self.input_tokens = plus(self.input_tokens, other.input_tokens);
        self.output_tokens = plus(self.output_tokens, other.output_tokens);
        self.cost_usd = plus(self.cost_usd, other.cost_usd);
    }
}

/// How the circuit breaker treats a call's cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpendKind {
    /// One model call: the breaker's per-call limit and cache check apply.
    SingleCall,
    /// A whole multi-turn session: only the budget bounds its cost. A breaker
    /// tripped elsewhere still stops the run.
    Session,
}

impl SpendKind {
    /// The kind of a response-mode call.
    pub(super) fn of_response(usage: &CallUsage) -> Self {
        if usage.several_calls {
            Self::Session
        } else {
            Self::SingleCall
        }
    }
}

/// One paid call and where it belongs.
pub(super) struct PaidCall<'a> {
    pub execution_id: &'a str,
    /// Ledger and budget phase.
    pub phase: &'a str,
    pub stage_index: Option<u32>,
    pub iteration: Option<u32>,
    pub kind: SpendKind,
    /// The model this call was explicitly given.
    pub step_model: Option<&'a str>,
    /// The phase's configured model; read when neither the call nor the
    /// provider names one.
    pub phase_model: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub target_app: Option<&'a str>,
}

/// What accounting for a call answered.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Accounted {
    pub spend: SessionSpend,
    /// Why the run must stop, when it must.
    pub stop: Option<String>,
}

/// One finished AI session.
pub(super) struct SessionAttempt {
    pub result: AiSessionResult,
    pub duration_ms: u64,
}

/// What [`SpendAccount::settle_session`] ended with.
pub(super) struct SettledSession {
    /// The attempt that stands.
    pub attempt: SessionAttempt,
    /// Every attempt's spend, and why the run must stop, when it must.
    pub accounted: Accounted,
}

/// Where a run's spend is accounted.
pub(super) struct SpendAccount<'a> {
    pub pg: &'a PgDb,
    pub trackers: Option<&'a RunCostTrackers>,
    /// `None` when nobody listens (tests).
    pub broadcaster: Option<&'a EventBroadcaster>,
}

impl SpendAccount<'_> {
    /// Account for `call`. The ledger row is readable when this returns; a
    /// failed write is logged and does not fail the call, and the budget is
    /// charged either way.
    pub(super) async fn record(
        &self,
        call: &PaidCall<'_>,
        usage: &CallUsage,
        duration_ms: u64,
    ) -> Accounted {
        // What ran wins over what was asked for, where the provider call says
        // what ran: a request can name an alias, and a fallback runs another
        // model.
        let model = usage
            .main_model
            .as_deref()
            .or(call.step_model)
            .or(call.phase_model);
        let cache_creation = usage.cache_creation_tokens.unwrap_or(0);
        let cache_read = usage.cache_read_tokens.unwrap_or(0);
        let cost = resolve_phase_cost(
            usage.reported_cost_usd,
            model,
            usage.input_tokens,
            usage.output_tokens,
            cache_creation,
            cache_read,
        );
        let input = usage.input_tokens.unwrap_or(0);
        let output = usage.output_tokens.unwrap_or(0);

        if usage.is_billed() {
            info!(
                task = call.execution_id,
                phase = call.phase,
                input,
                output,
                cache_creation,
                cache_read,
                cost_cents = cost.cents,
                cost_microusd = ?cost.microusd,
                cost_source = ?cost.source,
                app = ?call.target_app,
                "Recording phase token usage"
            );
            if let Err(e) = self
                .pg
                .create_phase_token_usage_with_cache(
                    call.execution_id,
                    call.phase,
                    call.stage_index,
                    call.iteration,
                    model,
                    call.provider,
                    input,
                    output,
                    cost,
                    Some(duration_ms),
                    cache_creation,
                    cache_read,
                    call.target_app,
                    None,
                )
                .await
            {
                warn!("PG token usage write failed: {}", e);
            }
        }

        let known_cost = cost.microusd.map(|m| m as f64 / 1_000_000.0);
        // Tokens with no model to price them by: charge a labelled estimate.
        let charge = known_cost.or_else(|| {
            let (input, output) = (usage.input_tokens?, usage.output_tokens?);
            let estimate = crate::ai_pricing::calculate_cost_usd_with_cache(
                input,
                output,
                cache_creation,
                cache_read,
                FALLBACK_CHARGE_MODEL,
            );
            warn!(
                "{} call names no model: the ledger keeps its cost unknown, the budget is charged \
                 ${:.4} as if it ran on {}",
                call.phase, estimate, FALLBACK_CHARGE_MODEL
            );
            Some(estimate)
        });

        let stop = self.charge(call, usage, charge);
        Accounted {
            spend: SessionSpend {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cost_usd: known_cost,
            },
            stop,
        }
    }

    /// Account for a finished session. When it was a failed `--resume`, run
    /// `fresh` in its place and account for that too: the failed attempt is a
    /// process of its own and was billed. `fresh` is not started when the failed
    /// attempt already reached a cost limit.
    pub(super) async fn settle_session<F, Fut>(
        &self,
        call: &PaidCall<'_>,
        first: SessionAttempt,
        is_resume: bool,
        fresh: F,
    ) -> SettledSession
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = SessionAttempt>,
    {
        let mut attempt = first;
        let mut accounted = self
            .record(call, &CallUsage::from(&attempt.result), attempt.duration_ms)
            .await;
        if is_resume && !attempt.result.success && accounted.stop.is_none() {
            attempt = fresh().await;
            let failed_resume = accounted.spend;
            accounted = self
                .record(call, &CallUsage::from(&attempt.result), attempt.duration_ms)
                .await;
            accounted.spend.add(failed_resume);
        }
        SettledSession { attempt, accounted }
    }

    /// Why the run may start no more AI work; see
    /// [`RunCostTrackers::limit_reason`].
    pub fn limit_reason(&self) -> Option<String> {
        self.trackers.and_then(RunCostTrackers::limit_reason)
    }

    /// Emit the realtime cost event, charge the budget and run the breaker and
    /// anomaly checks. An UNKNOWN cost (`None`) is never charged as $0.
    fn charge(
        &self,
        call: &PaidCall<'_>,
        usage: &CallUsage,
        charge: Option<f64>,
    ) -> Option<String> {
        let input = usage.input_tokens.unwrap_or(0);
        let output = usage.output_tokens.unwrap_or(0);
        let cache_creation = usage.cache_creation_tokens.unwrap_or(0);
        let cache_read = usage.cache_read_tokens.unwrap_or(0);
        if charge.is_none() {
            warn!(
                "{} call (iteration {:?}): no reported cost and no token counts, so its cost is \
                 UNKNOWN and not charged to the budget",
                call.phase, call.iteration
            );
        }

        let budget = self
            .trackers
            .zip(charge)
            .map(|(t, c)| t.budget.record(call.phase, input + output, c));
        // After the charge, so the total it shows includes this call.
        if let Some(broadcaster) = self.broadcaster {
            broadcaster.cost_update(
                call.execution_id,
                call.phase,
                call.iteration,
                input,
                output,
                cache_creation,
                cache_read,
                // The event has no "unknown"; 0 is a display value only.
                charge.unwrap_or(0.0),
                self.trackers
                    .map(|t| t.budget.snapshot().total_cost_usd)
                    .unwrap_or(0.0),
            );
        }
        let trackers = self.trackers?;
        if let Some(BudgetResult::Warning {
            remaining_fraction,
            ref message,
        }) = budget
        {
            warn!(
                "Budget warning ({}% remaining): {}",
                (remaining_fraction * 100.0) as u32,
                message
            );
            if let Some(broadcaster) = self.broadcaster {
                let snapshot = trackers.budget.snapshot();
                broadcaster.budget_warning(
                    call.execution_id,
                    remaining_fraction,
                    snapshot.total_cost_usd,
                    snapshot.max_cost_usd,
                    message,
                );
            }
        }

        // Only the total and the agentic share are limits of the run; see
        // `RunCostTrackers::limit_reason`.
        let ends_the_run = |result: &&BudgetResult| match result {
            BudgetResult::Exceeded { phase, .. }
                if phase != "total" && phase != "agentic" && !trackers.budget.is_exhausted() =>
            {
                warn!("The {} phase is over its share of the budget", phase);
                false
            }
            _ => true,
        };
        let breaker = &trackers.circuit_breaker;
        let stop = budget_stop_decision(budget.as_ref().filter(ends_the_run), || match call.kind {
            SpendKind::Session => breaker.check_tripped(),
            // With an unknown cost, 0.0 only consults the tripped flag.
            SpendKind::SingleCall => match breaker.check_single_call(charge.unwrap_or(0.0)) {
                tripped @ CircuitBreakerResult::Tripped(_) => tripped,
                _ => breaker.record_cache_metrics(cache_creation, cache_read),
            },
        });
        // A call of unknown cost charges nothing, but the run may be at its limit.
        let stop = stop.or_else(|| match charge {
            None => trackers.limit_reason(),
            Some(_) => None,
        });
        if let Some(reason) = &stop {
            error!("{} call reached a cost limit: {}", call.phase, reason);
            return stop;
        }

        // Only over known costs, so an unknown one does not drag the baseline.
        if let (Some(cost), Ok(mut detector)) = (charge, trackers.anomaly_detector.lock()) {
            if let Some(anomaly) = detector.check(cost) {
                warn!(
                    "Cost anomaly detected: ${:.4} (z-score: {:.2})",
                    anomaly.cost_usd, anomaly.z_score
                );
                if let Some(broadcaster) = self.broadcaster {
                    broadcaster.cost_anomaly(
                        call.execution_id,
                        anomaly.cost_usd,
                        anomaly.mean,
                        anomaly.std_dev,
                        anomaly.z_score,
                    );
                }
            }
            detector.update(cost);
        }
        None
    }
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;
    use crate::cost_management::budget::{PriorConsumption, TokenBudget};

    /// A stored ledger row.
    #[derive(Debug)]
    pub(in crate::unified_workflow_executor) struct Row {
        pub phase: String,
        pub model_used: Option<String>,
        pub cost_microusd: Option<i64>,
        pub cost_source: Option<String>,
    }

    /// A task run in the embedded database with its own cost trackers.
    pub(in crate::unified_workflow_executor) struct TestRun {
        pub pg: std::sync::Arc<PgDb>,
        pub id: String,
        pub trackers: RunCostTrackers,
    }

    impl TestRun {
        /// The agentic phase may spend all of `max_cost_usd`.
        pub(in crate::unified_workflow_executor) async fn new(max_cost_usd: f64) -> Self {
            let pg = PgDb::new_for_test().await;
            let id = format!("spend-{}", uuid::Uuid::new_v4());
            let conn = pg.pool().get().await.expect("PG pool");
            conn.execute(
                "INSERT INTO task_runs (id, task_name) VALUES ($1, 'session spend test')",
                &[&id],
            )
            .await
            .expect("insert task_run fixture");
            drop(conn);
            let budget = TokenBudget {
                max_cost_per_run_usd: max_cost_usd,
                max_tokens_per_run: u64::MAX,
                phase_budgets: Default::default(),
            };
            Self {
                pg,
                id,
                trackers: RunCostTrackers::seeded(budget, PriorConsumption::default()),
            }
        }

        pub(in crate::unified_workflow_executor) fn account(&self) -> SpendAccount<'_> {
            SpendAccount {
                pg: &self.pg,
                trackers: Some(&self.trackers),
                broadcaster: None,
            }
        }

        pub(in crate::unified_workflow_executor) fn call(&self, kind: SpendKind) -> PaidCall<'_> {
            PaidCall {
                execution_id: &self.id,
                phase: "agentic",
                stage_index: None,
                iteration: Some(1),
                kind,
                step_model: None,
                phase_model: None,
                provider: None,
                target_app: None,
            }
        }

        pub(in crate::unified_workflow_executor) async fn rows(&self) -> Vec<Row> {
            let conn = self.pg.pool().get().await.expect("PG pool");
            conn.query(
                "SELECT phase, model_used, cost_microusd, cost_source \
                 FROM phase_token_usage WHERE task_run_id = $1",
                &[&self.id],
            )
            .await
            .expect("read ledger")
            .iter()
            .map(|r| Row {
                phase: r.try_get("phase").expect("phase"),
                model_used: r.try_get("model_used").expect("model_used"),
                cost_microusd: r.try_get("cost_microusd").expect("cost_microusd"),
                cost_source: r.try_get("cost_source").expect("cost_source"),
            })
            .collect()
        }

        pub(in crate::unified_workflow_executor) fn charged_usd(&self) -> f64 {
            self.trackers.budget.snapshot().total_cost_usd
        }
    }

    pub(in crate::unified_workflow_executor) fn reported(cost_usd: f64) -> CallUsage {
        CallUsage {
            input_tokens: Some(10),
            output_tokens: Some(20),
            reported_cost_usd: Some(cost_usd),
            ..CallUsage::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{reported, TestRun};
    use super::*;
    use crate::cost_management::budget::{PriorConsumption, TokenBudget};

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn attempt(success: bool, cost_usd: f64) -> SessionAttempt {
        SessionAttempt {
            result: AiSessionResult {
                success,
                output: "text".to_string(),
                duration_ms: 5,
                injected_steps: Vec::new(),
                error: String::new(),
                input_tokens: Some(10),
                output_tokens: Some(20),
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reported_cost_usd: Some(cost_usd),
                main_model: None,
                tools_used: Vec::new(),
                tools_rejected: Vec::new(),
            },
            duration_ms: 5,
        }
    }

    #[tokio::test]
    async fn a_reported_cost_is_stored_and_charged_and_readable_at_once() {
        let run = TestRun::new(5.0).await;
        let accounted = run
            .account()
            .record(&run.call(SpendKind::Session), &reported(0.0123), 5)
            .await;
        assert_eq!(accounted.stop, None);
        assert_eq!(
            accounted.spend,
            SessionSpend {
                input_tokens: Some(10),
                output_tokens: Some(20),
                cost_usd: Some(0.0123),
            }
        );
        let rows = run.rows().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cost_microusd, Some(12_300));
        assert_eq!(rows[0].cost_source.as_deref(), Some("reported"));
        assert!(close(run.charged_usd(), 0.0123));
    }

    #[tokio::test]
    async fn an_unreported_cost_is_estimated_with_the_model_that_ran() {
        let run = TestRun::new(50.0).await;
        let usage = CallUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(0),
            main_model: Some("claude-sonnet-4-20250514".to_string()),
            ..CallUsage::default()
        };
        let mut call = run.call(SpendKind::Session);
        call.phase_model = Some("claude-opus-4-20250514");
        run.account().record(&call, &usage, 5).await;
        let rows = run.rows().await;
        // Sonnet 4 list price: $3 per million input tokens.
        assert_eq!(rows[0].cost_microusd, Some(3_000_000));
        assert_eq!(rows[0].cost_source.as_deref(), Some("estimated"));
        assert_eq!(
            rows[0].model_used.as_deref(),
            Some("claude-sonnet-4-20250514")
        );
    }

    #[tokio::test]
    async fn a_call_with_no_known_model_stores_no_cost_but_still_charges_the_budget() {
        let run = TestRun::new(50.0).await;
        let usage = CallUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(0),
            ..CallUsage::default()
        };
        let accounted = run
            .account()
            .record(&run.call(SpendKind::Session), &usage, 5)
            .await;
        let rows = run.rows().await;
        assert_eq!(rows[0].cost_microusd, None);
        assert_eq!(rows[0].cost_source, None);
        assert_eq!(accounted.spend.cost_usd, None);
        assert!(close(run.charged_usd(), 3.0));
    }

    #[tokio::test]
    async fn a_reported_cost_without_tokens_still_writes_a_row() {
        let run = TestRun::new(5.0).await;
        let usage = CallUsage {
            reported_cost_usd: Some(0.02),
            ..CallUsage::default()
        };
        run.account()
            .record(&run.call(SpendKind::Session), &usage, 5)
            .await;
        let rows = run.rows().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cost_microusd, Some(20_000));
    }

    #[tokio::test]
    async fn a_call_that_reported_nothing_writes_no_row_and_charges_nothing() {
        let run = TestRun::new(5.0).await;
        run.account()
            .record(&run.call(SpendKind::SingleCall), &CallUsage::default(), 5)
            .await;
        assert!(run.rows().await.is_empty());
        assert!(close(run.charged_usd(), 0.0));
    }

    #[tokio::test]
    async fn the_per_call_limit_stops_a_single_call_but_not_a_session() {
        let run = TestRun::new(50.0).await;
        let session = run
            .account()
            .record(&run.call(SpendKind::Session), &reported(3.0), 5)
            .await;
        assert_eq!(session.stop, None);
        let single = run
            .account()
            .record(&run.call(SpendKind::SingleCall), &reported(3.0), 5)
            .await;
        assert!(single.stop.is_some());
    }

    #[tokio::test]
    async fn a_row_carries_the_phase_of_its_call() {
        let run = TestRun::new(5.0).await;
        for phase in ["setup", "completion"] {
            let mut call = run.call(SpendKind::Session);
            call.phase = phase;
            run.account().record(&call, &reported(0.01), 5).await;
        }
        let mut phases: Vec<String> = run.rows().await.into_iter().map(|r| r.phase).collect();
        phases.sort();
        assert_eq!(phases, ["completion", "setup"]);
    }

    #[test]
    fn a_reply_that_may_cover_several_calls_is_a_session() {
        let api = CallUsage {
            input_tokens: Some(10),
            output_tokens: Some(20),
            ..CallUsage::default()
        };
        assert_eq!(SpendKind::of_response(&api), SpendKind::SingleCall);
        let cli = CallUsage {
            several_calls: true,
            ..api
        };
        assert_eq!(SpendKind::of_response(&cli), SpendKind::Session);
    }

    #[tokio::test]
    async fn the_model_that_ran_wins_over_the_one_asked_for() {
        let run = TestRun::new(5.0).await;
        let mut call = run.call(SpendKind::Session);
        call.step_model = Some("haiku");
        let usage = CallUsage {
            main_model: Some("claude-sonnet-4-20250514".to_string()),
            ..reported(0.01)
        };
        run.account().record(&call, &usage, 5).await;
        assert_eq!(
            run.rows().await[0].model_used.as_deref(),
            Some("claude-sonnet-4-20250514")
        );
    }

    #[tokio::test]
    async fn only_the_agentic_share_and_the_total_stop_a_run() {
        let mut run = TestRun::new(1.0).await;
        let budget = TokenBudget {
            max_cost_per_run_usd: 1.0,
            max_tokens_per_run: u64::MAX,
            phase_budgets: [("setup".to_string(), 0.05), ("agentic".to_string(), 0.5)].into(),
        };
        run.trackers = RunCostTrackers::seeded(budget, PriorConsumption::default());
        for (phase, cost, stops) in [
            ("setup", 0.1, false),
            ("agentic", 0.4, false),
            ("agentic", 0.2, true),
            // Over its share again, and now over the total too.
            ("setup", 0.5, true),
        ] {
            let mut call = run.call(SpendKind::Session);
            call.phase = phase;
            let stop = run.account().record(&call, &reported(cost), 5).await.stop;
            assert_eq!(stop.is_some(), stops, "{phase} {cost}");
        }
    }

    #[tokio::test]
    async fn a_failed_resume_and_its_retry_are_both_billed() {
        let run = TestRun::new(5.0).await;
        let settled = run
            .account()
            .settle_session(
                &run.call(SpendKind::Session),
                attempt(false, 0.25),
                true,
                || async { attempt(true, 0.5) },
            )
            .await;
        assert!(settled.attempt.result.success);
        assert_eq!(settled.accounted.stop, None);
        assert_eq!(settled.accounted.spend.cost_usd, Some(0.75));
        assert_eq!(settled.accounted.spend.input_tokens, Some(20));
        assert_eq!(run.rows().await.len(), 2);
        assert!(close(run.charged_usd(), 0.75));
    }

    #[tokio::test]
    async fn a_failed_resume_that_reaches_the_cap_is_not_retried() {
        let run = TestRun::new(1.0).await;
        let mut started = false;
        let settled = run
            .account()
            .settle_session(
                &run.call(SpendKind::Session),
                attempt(false, 1.5),
                true,
                || {
                    started = true;
                    async { attempt(true, 0.5) }
                },
            )
            .await;
        assert!(settled.accounted.stop.is_some());
        assert_eq!(settled.accounted.spend.cost_usd, Some(1.5));
        assert_eq!(run.rows().await.len(), 1);
        assert!(!started, "the fresh session must not start");
    }

    #[tokio::test]
    async fn a_failed_session_that_was_not_a_resume_is_not_retried() {
        let run = TestRun::new(5.0).await;
        let settled = run
            .account()
            .settle_session(
                &run.call(SpendKind::Session),
                attempt(false, 0.25),
                false,
                || async { attempt(true, 0.5) },
            )
            .await;
        assert!(!settled.attempt.result.success);
        assert_eq!(run.rows().await.len(), 1);
    }

    #[tokio::test]
    async fn agents_that_share_an_iteration_each_trace_their_own_cost() {
        let run = TestRun::new(5.0).await;
        let account = run.account();
        let call = run.call(SpendKind::Session);
        let (first_usage, second_usage) = (reported(0.5), reported(0.25));
        let (first, second) = tokio::join!(
            account.record(&call, &first_usage, 1),
            account.record(&call, &second_usage, 1),
        );
        assert_eq!(first.spend.for_trace("a"), (10, 20, 0.5));
        assert_eq!(second.spend.for_trace("b"), (10, 20, 0.25));
    }

    #[test]
    fn an_unknown_cost_does_not_erase_or_invent_a_known_one() {
        let known = SessionSpend {
            input_tokens: Some(1),
            output_tokens: None,
            cost_usd: Some(0.5),
        };
        let mut sum = SessionSpend::default();
        sum.add(SessionSpend::default());
        assert_eq!(sum.cost_usd, None);
        sum.add(known);
        sum.add(SessionSpend::default());
        assert_eq!(sum, known);
    }
}
