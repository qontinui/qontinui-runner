//! AND-conjunct policy DSL evaluator (Step 7 of Plan 02, §5.7).
//!
//! Wire shapes (`spec_check.rs:528-569`):
//! - `PolicyEvaluation { overall_status, conjunct_results }`
//! - `ConjunctEvaluation { name, status, evidence }`
//! - `PolicyStatus = Pass | Fail | Indeterminate` (three-state).
//!
//! All conjuncts are ANDed (per §5.7 there is no OR — compose multiple
//! steps for disjunction). The aggregate rule per the wire docstring:
//!   * any `Fail` → `Fail`
//!   * else any `Indeterminate` → `Indeterminate`
//!   * else `Pass`.

use crate::{
    AssertionResult, AssertionScope, ConjunctEvaluation, ConjunctRule, MatchOutcome,
    PolicyEvaluation, PolicyStatus, SpecAssertionVerdict, SpecCheckPolicy, SpecCheckResult,
    StateMatchResult,
};

/// A scoped `AssertionResult` annotated with the parent state it belongs
/// to. The wire `AssertionResult` does not carry a `state_id`; we recover
/// it by walking `result.state_results[*].assertions[*]` so scope filters
/// like `states: ["state1"]` can apply.
#[derive(Debug, Clone, Copy)]
struct ScopedAssertion<'a> {
    state: &'a StateMatchResult,
    assertion: &'a AssertionResult,
}

/// Evaluate a policy against a result.
///
/// Per the wire docstring on `PolicyEvaluation.overall_status`
/// (`spec_check.rs:533-536`): fails if any conjunct fails; indeterminate
/// if any conjunct is indeterminate and none failed; otherwise pass. An
/// empty `policy.conjuncts` vector vacuously passes — this is the
/// `observation_only()` factory's intended behavior.
#[tracing::instrument(
    name = "spec_check.policy_evaluate",
    skip(result, policy),
    fields(
        snapshot_id = %result.snapshot_id,
        overall_status = tracing::field::Empty,
        conjunct_count = policy.conjuncts.len(),
    ),
)]
pub fn apply_policy(result: &SpecCheckResult, policy: &SpecCheckPolicy) -> PolicyEvaluation {
    let conjunct_results: Vec<ConjunctEvaluation> = policy
        .conjuncts
        .iter()
        .map(|c| {
            let scope = filter_assertions(result, &c.scope);
            let (status, evidence) = evaluate_rule(&c.rule, &scope, &c.scope, result);
            ConjunctEvaluation {
                name: c.name.clone(),
                status,
                evidence,
            }
        })
        .collect();

    let overall_status = if conjunct_results
        .iter()
        .any(|c| c.status == PolicyStatus::Fail)
    {
        PolicyStatus::Fail
    } else if conjunct_results
        .iter()
        .any(|c| c.status == PolicyStatus::Indeterminate)
    {
        PolicyStatus::Indeterminate
    } else {
        PolicyStatus::Pass
    };

    let evaluation = PolicyEvaluation {
        overall_status,
        conjunct_results,
    };

    tracing::Span::current().record(
        "overall_status",
        tracing::field::debug(&evaluation.overall_status),
    );

    evaluation
}

