//! Ending one tab, after the rule has said that it closes.
//!
//! A session is ended by typing `/exit` at its empty prompt, as a person would,
//! so that Claude Code writes its transcript to the end. Nothing is ever killed
//! for being finished.

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use qontinui_runner_lib::wind_down::SessionKind;
use session_lifecycle::closing::{Claude, Decision, Facts, Ms, Read, Step};
use tracing::warn;

use super::tabs::Tab;
use super::Here;
use crate::session::in_flight::SessionInFlight;
use crate::session::wind_down_executor::{
    claude_was_observed, outcome_word, wind_down_exit, CloseArm,
};
use crate::terminal::graceful_exit::{ChildExemptions, GracefulExitOutcome, PaneHolds, PaneLook};

/// Whoever wants to move the session meanwhile hears that this holds it.
const HOLDER: &str = crate::session::in_flight::FINISHED_CLOSE;

/// The proof that the rule has said `Close` about exactly this session in exactly
/// this tab. Only [`end`] can make one, from such a decision, and
/// `CloseAuthority::for_finished_close` takes it by value: one decision types one
/// `/exit`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GuardClose {
    session_id: String,
    terminal_id: String,
}

impl GuardClose {
    /// `None` for every answer but `Close`.
    fn decided(decision: &Decision, session_id: &str, terminal_id: &str) -> Option<Self> {
        (decision.step == Step::Close).then(|| Self {
            session_id: session_id.to_string(),
            terminal_id: terminal_id.to_string(),
        })
    }

    /// For the tests of what a proof is good for, which are not in this module.
    #[cfg(test)]
    pub(crate) fn for_test(session_id: &str, terminal_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            terminal_id: terminal_id.to_string(),
        }
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn terminal_id(&self) -> &str {
        &self.terminal_id
    }
}

/// What came of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ending {
    /// Claude Code left and the tab is gone, both read back.
    Closed,
    /// Its session had left before. Only the tab was still there, and is gone.
    Removed,
    /// Claude Code left just now without the tab. The next pass looks at what is
    /// left of it.
    Emptied,
    /// It is still there. `stuck`: `/exit` was typed and nothing came of it.
    Failed { stuck: bool },
    /// Nothing was tried: somebody came to the tab, moves its session or ends it
    /// already. That is no failure of the tab.
    LeftAlone,
}

/// End the tab. `decision` is the rule's answer about `facts`, which were read a
/// moment ago. Anything but a close is refused.
pub(super) async fn end(here: &Here, tab: &Tab, decision: &Decision, facts: &Facts) -> Ending {
    // A person's order may be ending this tab, or have ended it since it was
    // looked at.
    let slots = crate::mcp::remote_terminal::end_slots();
    let Some(_ending) = slots.try_acquire(&tab.id) else {
        return Ending::LeftAlone;
    };
    if here.manager.get(&tab.id).is_none() {
        return Ending::LeftAlone;
    }
    // Held to the end, so that nobody begins to move the session meanwhile.
    let Ok(_held) = SessionInFlight::claim(tab.claude_session_id(), HOLDER) else {
        return Ending::LeftAlone;
    };
    let Some(token) = GuardClose::decided(decision, tab.claude_session_id(), &tab.id) else {
        return Ending::Failed { stuck: false };
    };
    if facts.claude == Claude::Gone {
        // Somebody may have started a program in the shell that is left there.
        if !holds_nothing(tab).await || somebody_came(tab, facts) {
            return Ending::LeftAlone;
        }
        return remove_left_over_tab(here, tab).await;
    }
    if somebody_came(tab, facts) {
        return Ending::LeftAlone;
    }
    // The programs under an idle Claude Code are its own helpers: a command it
    // had started would show in its record. Where that cannot be read, the
    // transcript has to say that nothing is open.
    let nothing_open = matches!(
        facts.transcript,
        Read::Known(t) if t.turn_ended && !t.background_open
    );
    let outcome = wind_down_exit(
        &here.manager,
        CloseArm::FinishedClose,
        tab.claude_session_id(),
        &tab.id,
        SessionKind::Terminal,
        ChildExemptions::of_an_idle_session(nothing_open),
        Some(token),
    )
    .await;
    match outcome {
        Ok(outcome) => {
            note(here, tab, &outcome);
            what_came_of(&outcome, here.manager.get(&tab.id).is_none())
        }
        Err(why) => {
            warn!(session = %tab.claude_session_id(), tab = %tab.id, %why, "closing: /exit was not typed");
            Ending::Failed { stuck: false }
        }
    }
}

/// Did a person type in the tab, or have it in front, since `facts` were read?
fn somebody_came(tab: &Tab, facts: &Facts) -> bool {
    let use_now = Use {
        last_input: tab.session.last_input_at_ms(),
        last_in_front: tab.session.persons_use().last_in_front(),
    };
    use_now.is_newer_than(Use {
        last_input: facts.last_input,
        last_in_front: facts.last_in_front,
    })
}

/// A person at a tab.
#[derive(Debug, Clone, Copy)]
struct Use {
    last_input: Option<Ms>,
    last_in_front: Option<Ms>,
}

impl Use {
    fn is_newer_than(self, before: Use) -> bool {
        self.last_input > before.last_input || self.last_in_front > before.last_in_front
    }
}

