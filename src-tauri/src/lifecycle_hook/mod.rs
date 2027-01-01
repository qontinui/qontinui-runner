//! The pure half of the lifecycle hook ingest: what the runner keeps of a
//! Claude Code hook payload, what it means, and whether hooks are reaching the
//! runner at all.
//!
//! Plan
//! `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`,
//! Phases 3 and 4. The runner's `--settings` carrier registers `type: "http"`
//! hooks that POST the CLI's own payload to `/lifecycle/hook/{event}`. That
//! payload carries free text the runner must never keep (`prompt`,
//! `tool_input`, `message`, `last_assistant_message`), so [`project`] reduces
//! it to [`HookPayload`] the moment it parses and the parsed value is dropped.
//!
//! No I/O and no clock, so `runner-repo-tests/tests/claude_event_fixtures.rs` drives the very
//! projection the route runs.

use serde_json::Value;
use session_lifecycle::verdict::{EndReason, HookSignal, NeedsYouReason};

mod delivery;
pub use delivery::{
    hook_delivery, unprobed_cli_version, Carrier, DeliveryEvidence, HookDelivery,
    ABSENT_AFTER_SUBMIT_MS, PROBED_CLI_VERSIONS,
};

/// Largest body the route reads. Large enough for a `PermissionRequest` whose
/// `tool_input` holds a whole file; a larger body is dropped whole.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Cap, in characters, on every projected string.
pub const MAX_FIELD_CHARS: usize = 128;

/// Every event the carrier registers as an http hook, and so every
/// `{event}` the route accepts.
pub const EVENTS: [&str; 11] = [
    "Stop",
    "StopFailure",
    "SubagentStop",
    "Notification",
    "PermissionRequest",
    "UserPromptSubmit",
    "PreCompact",
    "PostCompact",
    "SessionEnd",
    "PreToolUse",
    "PostToolUse",
];

/// The registered event `name` spells, or `None`.
pub fn known_event(name: &str) -> Option<&'static str> {
    EVENTS.into_iter().find(|e| *e == name)
}

/// What survives of one payload. Every string is a bounded identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookPayload {
    pub event: &'static str,
    /// Which conversation the event is about.
    pub session_id: Option<String>,
    pub notification_type: Option<String>,
    /// `error`, else `error_type`.
    pub error: Option<String>,
    pub reason: Option<String>,
    /// The payload names an `agent_id`: a subagent's event. The value is not
    /// kept.
    pub is_subagent: bool,
}

/// Why a body did not project. Each is a counter on the route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionError {
    Oversize,
    /// Not a JSON object, or it names another event than the URL.
    Malformed,
}

/// Every value the CLI sends in the projected fields, and nothing that could
/// smuggle prose: no whitespace, quotes or path separators.
fn ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')
}

/// Read `key` as a bounded identifier. An over-long or ill-formed value is
/// dropped, never truncated: a truncated identifier is a different one.
fn ident(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    let raw = obj.get(key)?.as_str()?.trim();
    let ok =
        !raw.is_empty() && raw.chars().count() <= MAX_FIELD_CHARS && raw.chars().all(ident_char);
    ok.then(|| raw.to_string())
}

/// Project one request body posted for `event`.
pub fn project(event: &'static str, body: &[u8]) -> Result<HookPayload, ProjectionError> {
    if body.len() > MAX_BODY_BYTES {
        return Err(ProjectionError::Oversize);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| ProjectionError::Malformed)?;
    let obj = value.as_object().ok_or(ProjectionError::Malformed)?;
    if ident(obj, "hook_event_name").as_deref() != Some(event) {
        return Err(ProjectionError::Malformed);
    }
    Ok(HookPayload {
        event,
        session_id: ident(obj, "session_id"),
        notification_type: ident(obj, "notification_type"),
        error: ident(obj, "error").or_else(|| ident(obj, "error_type")),
        reason: ident(obj, "reason"),
        is_subagent: obj.get("agent_id").is_some_and(|v| !v.is_null()),
    })
}

/// What an event says about the TOP-LEVEL turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Meaning {
    Signal(HookSignal),
    /// A `StopFailure`; the caller owns the one classifier of its error word.
    Failed {
        error: Option<String>,
    },
    /// Proof that hooks arrive, and nothing about the state.
    DeliveryOnly,
}

impl HookPayload {
    pub fn meaning(&self) -> Meaning {
        if self.is_subagent {
            return Meaning::DeliveryOnly;
        }
        Meaning::Signal(match self.event {
            "UserPromptSubmit" => HookSignal::PromptSubmitted,
            "Stop" => HookSignal::TurnEnded,
            "StopFailure" => {
                return Meaning::Failed {
                    error: self.error.clone(),
                }
            }
            "PreToolUse" | "PostToolUse" => HookSignal::ToolActivity,
            "PreCompact" => HookSignal::CompactStarted,
            "PostCompact" => HookSignal::CompactEnded,
            "Notification" => match self.notification_type.as_deref() {
                Some("permission_prompt") => HookSignal::PermissionPrompt,
                Some("idle_prompt") => HookSignal::IdlePrompt,
                Some("elicitation_dialog") => HookSignal::Ask(NeedsYouReason::Elicitation),
                Some("agent_needs_input") => HookSignal::Ask(NeedsYouReason::Question),
                _ => return Meaning::DeliveryOnly,
            },
            "SessionEnd" => match EndReason::from_wire(self.reason.as_deref().unwrap_or("")) {
                // The process stays, at the prompt of a different conversation.
                EndReason::Clear | EndReason::Resume => HookSignal::TurnEnded,
                why => HookSignal::Ended(why),
            },
            // `PermissionRequest` fires identically when the runner answers it
            // (D5): the permission pad, which knows the answer, raises the ask.
            _ => return Meaning::DeliveryOnly,
        })
    }
}

#[cfg(test)]
mod tests;
