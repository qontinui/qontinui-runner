//! Session state machine for interactive Claude CLI sessions.
//!
//! States: Created → Initializing → Ready ⇄ Processing → Ready
//!                                        ↘ Interrupting → Ready
//! Any state → Closing → Closed

use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::{Arc, Mutex};

/// Session lifecycle states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// Session created but CLI not yet spawned.
    Created,
    /// CLI spawned, waiting for init handshake.
    Initializing,
    /// Ready to accept user messages.
    Ready,
    /// Processing a turn (waiting for result).
    Processing,
    /// Interrupt requested, waiting for CLI to acknowledge.
    Interrupting,
    /// Currently in the kill -> spawn transition for worktree promotion.
    /// The old CLI process has been terminated and a new one is being
    /// respawned with `cwd` set to a freshly-created git worktree path.
    Promoting,
    /// Graceful shutdown in progress.
    Closing,
    /// Session fully closed.
    Closed,
}

impl fmt::Display for SessionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionState::Created => write!(f, "created"),
            SessionState::Initializing => write!(f, "initializing"),
            SessionState::Ready => write!(f, "ready"),
            SessionState::Processing => write!(f, "processing"),
            SessionState::Interrupting => write!(f, "interrupting"),
            SessionState::Promoting => write!(f, "promoting"),
            SessionState::Closing => write!(f, "closing"),
            SessionState::Closed => write!(f, "closed"),
        }
    }
}

impl SessionState {
    /// Whether the session can accept a new user message.
    pub fn can_send_message(&self) -> bool {
        matches!(self, SessionState::Ready | SessionState::Processing)
    }

    /// Whether the session can be interrupted.
    pub fn can_interrupt(&self) -> bool {
        matches!(self, SessionState::Processing)
    }

    /// Whether the session is terminal.
    pub fn is_terminal(&self) -> bool {
        matches!(self, SessionState::Closed)
    }

    /// Whether the session is active (not closed/closing).
    pub fn is_active(&self) -> bool {
        !matches!(self, SessionState::Closing | SessionState::Closed)
    }

    /// Whether the CLI is starting or on a turn, so silence from it is worth a
    /// heartbeat.
    pub fn is_working(&self) -> bool {
        matches!(
            self,
            SessionState::Created | SessionState::Initializing | SessionState::Processing
        )
    }

    /// Whether the session is currently promoting to a worktree
    /// (kill -> respawn transition in progress).
    pub fn is_promoting(&self) -> bool {
        matches!(self, SessionState::Promoting)
    }

    /// Convert to the string used in frontend events.
    pub fn as_event_str(&self) -> &str {
        match self {
            SessionState::Created => "created",
            SessionState::Initializing => "initializing",
            SessionState::Ready => "ready",
            SessionState::Processing => "processing",
            SessionState::Interrupting => "interrupting",
            SessionState::Promoting => "promoting",
            SessionState::Closing => "closing",
            SessionState::Closed => "closed",
        }
    }
}

/// Thread-safe state tracker with transition validation.
#[derive(Debug, Clone)]
pub struct SessionStateTracker {
    state: Arc<Mutex<SessionState>>,
}

impl SessionStateTracker {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(SessionState::Created)),
        }
    }

    /// Whether `other` is a clone of this tracker — the same session
    /// instance. A restart under the same session id gets a new tracker.
    pub fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }

    /// Get the current state.
    pub fn get(&self) -> SessionState {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Attempt a state transition. Returns Ok(new_state) or Err with reason.
    pub fn transition(&self, to: SessionState) -> Result<SessionState, String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let from = *guard;

        if is_valid_transition(from, to) {
            *guard = to;
            Ok(to)
        } else {
            Err(format!("Invalid state transition: {} -> {}", from, to))
        }
    }

    /// The interrupt could not be written, so its turn is still running: back
    /// from `Interrupting` to `Processing`. Returns whether it changed the
    /// state; from any other state (the turn ended meanwhile) it does nothing.
    ///
    /// Not a pair in `is_valid_transition`: nothing else may take a session
    /// back out of an interrupt.
    pub fn revert_unsent_interrupt(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let interrupting = *guard == SessionState::Interrupting;
        if interrupting {
            *guard = SessionState::Processing;
        }
        interrupting
    }

    /// Force transition to Closing/Closed (always valid from any state).
    pub fn force_close(&self) -> SessionState {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != SessionState::Closed {
            *guard = SessionState::Closed;
        }
        SessionState::Closed
    }
}

