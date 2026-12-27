//! Text on its way to a session's CLI, and where each part of it came from.
//!
//! A restart must deliver what the old CLI never got to, next to a stored
//! history that may already hold some of it. The words alone cannot tell which:
//! people repeat themselves. So every text carries its origin from the door it
//! came in by.
//!
//! Plan `2026-12-26-crash-restart-replay-ordering-gaps`, Phase 1.

use super::resume::{ConversationTurn, TurnRole};

/// Whether the door a message came in by put a copy into the task run's
/// `output_log`, which is what a replayed history is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogCopy {
    Stored,
    NotStored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The earlier conversation, replayed. A later replay contains it.
    History,
    /// A message whose copy is in the `output_log`.
    Stored,
    /// A runner's note that is about the turn it goes in with, or that the
    /// `output_log` has as a note.
    Note,
    /// Anything else: only this text says it.
    Unstored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    origin: Origin,
    text: String,
}

/// One user message to the CLI: its parts, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outgoing(Vec<Part>);

impl Outgoing {
    fn part(origin: Origin, text: impl Into<String>) -> Self {
        Self(vec![Part {
            origin,
            text: text.into(),
        }])
    }

    /// The earlier conversation, with whatever introduces it.
    pub fn history(text: impl Into<String>) -> Self {
        Self::part(Origin::History, text)
    }

    /// What somebody typed or a program asked for.
    pub fn message(text: impl Into<String>, copy: LogCopy) -> Self {
        let origin = match copy {
            LogCopy::Stored => Origin::Stored,
            LogCopy::NotStored => Origin::Unstored,
        };
        Self::part(origin, text)
    }

    /// A runner's note that nobody misses once its turn is over.
    pub fn note(text: impl Into<String>) -> Self {
        Self::part(Origin::Note, text)
    }

    /// A prompt that a program wrote, or a note that must not get lost.
    pub fn unstored(text: impl Into<String>) -> Self {
        Self::part(Origin::Unstored, text)
    }

    /// This, with `next` behind it.
    #[must_use]
    pub fn then(mut self, next: Self) -> Self {
        self.0.extend(next.0);
        self
    }

    pub fn text(&self) -> String {
        let parts: Vec<&str> = self.0.iter().map(|part| part.text.as_str()).collect();
        parts.join("\n\n")
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn has_history(&self) -> bool {
        self.0.iter().any(|part| part.origin == Origin::History)
    }

    pub fn drop_history(&mut self) {
        self.0.retain(|part| part.origin != Origin::History);
    }

    /// Drop what a CLI does not need that is given `history`, for a turn that is
    /// over.
    pub fn drop_known_from(&mut self, history: &[ConversationTurn]) {
        self.0.retain(|part| match part.origin {
            Origin::History => history.is_empty(),
            Origin::Note => false,
            Origin::Stored => !history.iter().any(|turn| is_copy(turn, &part.text)),
            Origin::Unstored => true,
        });
    }

    /// The texts whose copy is in the `output_log`.
    pub fn stored_texts(&self) -> impl Iterator<Item = &str> {
        self.0
            .iter()
            .filter(|part| part.origin == Origin::Stored)
            .map(|part| part.text.as_str())
    }
}

/// Whether `turn` is the stored copy of `text`. The history is read back trimmed.
pub fn is_copy(turn: &ConversationTurn, text: &str) -> bool {
    turn.role == TurnRole::User && turn.content.trim() == text.trim()
}

/// `messages` without their replayed history, which a new replay contains. One
/// that was nothing else goes away.
pub fn without_history(mut messages: Vec<Outgoing>) -> Vec<Outgoing> {
    messages.iter_mut().for_each(Outgoing::drop_history);
    messages.retain(|message| !message.is_empty());
    messages
}

#[cfg(test)]
mod tests {
    /// Only a door that writes the `output_log` may call a message stored. A
    /// wrong answer loses the message's turn in a replay, or sends it twice.
    #[test]
    fn only_the_doors_that_store_a_message_say_so() {
        for (door, source, stores) in [
            (
                "ai_session",
                include_str!("../commands/ai_session.rs"),
                true,
            ),
            (
                "backend_relay",
                include_str!("../mcp/backend_relay.rs"),
                true,
            ),
            ("task_runs", include_str!("../mcp/task_runs.rs"), true),
            ("sessions", include_str!("../mcp/sessions.rs"), false),
            ("worker_message", include_str!("worker_message.rs"), false),
            (
                "conductor",
                include_str!("../orchestration_loop/conductor.rs"),
                false,
            ),
            (
                "executor",
                include_str!("../orchestration_loop/ai_session_executor.rs"),
                false,
            ),
        ] {
            assert!(source.contains("LogCopy::NotStored"), "{door}");
            assert_eq!(source.contains("LogCopy::Stored"), stores, "{door}");
        }
        // Boot recovery's first prompt is a replay.
        let boot = include_str!("../commands/ai_session.rs");
        assert!(boot.contains("Outgoing::history(summary)"));
    }
}
