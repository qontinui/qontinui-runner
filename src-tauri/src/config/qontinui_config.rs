//! Descriptions of states and transitions for the AI verification agent
//!
//! They let an agent explore an application with the state machine and check that
//! what it sees matches what was expected. A project sent to `/rag/import` is read
//! by `crate::rag::QontinuiConfig`, not by a type in this file.

use serde::{Deserialize, Serialize};

/// Rich description for a state in the state machine.
///
/// Provides context for an AI verification agent to understand what a state
/// represents and how to verify it matches expectations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct StateDescription {
    /// Brief description of the state (1-2 sentences)
    pub summary: String,
    /// UI elements that should be visible in this state (e.g., "Login button", "Username field")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_elements: Option<Vec<String>>,
    /// UI elements that should NOT be visible in this state - helps detect error dialogs or wrong states
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unexpected_elements: Option<Vec<String>>,
    /// Business context - what the user is trying to accomplish when in this state
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_goal: Option<String>,
    /// Custom hints for AI verification - specific things to check or look for
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_prompt: Option<String>,
}

/// Rich description for a transition between states.
///
/// Provides context for an AI verification agent to understand what a transition
/// accomplishes and how to verify it completed successfully.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TransitionDescription {
    /// What this transition accomplishes (e.g., "Navigate from login to dashboard")
    pub intent: String,
    /// Conditions that must be true before this transition can occur
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preconditions: Option<Vec<String>>,
    /// Conditions that should be true after this transition completes
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postconditions: Option<Vec<String>>,
    /// Known ways this transition can fail (e.g., "Authentication error", "Server unavailable")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_modes: Option<Vec<String>>,
    /// Typical duration of this transition in milliseconds - helps detect performance issues
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_duration_ms: Option<u64>,
}
