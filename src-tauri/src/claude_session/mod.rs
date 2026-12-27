//! Interactive Claude CLI session management.
//!
//! This module provides bidirectional communication with Claude CLI using the
//! stream-json protocol. It replaces the one-shot subprocess model with an
//! interactive session that supports:
//!
//! - Multiple turns within a single CLI process
//! - User messages sent during execution
//! - Message queuing when the AI is processing
//! - Interrupt support for stopping mid-turn
//! - Autonomous-to-interactive context switching

pub mod coord_register;
pub mod dispatcher;
pub mod federation;
pub(crate) mod heartbeat;
pub mod manager;
pub mod outgoing; // Text on its way to the CLI, and whether each part is already in the stored history (plan 2026-12-26-crash-restart-replay-ordering-gaps, Phase 1)
pub(crate) mod pane_row_owner;
pub mod permission; // Typed permission requests: the by-subtype control-request answerer (plan 2026-09-20-ai-session-handling-is-claude-shaped, Phase 9)
mod restored_conversation; // What an in-place restart restores and sends (plan 2026-12-26-structured-crash-resume-and-interrupt-race, Phase 1)
pub mod resume;
pub mod runner;
pub mod session;
pub mod session_handle;
pub mod spawn_preconditions;
pub mod state;
pub mod tool_policy_args;
pub mod trust_gate;
mod turn_start; // The one place a turn starts, and the hold that keeps one from starting while an interrupt is written (plan 2026-12-26-structured-crash-resume-and-interrupt-race, Phase 2)
pub mod worker_message;
pub mod workspace_trust;
pub mod writer;

pub use manager::{SessionManager, WorkdirTaskRun};
pub use session::ClaudeSession;
pub use state::SessionState;