/// Check if a state transition is valid.
fn is_valid_transition(from: SessionState, to: SessionState) -> bool {
    use SessionState::*;
    matches!(
        (from, to),
        // Normal flow
        (Created, Initializing)
            | (Initializing, Ready)
            | (Ready, Processing)
            | (Processing, Ready)
            | (Interrupting, Ready)
            // Interrupt
            | (Processing, Interrupting)
            // Worktree promotion (kill -> respawn). Only valid from Ready;
            // returns to Ready after a fresh CLI hands off via init handshake.
            | (Ready, Promoting)
            | (Promoting, Ready)
            // Closing from any active state
            | (Created, Closing)
            | (Initializing, Closing)
            | (Ready, Closing)
            | (Processing, Closing)
            | (Interrupting, Closing)
            | (Promoting, Closing)
            | (Closing, Closed)
            // Direct close from any state (force_close)
            | (Created, Closed)
            | (Initializing, Closed)
            | (Ready, Closed)
            | (Processing, Closed)
            | (Interrupting, Closed)
            | (Promoting, Closed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heartbeat_is_owed_only_while_the_cli_works() {
        for s in [
            SessionState::Created,
            SessionState::Initializing,
            SessionState::Processing,
        ] {
            assert!(s.is_working(), "{s}");
        }
        for s in [
            SessionState::Ready,
            SessionState::Interrupting,
            SessionState::Promoting,
            SessionState::Closing,
            SessionState::Closed,
        ] {
            assert!(!s.is_working(), "{s}");
        }
    }

    #[test]
    fn test_normal_lifecycle() {
        let tracker = SessionStateTracker::new();
        assert_eq!(tracker.get(), SessionState::Created);

        tracker.transition(SessionState::Initializing).unwrap();
        assert_eq!(tracker.get(), SessionState::Initializing);

        tracker.transition(SessionState::Ready).unwrap();
        assert_eq!(tracker.get(), SessionState::Ready);

        tracker.transition(SessionState::Processing).unwrap();
        assert_eq!(tracker.get(), SessionState::Processing);

        tracker.transition(SessionState::Ready).unwrap();
        assert_eq!(tracker.get(), SessionState::Ready);
    }

    #[test]
    fn test_interrupt_flow() {
        let tracker = SessionStateTracker::new();
        tracker.transition(SessionState::Initializing).unwrap();
        tracker.transition(SessionState::Ready).unwrap();
        tracker.transition(SessionState::Processing).unwrap();
        tracker.transition(SessionState::Interrupting).unwrap();
        assert_eq!(tracker.get(), SessionState::Interrupting);
        tracker.transition(SessionState::Ready).unwrap();
        assert_eq!(tracker.get(), SessionState::Ready);
    }

    #[test]
    fn an_unsent_interrupt_reverts_only_from_interrupting() {
        use SessionState::*;
        let paths: [&[SessionState]; 8] = [
            &[],
            &[Initializing],
            &[Initializing, Ready],
            &[Initializing, Ready, Processing],
            &[Initializing, Ready, Processing, Interrupting],
            &[Initializing, Ready, Promoting],
            &[Closing],
            &[Closed],
        ];
        for path in paths {
            let tracker = SessionStateTracker::new();
            for state in path {
                tracker.transition(*state).unwrap();
            }
            let before = tracker.get();
            let reverted = tracker.revert_unsent_interrupt();
            assert_eq!(reverted, before == Interrupting, "from {before}");
            let after = if reverted { Processing } else { before };
            assert_eq!(tracker.get(), after, "from {before}");
        }
        assert!(
            !is_valid_transition(Interrupting, Processing),
            "only the revert may do this"
        );
    }

    #[test]
    fn test_invalid_transition() {
        let tracker = SessionStateTracker::new();
        assert!(tracker.transition(SessionState::Ready).is_err());
        assert!(tracker.transition(SessionState::Processing).is_err());
    }

    #[test]
    fn test_force_close() {
        let tracker = SessionStateTracker::new();
        tracker.transition(SessionState::Initializing).unwrap();
        tracker.transition(SessionState::Ready).unwrap();
        tracker.transition(SessionState::Processing).unwrap();
        let state = tracker.force_close();
        assert_eq!(state, SessionState::Closed);
        assert_eq!(tracker.get(), SessionState::Closed);
    }

    #[test]
    fn test_promoting_flow() {
        // Ready -> Promoting -> Ready (worktree promotion happy path).
        let tracker = SessionStateTracker::new();
        tracker.transition(SessionState::Initializing).unwrap();
        tracker.transition(SessionState::Ready).unwrap();
        tracker.transition(SessionState::Promoting).unwrap();
        assert_eq!(tracker.get(), SessionState::Promoting);
        assert!(tracker.get().is_promoting());
        assert!(tracker.get().is_active());
        tracker.transition(SessionState::Ready).unwrap();
        assert_eq!(tracker.get(), SessionState::Ready);
    }

    #[test]
    fn test_promoting_only_from_ready() {
        // Cannot enter Promoting from Processing or Initializing.
        let tracker = SessionStateTracker::new();
        tracker.transition(SessionState::Initializing).unwrap();
        assert!(tracker.transition(SessionState::Promoting).is_err());

        tracker.transition(SessionState::Ready).unwrap();
        tracker.transition(SessionState::Processing).unwrap();
        assert!(tracker.transition(SessionState::Promoting).is_err());
    }

    #[test]
    fn test_promoting_can_force_close() {
        // force_close works from Promoting (e.g. respawn fails, caller aborts).
        let tracker = SessionStateTracker::new();
        tracker.transition(SessionState::Initializing).unwrap();
        tracker.transition(SessionState::Ready).unwrap();
        tracker.transition(SessionState::Promoting).unwrap();
        let state = tracker.force_close();
        assert_eq!(state, SessionState::Closed);
    }

    #[test]
    fn test_close_from_any_state() {
        // Can close from any state
        for initial in &[
            SessionState::Created,
            SessionState::Initializing,
            SessionState::Ready,
            SessionState::Processing,
            SessionState::Interrupting,
            SessionState::Promoting,
        ] {
            let tracker = SessionStateTracker::new();
            // Get to the desired state
            match initial {
                SessionState::Created => {}
                SessionState::Initializing => {
                    tracker.transition(SessionState::Initializing).unwrap();
                }
                SessionState::Ready => {
                    tracker.transition(SessionState::Initializing).unwrap();
                    tracker.transition(SessionState::Ready).unwrap();
                }
                SessionState::Processing => {
                    tracker.transition(SessionState::Initializing).unwrap();
                    tracker.transition(SessionState::Ready).unwrap();
                    tracker.transition(SessionState::Processing).unwrap();
                }
                SessionState::Interrupting => {
                    tracker.transition(SessionState::Initializing).unwrap();
                    tracker.transition(SessionState::Ready).unwrap();
                    tracker.transition(SessionState::Processing).unwrap();
                    tracker.transition(SessionState::Interrupting).unwrap();
                }
                SessionState::Promoting => {
                    tracker.transition(SessionState::Initializing).unwrap();
                    tracker.transition(SessionState::Ready).unwrap();
                    tracker.transition(SessionState::Promoting).unwrap();
                }
                _ => {}
            }
            assert!(tracker.transition(SessionState::Closed).is_ok());
        }
    }
}
