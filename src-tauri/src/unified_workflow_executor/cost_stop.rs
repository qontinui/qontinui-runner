//! What a loop does when a paid AI session reports that the run is over its
//! cost cap (`AgenticOutcome::BudgetExceeded`): it ends, and says why.
//!
//! The worker, the locator and the implementer go through
//! [`after_paid_session`]. The agentic verifier's outcome also has to become a
//! verdict, so `verifier_verdict` returns its reason and the loop leaves with
//! [`EndedEarly::at_cost_stop`]. The standard loop has its own state for this
//! (`CompletionReason::CostLimitReached`).

use std::ops::ControlFlow;

use super::types::AgenticOutcome;

/// Why a loop ended before its work was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EndedEarly {
    /// The user stopped the run.
    UserStop,
    /// A session crossed the cost cap; carries its reason.
    CostStop(String),
}

impl EndedEarly {
    /// A cost stop, unless the user stopped the run too: their stop wins, as
    /// in the standard loop (`decide_post_agentic_signals`).
    pub(super) fn at_cost_stop(reason: String, user_stopped: impl FnOnce() -> bool) -> Self {
        if user_stopped() {
            Self::UserStop
        } else {
            Self::CostStop(reason)
        }
    }
}

/// Whether the loop goes on after a paid session. Only `BudgetExceeded` breaks
/// it. `user_stopped` is asked only then.
pub(super) fn after_paid_session(
    outcome: &AgenticOutcome,
    user_stopped: impl FnOnce() -> bool,
) -> ControlFlow<EndedEarly> {
    match outcome {
        AgenticOutcome::BudgetExceeded { reason, .. } => {
            ControlFlow::Break(EndedEarly::at_cost_stop(reason.clone(), user_stopped))
        }
        AgenticOutcome::Success { .. }
        | AgenticOutcome::Failed { .. }
        | AgenticOutcome::Error { .. }
        | AgenticOutcome::Skipped => ControlFlow::Continue(()),
    }
}

/// Work that may have ended early, such as one subtree of the pipeline.
pub(super) trait MayEndEarly {
    fn ended_early(&self) -> Option<&EndedEarly>;
}

/// Outputs collected in order, up to and including the first that ended early.
pub(super) struct UntilEndedEarly<T> {
    outputs: Vec<T>,
}

impl<T: MayEndEarly> UntilEndedEarly<T> {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            outputs: Vec::with_capacity(capacity),
        }
    }

    /// Keep `output`; break when it ended early, so nothing after it starts.
    pub(super) fn push(&mut self, output: T) -> ControlFlow<EndedEarly> {
        let ended_early = output.ended_early().cloned();
        self.outputs.push(output);
        match ended_early {
            Some(ended) => ControlFlow::Break(ended),
            None => ControlFlow::Continue(()),
        }
    }

    pub(super) fn into_outputs(self) -> Vec<T> {
        self.outputs
    }
}

/// Outcomes the tests of both loops share.
#[cfg(test)]
pub(super) mod fixtures {
    use super::AgenticOutcome;

    pub(in super::super) fn over_budget() -> AgenticOutcome {
        AgenticOutcome::BudgetExceeded {
            reason: "over budget".to_string(),
        }
    }

    pub(in super::super) fn succeeded(output: &str) -> AgenticOutcome {
        AgenticOutcome::Success {
            output: output.to_string(),
            parsed: None,
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reported_cost_usd: None,
            tools_used: Vec::new(),
            tools_rejected: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{over_budget, succeeded};
    use super::*;

    #[test]
    fn a_session_over_budget_ends_the_loop_with_its_reason() {
        assert_eq!(
            after_paid_session(&over_budget(), || false),
            ControlFlow::Break(EndedEarly::CostStop("over budget".to_string()))
        );
    }

    #[test]
    fn a_user_stop_wins_over_a_cost_stop() {
        assert_eq!(
            after_paid_session(&over_budget(), || true),
            ControlFlow::Break(EndedEarly::UserStop)
        );
    }

    #[test]
    fn every_other_outcome_goes_on() {
        for outcome in [
            succeeded("done"),
            AgenticOutcome::Failed {
                output: "output".to_string(),
                error: "error".to_string(),
                parsed: None,
                input_tokens: None,
                output_tokens: None,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reported_cost_usd: None,
                tools_used: Vec::new(),
                tools_rejected: Vec::new(),
            },
            AgenticOutcome::Error {
                error: "error".to_string(),
            },
            AgenticOutcome::Skipped,
        ] {
            assert_eq!(
                after_paid_session(&outcome, || true),
                ControlFlow::Continue(()),
                "{outcome:?}"
            );
        }
    }

    struct Output(&'static str, Option<EndedEarly>);

    impl MayEndEarly for Output {
        fn ended_early(&self) -> Option<&EndedEarly> {
            self.1.as_ref()
        }
    }

    /// Push in order, as the pipeline does, and return what broke and the
    /// names of the outputs kept.
    fn collect(outputs: Vec<Output>) -> (Option<EndedEarly>, Vec<&'static str>) {
        let mut kept = UntilEndedEarly::with_capacity(outputs.len());
        let mut ended = None;
        for output in outputs {
            if let ControlFlow::Break(e) = kept.push(output) {
                ended = Some(e);
                break;
            }
        }
        let names = kept.into_outputs().into_iter().map(|o| o.0).collect();
        (ended, names)
    }

    #[test]
    fn nothing_after_a_cost_stopped_output_is_collected() {
        let stop = EndedEarly::CostStop("over budget".to_string());
        assert_eq!(
            collect(vec![
                Output("a", None),
                Output("b", Some(stop.clone())),
                Output("c", None),
            ]),
            (Some(stop), vec!["a", "b"])
        );
    }

    #[test]
    fn normal_outputs_never_break() {
        assert_eq!(
            collect(vec![
                Output("a", None),
                Output("b", None),
                Output("c", None)
            ]),
            (None, vec!["a", "b", "c"])
        );
    }
}