/// Apply the four AND-combined scope filters to every assertion in the
/// result. Empty `states`/`severities`/`categories`/`groups` match all;
/// `assertion_ids: None` matches all; `Some([])` matches nothing
/// (deliberately empty scope per `spec_check.rs:486-489`).
///
/// Note: the wire `AssertionResult` carries no `group` field today. The
/// `groups` filter is therefore a no-op at this layer — it matches every
/// assertion when populated. When IR grouping lands, this is the single
/// site that needs to learn the group lookup; for now we keep the field
/// honored (it doesn't prune nothing) but document the limitation.
fn filter_assertions<'a>(
    result: &'a SpecCheckResult,
    scope: &AssertionScope,
) -> Vec<ScopedAssertion<'a>> {
    if matches!(&scope.assertion_ids, Some(ids) if ids.is_empty()) {
        // Deliberately-empty scope.
        return Vec::new();
    }

    result
        .state_results
        .iter()
        .flat_map(|state| {
            state
                .assertions
                .iter()
                .map(move |assertion| ScopedAssertion { state, assertion })
        })
        .filter(|sa| {
            if !scope.states.is_empty() && !scope.states.contains(&sa.state.state_id) {
                return false;
            }
            if !scope.severities.is_empty() && !scope.severities.contains(&sa.assertion.severity) {
                return false;
            }
            if !scope.categories.is_empty() && !scope.categories.contains(&sa.assertion.category) {
                return false;
            }
            // `groups` filter — no group field on AssertionResult yet; the
            // filter is intentionally a no-op when the field is unmapped.
            // When present, an empty `groups` matches all (no-op).
            // (Keeping the field honored avoids silent breakage when IR
            // grouping is added.)

            if let Some(ids) = &scope.assertion_ids {
                if !ids.contains(&sa.assertion.assertion_id) {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// Map `MatchOutcome` to a comparison rank.
///
/// Ordering per `spec_check.rs:521-522`:
/// `NoMatch(0) < PartialMatch(1) < FullMatch(2)`.
fn match_outcome_rank(outcome: MatchOutcome) -> u8 {
    match outcome {
        MatchOutcome::NoMatch => 0,
        MatchOutcome::PartialMatch => 1,
        MatchOutcome::FullMatch => 2,
    }
}

/// The decided failures and the unknowns in a conjunct's scope, counted
/// apart (plan `2026-11-06-no-verification-instrument-reads-an-absence-as-a-pass`
/// D4). An `Unknown` is "could not look", never "looked and failed", so a
/// count-based rule (`AllPass`, `MaxFailures`, `FailureRateBelow`) may not
/// count it as a failure — and it may not count it as a pass either. Each
/// such rule decides at conjunct grain: `Fail` when the decided failures
/// alone break it, `Pass` when it holds even with every unknown counted
/// failed, otherwise `Indeterminate`. An unknown is therefore never treated
/// worse than a failure, and never better than one. The rate and outcome
/// rules (`StateMatchRateAtLeast`, `AnyStateMatchRateAtLeast`,
/// `MatchOutcomeAtLeast`) do not use this tally: they read the result's
/// pass-only `match_rate` / `match_outcome`, so an unknown counts there as
/// not matched (the plan's census class (e)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VerdictTally {
    total: usize,
    failed: usize,
    unknown: usize,
}

impl VerdictTally {
    fn of(scope: &[ScopedAssertion<'_>]) -> Self {
        let mut tally = VerdictTally {
            total: scope.len(),
            failed: 0,
            unknown: 0,
        };
        for sa in scope {
            match sa.assertion.outcome {
                SpecAssertionVerdict::Pass { .. } => {}
                SpecAssertionVerdict::Fail { .. } => tally.failed += 1,
                SpecAssertionVerdict::Unknown { .. } => tally.unknown += 1,
            }
        }
        tally
    }

    /// Failures if every unknown turned out failed — the worst case the
    /// evidence still allows.
    fn failed_at_worst(self) -> usize {
        self.failed + self.unknown
    }

    /// The shared evidence suffix naming both counts.
    fn counts_text(self) -> String {
        format!(
            "{} failed, {} unknown of {}",
            self.failed, self.unknown, self.total
        )
    }
}

/// Evaluate a single conjunct rule against the filtered scope.
///
/// `scope_def` is the original `AssertionScope` — needed by per-state
/// rules to know which IR states the conjunct restricts to (the filtered
/// `scope` slice doesn't include states that have zero assertions in
/// scope).
fn evaluate_rule(
    rule: &ConjunctRule,
    scope: &[ScopedAssertion<'_>],
    scope_def: &AssertionScope,
    result: &SpecCheckResult,
) -> (PolicyStatus, String) {
    match rule {
        ConjunctRule::AllPass => {
            if scope.is_empty() {
                return (
                    PolicyStatus::Indeterminate,
                    "no assertions in scope".to_string(),
                );
            }
            let tally = VerdictTally::of(scope);
            let total = tally.total;
            if tally.failed > 0 {
                (
                    PolicyStatus::Fail,
                    format!(
                        "{} of {total} in scope failed ({})",
                        tally.failed,
                        tally.counts_text()
                    ),
                )
            } else if tally.unknown > 0 {
                (
                    PolicyStatus::Indeterminate,
                    format!(
                        "{} of {total} in scope unknown, none failed ({})",
                        tally.unknown,
                        tally.counts_text()
                    ),
                )
            } else {
                (PolicyStatus::Pass, format!("all {total} in scope passed"))
            }
        }

        ConjunctRule::MaxFailures { count } => {
            // An EMPTY scope is not indeterminate here, unlike `AllPass` and
            // `FailureRateBelow`: it passes vacuously (0 failures ≤ count,
            // with no unknown to straddle the limit). A non-empty scope is
            // `Indeterminate` when the unknowns could break the limit.
            let tally = VerdictTally::of(scope);
            let max = *count as usize;
            if tally.failed > max {
                (
                    PolicyStatus::Fail,
                    format!("{} (max {count} failures)", tally.counts_text()),
                )
            } else if tally.failed_at_worst() <= max {
                (
                    PolicyStatus::Pass,
                    format!("{} (max {count} failures)", tally.counts_text()),
                )
            } else {
                (
                    PolicyStatus::Indeterminate,
                    format!(
                        "{} (max {count} failures): the unknowns could break the limit",
                        tally.counts_text()
                    ),
                )
            }
        }

        ConjunctRule::FailureRateBelow { rate } => {
            if scope.is_empty() {
                return (
                    PolicyStatus::Indeterminate,
                    "no assertions in scope (failure rate undefined)".to_string(),
                );
            }
            let tally = VerdictTally::of(scope);
            let total = tally.total as f32;
            let decided = tally.failed as f32 / total;
            let worst = tally.failed_at_worst() as f32 / total;
            if decided >= *rate {
                (
                    PolicyStatus::Fail,
                    format!(
                        "failure rate {decided:.3} ({}) at or above threshold {rate:.3}",
                        tally.counts_text()
                    ),
                )
            } else if worst < *rate {
                (
                    PolicyStatus::Pass,
                    format!(
                        "failure rate {decided:.3} ({}) below threshold {rate:.3}",
                        tally.counts_text()
                    ),
                )
            } else {
                (
                    PolicyStatus::Indeterminate,
                    format!(
                        "failure rate between {decided:.3} and {worst:.3} ({}) straddles threshold {rate:.3}",
                        tally.counts_text()
                    ),
                )
            }
        }

        ConjunctRule::StateMatchRateAtLeast { rate } => {
            let states_in_scope = states_for_scope(result, scope_def);
            if states_in_scope.is_empty() {
                return (
                    PolicyStatus::Indeterminate,
                    "no states match the scope's states filter".to_string(),
                );
            }
            let mut below: Vec<&StateMatchResult> = states_in_scope
                .iter()
                .copied()
                .filter(|s| s.match_rate < *rate)
                .collect();
            // Stable, lexical listing for deterministic evidence text.
            below.sort_by(|a, b| a.state_id.cmp(&b.state_id));
            if below.is_empty() {
                (
                    PolicyStatus::Pass,
                    format!(
                        "all {} states meet match_rate >= {rate:.3}",
                        states_in_scope.len()
                    ),
                )
            } else {
                let lowest = below
                    .iter()
                    .min_by(|a, b| {
                        a.match_rate
                            .partial_cmp(&b.match_rate)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .expect("below is non-empty");
                (
                    PolicyStatus::Fail,
                    format!(
                        "{} of {} states below match_rate {rate:.3} (lowest: {} at {:.3})",
                        below.len(),
                        states_in_scope.len(),
                        lowest.state_id,
                        lowest.match_rate
                    ),
                )
            }
        }

        ConjunctRule::AnyStateMatchRateAtLeast { rate } => {
            let states_in_scope = states_for_scope(result, scope_def);
            if states_in_scope.is_empty() {
                return (
                    PolicyStatus::Indeterminate,
                    "no states match the scope's states filter".to_string(),
                );
            }
            let best = states_in_scope
                .iter()
                .copied()
                .max_by(|a, b| {
                    a.match_rate
                        .partial_cmp(&b.match_rate)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .expect("states_in_scope is non-empty");
            if best.match_rate >= *rate {
                (
                    PolicyStatus::Pass,
                    format!(
                        "state {} has match_rate {:.3} >= {rate:.3}",
                        best.state_id, best.match_rate
                    ),
                )
            } else {
                (
                    PolicyStatus::Fail,
                    format!(
                        "no state reaches match_rate {rate:.3} (best: {} at {:.3})",
                        best.state_id, best.match_rate
                    ),
                )
            }
        }

        ConjunctRule::MatchOutcomeAtLeast { outcome } => {
            let actual = result.summary.match_outcome;
            if match_outcome_rank(actual) >= match_outcome_rank(*outcome) {
                (
                    PolicyStatus::Pass,
                    format!("match_outcome {actual:?} >= required {outcome:?}"),
                )
            } else {
                (
                    PolicyStatus::Fail,
                    format!("match_outcome {actual:?} < required {outcome:?}"),
                )
            }
        }
    }
}

/// Resolve the set of `StateMatchResult`s the scope's `states` filter
/// designates. Empty filter = all states.
fn states_for_scope<'a>(
    result: &'a SpecCheckResult,
    scope: &AssertionScope,
) -> Vec<&'a StateMatchResult> {
    if scope.states.is_empty() {
        result.state_results.iter().collect()
    } else {
        result
            .state_results
            .iter()
            .filter(|s| scope.states.contains(&s.state_id))
            .collect()
    }
}

// ============================================================================
// Factories
// ============================================================================

/// Named factories for common policy shapes. No implicit defaults — the
/// caller picks explicitly per §5.7.
pub mod factories {
    use crate::{AssertionScope, ConjunctRule, PolicyConjunct, SpecCheckPolicy};

    /// All `critical`-severity assertions must pass.
    pub fn criticals_only() -> SpecCheckPolicy {
        SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "criticals-must-pass".to_string(),
                scope: AssertionScope {
                    severities: vec!["critical".to_string()],
                    ..Default::default()
                },
                rule: ConjunctRule::AllPass,
            }],
        }
    }

    /// Every assertion across every state must pass.
    pub fn strict_all_pass() -> SpecCheckPolicy {
        SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "all-assertions-pass".to_string(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::AllPass,
            }],
        }
    }

    /// At least one state must have `match_rate == 1.0`.
    pub fn require_perfect_state() -> SpecCheckPolicy {
        SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "at-least-one-state-100%".to_string(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::AnyStateMatchRateAtLeast { rate: 1.0 },
            }],
        }
    }

    /// A specific state must achieve `match_rate == 1.0`.
    pub fn require_state(state_id: &str) -> SpecCheckPolicy {
        SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: format!("require-state-{state_id}"),
                scope: AssertionScope {
                    states: vec![state_id.to_string()],
                    ..Default::default()
                },
                rule: ConjunctRule::StateMatchRateAtLeast { rate: 1.0 },
            }],
        }
    }

    /// No conjuncts — vacuously passes. Surface for "observe but never
    /// gate".
    pub fn observation_only() -> SpecCheckPolicy {
        SpecCheckPolicy { conjuncts: vec![] }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
// `.into()` on spec_content_hash: no-op vs `String`, a wrap vs `Option<String>`.
#[allow(clippy::useless_conversion)]
mod tests {
    use super::*;
    use crate::{
        AssertionMiss, AssertionSeverityCounts, BridgeFingerprint, MatchOutcome, MatchedElement,
        MissReason, PolicyConjunct, ThresholdConfig,
    };

    fn pass_assertion(id: &str, severity: &str, category: &str) -> AssertionResult {
        AssertionResult {
            assertion_id: id.to_string(),
            description: format!("desc {id}"),
            severity: severity.to_string(),
            category: category.to_string(),
            outcome: SpecAssertionVerdict::Pass {
                matched: MatchedElement {
                    element_id: None,
                    role: None,
                    text: None,
                    path: "body".to_string(),
                },
            },
        }
    }

    fn fail_assertion(id: &str, severity: &str, category: &str) -> AssertionResult {
        AssertionResult {
            assertion_id: id.to_string(),
            description: format!("desc {id}"),
            severity: severity.to_string(),
            category: category.to_string(),
            outcome: SpecAssertionVerdict::Fail {
                miss: AssertionMiss {
                    reason: MissReason::NoCandidates,
                    candidates: vec![],
                },
            },
        }
    }

    fn unknown_assertion(id: &str, severity: &str, category: &str) -> AssertionResult {
        AssertionResult {
            assertion_id: id.to_string(),
            description: format!("desc {id}"),
            severity: severity.to_string(),
            category: category.to_string(),
            outcome: SpecAssertionVerdict::Unknown {
                code: crate::UnknownCode::NoExpectation,
            },
        }
    }

    /// One conjunct over every assertion in `assertions`, in one state.
    fn eval_rule(assertions: Vec<AssertionResult>, rule: ConjunctRule) -> PolicyEvaluation {
        let result = make_result(vec![state("s", 0.0, assertions)], MatchOutcome::NoMatch);
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope::default(),
                rule,
            }],
        };
        apply_policy(&result, &policy)
    }

    fn state(id: &str, rate: f32, assertions: Vec<AssertionResult>) -> StateMatchResult {
        StateMatchResult {
            state_id: id.to_string(),
            state_name: id.to_string(),
            match_rate: rate,
            classification: ThresholdConfig::default().classify_match_rate(rate),
            assertions,
        }
    }

    fn make_result(states: Vec<StateMatchResult>, outcome: MatchOutcome) -> SpecCheckResult {
        SpecCheckResult {
            result_schema_version: crate::evaluator::RESULT_SCHEMA_VERSION,
            snapshot_id: "scs_test".to_string(),
            snapshot_sha256: None,
            spec_content_hash: "sha256-test".to_string().into(),
            spec_version: "1.0".to_string(),
            page_id: "page".to_string(),
            state_results: states,
            summary: crate::SpecCheckSummary {
                match_outcome: outcome,
                overall_match_rate: 0.5,
                severity_counts: AssertionSeverityCounts::default(),
                recommended_state: None,
                recommendation_reason: None,
            },
            bridge_fingerprint: BridgeFingerprint {
                app_id: "app".to_string(),
                app_version: None,
                route: None,
                bridge_version: None,
                snapshot_timestamp: "2026-05-13T00:00:00Z".to_string(),
                element_count: 0,
            },
            evaluated_at: "2026-05-13T00:00:00Z".to_string(),
            warnings: vec![],
            classification: ThresholdConfig::default().classify_match_rate(0.5),
            thresholds_used: ThresholdConfig::default(),
        }
    }

    fn baseline_result() -> SpecCheckResult {
        let s1 = state(
            "state1",
            0.5,
            vec![
                pass_assertion("a1", "critical", "layout"),
                fail_assertion("a2", "critical", "layout"),
                pass_assertion("a3", "warning", "a11y"),
                fail_assertion("a4", "info", "a11y"),
            ],
        );
        let s2 = state(
            "state2",
            1.0,
            vec![
                pass_assertion("b1", "critical", "layout"),
                pass_assertion("b2", "warning", "a11y"),
            ],
        );
        make_result(vec![s1, s2], MatchOutcome::PartialMatch)
    }

    // ------------- aggregation -------------

    #[test]
    fn aggregate_fail_dominates_indeterminate() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![
                PolicyConjunct {
                    name: "fail-conjunct".to_string(),
                    scope: AssertionScope::default(),
                    rule: ConjunctRule::AllPass,
                },
                PolicyConjunct {
                    name: "indeterminate-conjunct".to_string(),
                    scope: AssertionScope {
                        assertion_ids: Some(vec![]),
                        ..Default::default()
                    },
                    rule: ConjunctRule::AllPass,
                },
            ],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
        assert_eq!(eval.conjunct_results.len(), 2);
    }

    #[test]
    fn aggregate_indeterminate_when_no_fail() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![
                PolicyConjunct {
                    name: "pass".to_string(),
                    scope: AssertionScope {
                        states: vec!["state2".to_string()],
                        ..Default::default()
                    },
                    rule: ConjunctRule::AllPass,
                },
                PolicyConjunct {
                    name: "indet".to_string(),
                    scope: AssertionScope {
                        assertion_ids: Some(vec![]),
                        ..Default::default()
                    },
                    rule: ConjunctRule::AllPass,
                },
            ],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Indeterminate);
    }

    #[test]
    fn observation_only_passes_vacuously() {
        let result = baseline_result();
        let policy = factories::observation_only();
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Pass);
        assert!(eval.conjunct_results.is_empty());
    }

    // ------------- ConjunctRule::AllPass -------------

    #[test]
    fn all_pass_passes_when_no_failures() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope {
                    states: vec!["state2".to_string()],
                    ..Default::default()
                },
                rule: ConjunctRule::AllPass,
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Pass);
        assert!(eval.conjunct_results[0].evidence.contains("passed"));
    }

    #[test]
    fn all_pass_fails_when_any_failure() {
        let result = baseline_result();
        let policy = factories::strict_all_pass();
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
    }

    #[test]
    fn all_pass_indeterminate_on_empty_scope() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope {
                    assertion_ids: Some(vec![]),
                    ..Default::default()
                },
                rule: ConjunctRule::AllPass,
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Indeterminate);
    }

    // ------------- ConjunctRule::MaxFailures -------------

    #[test]
    fn max_failures_passes_under_limit() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::MaxFailures { count: 5 },
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Pass);
    }

    #[test]
    fn max_failures_fails_over_limit() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::MaxFailures { count: 0 },
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
    }

    // ------------- ConjunctRule::FailureRateBelow -------------

    #[test]
    fn failure_rate_below_passes() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::FailureRateBelow { rate: 0.5 },
            }],
        };
        // 2 failures of 6 = 0.333 < 0.5
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Pass);
    }

    #[test]
    fn failure_rate_below_fails() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::FailureRateBelow { rate: 0.1 },
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
    }

    #[test]
    fn failure_rate_below_indeterminate_on_empty() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope {
                    assertion_ids: Some(vec![]),
                    ..Default::default()
                },
                rule: ConjunctRule::FailureRateBelow { rate: 0.5 },
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Indeterminate);
    }

    // ------------- Unknown verdicts (D4) -------------
    //
    // Each rule decides at conjunct grain: Fail when the decided failures
    // alone break it, Pass when it holds with every unknown counted failed,
    // otherwise Indeterminate.

    /// Mutation: restoring `failed = !is_pass` (an unknown counted as a
    /// failure) turns this `Fail`.
    #[test]
    fn all_pass_indeterminate_on_unknown_without_failure() {
        let eval = eval_rule(
            vec![
                pass_assertion("p", "error", "c"),
                unknown_assertion("u", "error", "c"),
            ],
            ConjunctRule::AllPass,
        );
        assert_eq!(eval.overall_status, PolicyStatus::Indeterminate);
        let evidence = &eval.conjunct_results[0].evidence;
        assert!(evidence.contains("0 failed, 1 unknown of 2"), "{evidence}");
    }

    /// A decided failure still decides the rule however many unknowns sit
    /// beside it. Mutation: checking unknowns before failures turns this
    /// `Indeterminate`.
    #[test]
    fn all_pass_fails_on_failure_beside_unknown() {
        let eval = eval_rule(
            vec![
                fail_assertion("f", "error", "c"),
                unknown_assertion("u", "error", "c"),
            ],
            ConjunctRule::AllPass,
        );
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
    }

    /// An unknown that could not break the limit leaves `Pass`: it is never
    /// treated worse than a failure would be. 1-at-worst sits exactly on
    /// `count`, so this is the boundary of the Pass arm. Mutation: weakening
    /// `failed_at_worst() <= max` to `<` turns this `Indeterminate`.
    #[test]
    fn max_failures_passes_when_unknown_cannot_break_limit() {
        let eval = eval_rule(
            vec![
                pass_assertion("p", "error", "c"),
                unknown_assertion("u", "error", "c"),
            ],
            ConjunctRule::MaxFailures { count: 1 },
        );
        assert_eq!(eval.overall_status, PolicyStatus::Pass);
    }

    /// Unknowns that COULD break the limit leave it undecided — neither the
    /// optimistic `Pass` nor the pessimistic `Fail`. Mutation: ignoring
    /// unknowns turns this `Pass`; counting them failed turns it `Fail`.
    #[test]
    fn max_failures_indeterminate_when_unknowns_could_break_limit() {
        let eval = eval_rule(
            vec![
                unknown_assertion("u1", "error", "c"),
                unknown_assertion("u2", "error", "c"),
            ],
            ConjunctRule::MaxFailures { count: 1 },
        );
        assert_eq!(eval.overall_status, PolicyStatus::Indeterminate);
    }

    #[test]
    fn max_failures_fails_on_decided_failures_alone() {
        let eval = eval_rule(
            vec![
                fail_assertion("f1", "error", "c"),
                fail_assertion("f2", "error", "c"),
                unknown_assertion("u", "error", "c"),
            ],
            ConjunctRule::MaxFailures { count: 1 },
        );
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
    }

    /// 0 decided of 4 is below 0.3 and 1-at-worst of 4 (0.25) is too, so the
    /// unknown cannot move the verdict. Mutation: letting any unknown force
    /// `Indeterminate` (over-caution) reds this.
    #[test]
    fn failure_rate_below_passes_when_unknowns_cannot_cross() {
        let eval = eval_rule(
            vec![
                pass_assertion("p1", "error", "c"),
                pass_assertion("p2", "error", "c"),
                pass_assertion("p3", "error", "c"),
                unknown_assertion("u", "error", "c"),
            ],
            ConjunctRule::FailureRateBelow { rate: 0.3 },
        );
        assert_eq!(eval.overall_status, PolicyStatus::Pass);
    }

    /// 0 decided (0.0) is below 0.3 but 2-at-worst of 4 (0.5) is not, so the
    /// rule is undecided. Mutation: restoring `!is_pass` turns this `Fail`.
    #[test]
    fn failure_rate_below_indeterminate_when_unknowns_straddle() {
        let eval = eval_rule(
            vec![
                pass_assertion("p1", "error", "c"),
                pass_assertion("p2", "error", "c"),
                unknown_assertion("u1", "error", "c"),
                unknown_assertion("u2", "error", "c"),
            ],
            ConjunctRule::FailureRateBelow { rate: 0.3 },
        );
        assert_eq!(eval.overall_status, PolicyStatus::Indeterminate);
    }

    /// No failure is allowed, so a single unknown could be the one that
    /// breaks the limit. Mutation: ignoring unknowns (Pass on
    /// `failed <= max`) turns this `Pass`.
    #[test]
    fn max_failures_zero_indeterminate_on_one_unknown() {
        let eval = eval_rule(
            vec![
                pass_assertion("p", "error", "c"),
                unknown_assertion("u", "error", "c"),
            ],
            ConjunctRule::MaxFailures { count: 0 },
        );
        assert_eq!(eval.overall_status, PolicyStatus::Indeterminate);
    }

    /// 1-at-worst of 4 is exactly 0.25, which is not BELOW 0.25, so the
    /// unknown could cross the threshold. Mutation: weakening `worst < rate`
    /// to `<=` turns this `Pass`.
    #[test]
    fn failure_rate_below_indeterminate_when_worst_equals_rate() {
        let eval = eval_rule(
            vec![
                pass_assertion("p1", "error", "c"),
                pass_assertion("p2", "error", "c"),
                pass_assertion("p3", "error", "c"),
                unknown_assertion("u", "error", "c"),
            ],
            ConjunctRule::FailureRateBelow { rate: 0.25 },
        );
        assert_eq!(eval.overall_status, PolicyStatus::Indeterminate);
    }

    /// 1 decided of 4 is exactly 0.25, already at the threshold, so the rule
    /// is broken whatever the unknown turns out to be. Mutation: tightening
    /// `decided >= rate` to `>` turns this `Indeterminate`.
    #[test]
    fn failure_rate_below_fails_when_decided_equals_rate_beside_unknown() {
        let eval = eval_rule(
            vec![
                fail_assertion("f", "error", "c"),
                pass_assertion("p1", "error", "c"),
                pass_assertion("p2", "error", "c"),
                unknown_assertion("u", "error", "c"),
            ],
            ConjunctRule::FailureRateBelow { rate: 0.25 },
        );
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
    }

    // ------------- ConjunctRule::StateMatchRateAtLeast -------------

    #[test]
    fn state_match_rate_at_least_passes() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope {
                    states: vec!["state2".to_string()],
                    ..Default::default()
                },
                rule: ConjunctRule::StateMatchRateAtLeast { rate: 0.9 },
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Pass);
    }

    #[test]
    fn state_match_rate_at_least_fails() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::StateMatchRateAtLeast { rate: 0.9 },
            }],
        };
        // state1 is 0.5, so this fails.
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
        assert!(eval.conjunct_results[0].evidence.contains("state1"));
    }

    #[test]
    fn state_match_rate_at_least_indeterminate_when_state_missing() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope {
                    states: vec!["state_unknown".to_string()],
                    ..Default::default()
                },
                rule: ConjunctRule::StateMatchRateAtLeast { rate: 0.5 },
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Indeterminate);
    }

    // ------------- ConjunctRule::AnyStateMatchRateAtLeast -------------

    #[test]
    fn any_state_match_rate_at_least_passes() {
        let result = baseline_result();
        let policy = factories::require_perfect_state();
        // state2 has match_rate 1.0
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Pass);
    }

    #[test]
    fn any_state_match_rate_at_least_fails() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::AnyStateMatchRateAtLeast { rate: 1.5 },
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
    }

    #[test]
    fn any_state_match_rate_at_least_indeterminate_on_unknown_state() {
        let result = baseline_result();
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope {
                    states: vec!["nonesuch".to_string()],
                    ..Default::default()
                },
                rule: ConjunctRule::AnyStateMatchRateAtLeast { rate: 0.5 },
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Indeterminate);
    }

    // ------------- ConjunctRule::MatchOutcomeAtLeast -------------

    #[test]
    fn match_outcome_at_least_passes() {
        let result = baseline_result(); // PartialMatch
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::MatchOutcomeAtLeast {
                    outcome: MatchOutcome::PartialMatch,
                },
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Pass);
    }

    #[test]
    fn match_outcome_at_least_fails_when_too_low() {
        let mut result = baseline_result();
        result.summary.match_outcome = MatchOutcome::NoMatch;
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "n".to_string(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::MatchOutcomeAtLeast {
                    outcome: MatchOutcome::FullMatch,
                },
            }],
        };
        let eval = apply_policy(&result, &policy);
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
    }

    #[test]
    fn match_outcome_rank_ordering() {
        assert!(
            match_outcome_rank(MatchOutcome::NoMatch)
                < match_outcome_rank(MatchOutcome::PartialMatch)
        );
        assert!(
            match_outcome_rank(MatchOutcome::PartialMatch)
                < match_outcome_rank(MatchOutcome::FullMatch)
        );
    }

    // ------------- Scope filter — AND across populated fields -------------

    #[test]
    fn scope_filter_empty_matches_all() {
        let result = baseline_result();
        let filtered = filter_assertions(&result, &AssertionScope::default());
        assert_eq!(filtered.len(), 6);
    }

    #[test]
    fn scope_filter_assertion_ids_none_matches_all() {
        let result = baseline_result();
        let filtered = filter_assertions(
            &result,
            &AssertionScope {
                assertion_ids: None,
                ..Default::default()
            },
        );
        assert_eq!(filtered.len(), 6);
    }

    #[test]
    fn scope_filter_assertion_ids_empty_matches_nothing() {
        let result = baseline_result();
        let filtered = filter_assertions(
            &result,
            &AssertionScope {
                assertion_ids: Some(vec![]),
                ..Default::default()
            },
        );
        assert!(filtered.is_empty());
    }

    #[test]
    fn scope_filter_states_only() {
        let result = baseline_result();
        let filtered = filter_assertions(
            &result,
            &AssertionScope {
                states: vec!["state1".to_string()],
                ..Default::default()
            },
        );
        assert_eq!(filtered.len(), 4);
        assert!(filtered.iter().all(|sa| sa.state.state_id == "state1"));
    }

    #[test]
    fn scope_filter_severities_only() {
        let result = baseline_result();
        let filtered = filter_assertions(
            &result,
            &AssertionScope {
                severities: vec!["critical".to_string()],
                ..Default::default()
            },
        );
        // a1, a2 in state1 + b1 in state2 = 3 criticals.
        assert_eq!(filtered.len(), 3);
    }

    #[test]
    fn scope_filter_chain_state_and_severity_and() {
        let result = baseline_result();
        let filtered = filter_assertions(
            &result,
            &AssertionScope {
                states: vec!["state1".to_string()],
                severities: vec!["critical".to_string()],
                ..Default::default()
            },
        );
        // a1, a2 are critical on state1; b1 critical on state2 is excluded.
        assert_eq!(filtered.len(), 2);
        let ids: Vec<&str> = filtered
            .iter()
            .map(|sa| sa.assertion.assertion_id.as_str())
            .collect();
        assert!(ids.contains(&"a1"));
        assert!(ids.contains(&"a2"));
    }

    #[test]
    fn scope_filter_categories_and_assertion_ids_combine() {
        let result = baseline_result();
        let filtered = filter_assertions(
            &result,
            &AssertionScope {
                categories: vec!["a11y".to_string()],
                assertion_ids: Some(vec!["a3".to_string(), "b2".to_string()]),
                ..Default::default()
            },
        );
        assert_eq!(filtered.len(), 2);
    }

    // ------------- Factories -------------

    #[test]
    fn factory_criticals_only_shape() {
        let p = factories::criticals_only();
        assert_eq!(p.conjuncts.len(), 1);
        assert_eq!(p.conjuncts[0].name, "criticals-must-pass");
        assert_eq!(
            p.conjuncts[0].scope.severities,
            vec!["critical".to_string()]
        );
        assert!(matches!(p.conjuncts[0].rule, ConjunctRule::AllPass));
    }

    #[test]
    fn factory_criticals_only_fails_when_critical_fails() {
        let result = baseline_result(); // state1 has critical a2 failing
        let eval = apply_policy(&result, &factories::criticals_only());
        assert_eq!(eval.overall_status, PolicyStatus::Fail);
    }

    #[test]
    fn factory_strict_all_pass_shape() {
        let p = factories::strict_all_pass();
        assert_eq!(p.conjuncts.len(), 1);
        assert_eq!(p.conjuncts[0].name, "all-assertions-pass");
        assert!(p.conjuncts[0].scope.states.is_empty());
        assert!(p.conjuncts[0].scope.severities.is_empty());
        assert!(matches!(p.conjuncts[0].rule, ConjunctRule::AllPass));
    }

    #[test]
    fn factory_require_perfect_state_shape() {
        let p = factories::require_perfect_state();
        assert_eq!(p.conjuncts.len(), 1);
        match p.conjuncts[0].rule {
            ConjunctRule::AnyStateMatchRateAtLeast { rate } => assert_eq!(rate, 1.0),
            ref other => panic!("unexpected rule: {other:?}"),
        }
    }

    #[test]
    fn factory_require_state_shape() {
        let p = factories::require_state("login");
        assert_eq!(p.conjuncts.len(), 1);
        assert_eq!(p.conjuncts[0].name, "require-state-login");
        assert_eq!(p.conjuncts[0].scope.states, vec!["login".to_string()]);
        match p.conjuncts[0].rule {
            ConjunctRule::StateMatchRateAtLeast { rate } => assert_eq!(rate, 1.0),
            ref other => panic!("unexpected rule: {other:?}"),
        }
    }

    #[test]
    fn factory_observation_only_shape() {
        let p = factories::observation_only();
        assert!(p.conjuncts.is_empty());
    }

    // ------------- Round-trip serialization -------------

    #[test]
    fn round_trip_all_factories() {
        let policies = vec![
            factories::criticals_only(),
            factories::strict_all_pass(),
            factories::require_perfect_state(),
            factories::require_state("page-main"),
            factories::observation_only(),
        ];
        for p in policies {
            let s = serde_json::to_string(&p).expect("serialize");
            let back: SpecCheckPolicy = serde_json::from_str(&s).expect("deserialize");
            let s2 = serde_json::to_string(&back).expect("re-serialize");
            assert_eq!(s, s2);
        }
    }

    #[test]
    fn round_trip_every_conjunct_rule_variant() {
        let rules: Vec<ConjunctRule> = vec![
            ConjunctRule::AllPass,
            ConjunctRule::MaxFailures { count: 3 },
            ConjunctRule::FailureRateBelow { rate: 0.125 },
            ConjunctRule::StateMatchRateAtLeast { rate: 0.5 },
            ConjunctRule::AnyStateMatchRateAtLeast { rate: 0.75 },
            ConjunctRule::MatchOutcomeAtLeast {
                outcome: MatchOutcome::PartialMatch,
            },
        ];
        for rule in rules {
            let s = serde_json::to_string(&rule).expect("serialize");
            let back: ConjunctRule = serde_json::from_str(&s).expect("deserialize");
            let s2 = serde_json::to_string(&back).expect("re-serialize");
            assert_eq!(s, s2);
        }
    }
}