/// Does nothing run in the tab now? What cannot be read may be something.
async fn holds_nothing(tab: &Tab) -> bool {
    let Some(root) = tab.root() else {
        return true;
    };
    let mut panes = PaneLook::take_fresh(&[root]).await.panes(&[root]).await;
    let holds = panes.remove(&root);
    matches!(holds, Some(Ok(PaneHolds::NoClaude { program: None }))) || tab.root().is_none()
}

fn what_came_of(outcome: &GracefulExitOutcome, tab_is_gone: bool) -> Ending {
    match outcome {
        GracefulExitOutcome::Exited { .. } => Ending::Closed,
        GracefulExitOutcome::CloseOutcomeUnknown { .. } if tab_is_gone => Ending::Closed,
        GracefulExitOutcome::CloseOutcomeUnknown { .. }
        | GracefulExitOutcome::CloseRefused { .. }
        | GracefulExitOutcome::NoLiveClaude => Ending::Emptied,
        GracefulExitOutcome::ExitStuck { .. } => Ending::Failed { stuck: true },
        GracefulExitOutcome::Refused { .. }
        | GracefulExitOutcome::NoCloseAuthority { .. }
        | GracefulExitOutcome::ProbeUnavailable { .. }
        | GracefulExitOutcome::WriteFailed { .. } => Ending::Failed { stuck: false },
    }
}

/// On the session's record, for the views that show it.
fn note(here: &Here, tab: &Tab, outcome: &GracefulExitOutcome) {
    if let Some(word) = outcome_word(outcome) {
        here.store.set_wind_down_outcome(
            tab.claude_session_id(),
            word,
            CloseArm::FinishedClose.word(),
            super::now(),
        );
    }
    if claude_was_observed(outcome) {
        crate::mcp::steward::record_claude_seen(&tab.id);
    }
}

/// Its session has left, and nothing runs in the shell that may be left of the
/// tab.
async fn remove_left_over_tab(here: &Here, tab: &Tab) -> Ending {
    let (manager, id) = (here.manager.clone(), tab.id.clone());
    let closed = spawn_blocking_tracked(move || manager.close(&id)).await;
    if let Ok(Err(why)) = &closed {
        warn!(tab = %tab.id, %why, "closing: the tab of an ended session did not close");
    }
    match here.manager.get(&tab.id) {
        None => Ending::Removed,
        Some(_) => Ending::Failed { stuck: false },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_lifecycle::closing::Holds;

    #[test]
    fn only_a_decided_close_makes_a_proof_and_only_for_its_own_tab() {
        let decision = |step| Decision {
            step,
            row: 9,
            reason: None,
            reasons: Vec::new(),
            since: None,
            closes_at: None,
            take_back: None,
            holds: Holds::default(),
        };
        for step in [Step::Elsewhere, Step::NotFinished, Step::Wait, Step::List] {
            let proof = GuardClose::decided(&decision(step), "s", "t");
            assert_eq!(proof, None, "{step:?}");
        }
        let proof = GuardClose::decided(&decision(Step::Close), "s", "t").unwrap();
        assert_eq!((proof.session_id(), proof.terminal_id()), ("s", "t"));
    }

    #[test]
    fn whoever_comes_after_the_look_is_seen() {
        let used = |last_input, last_in_front| Use {
            last_input,
            last_in_front,
        };
        let before = used(Some(5), None);
        for (now, came) in [
            (used(Some(5), None), false),
            // Never typed in: the facts then hold when the tab was opened.
            (used(None, None), false),
            (used(Some(6), None), true),
            (used(Some(5), Some(1)), true),
        ] {
            assert_eq!(now.is_newer_than(before), came, "{now:?}");
        }
        let in_front = used(Some(5), Some(1));
        assert!(!in_front.is_newer_than(in_front));
    }

    #[test]
    fn only_a_session_that_is_still_there_counts_as_a_failure() {
        use GracefulExitOutcome as Outcome;
        let pids = || vec![7];
        let exited = Outcome::Exited {
            waited_ms: 900,
            claude_pids: pids(),
        };
        let unknown = Outcome::CloseOutcomeUnknown {
            waited_ms: 900,
            claude_pids: pids(),
            detail: String::new(),
        };
        let refused = Outcome::CloseRefused {
            waited_ms: 900,
            claude_pids: pids(),
            reason: String::new(),
        };
        let stuck = Outcome::ExitStuck {
            waited_ms: 60_000,
            claude_pids: pids(),
            last_probe_unreadable: false,
        };
        let not_typed = Outcome::Refused {
            reason: String::new(),
            claude_pids: pids(),
        };
        let unread = Outcome::ProbeUnavailable {
            detail: String::new(),
        };
        for (outcome, gone, ending) in [
            (&exited, true, Ending::Closed),
            (&unknown, true, Ending::Closed),
            (&unknown, false, Ending::Emptied),
            (&refused, false, Ending::Emptied),
            (&Outcome::NoLiveClaude, false, Ending::Emptied),
            (&stuck, false, Ending::Failed { stuck: true }),
            (&not_typed, false, Ending::Failed { stuck: false }),
            (&unread, false, Ending::Failed { stuck: false }),
        ] {
            assert_eq!(what_came_of(outcome, gone), ending, "{outcome:?}");
        }
    }
}
