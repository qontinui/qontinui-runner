//! How a stream-json session restarted in place gets its conversation back.
//!
//! Plan `2026-12-26-structured-crash-resume-and-interrupt-race`, Design
//! decision 4. A restart that stays on its account resumes the dead child's own
//! CLI session, so nothing is lost; the replay of the runner's stored history
//! is the fallback, and what a rotated account gets.
//!
//! Only the choices live here, free of any process or database;
//! `ClaudeSession::restart_in_place` carries them out.

use super::runner::CliSessionContext;
use crate::ai_provider::AccountChoice;
use crate::session::structured_exit::RestartCause;

/// Where a restarted session's conversation comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Conversation {
    /// `--resume` the dead child's CLI session on the account that holds it
    /// (`None`: the ambient default account).
    Resumed(Option<AccountChoice>),
    /// The history the runner stored, sent as a prompt.
    Replayed(String),
    /// There is none.
    Empty,
}

impl Conversation {
    /// How the respawn names its CLI session: a resume keeps the dead child's
    /// id; anything else mints a new one (`None`).
    pub(super) fn cli_session(&self, dead_cli_session_id: &str) -> Option<CliSessionContext> {
        matches!(self, Conversation::Resumed(_)).then(|| CliSessionContext {
            cli_session_id: dead_cli_session_id.to_string(),
            is_resume: true,
        })
    }
}

/// Choose the conversation of a restart. `resumable` names the account holding
/// the CLI session, or why it cannot be resumed; `history` is the replay
/// prompt, `None` when nothing was stored. `Err` when the restart must not
/// happen: a crash whose conversation is gone would come back as a different
/// session under the same name.
pub(super) fn choose(
    rotate_account: bool,
    cause: RestartCause,
    resumable: impl FnOnce() -> Result<Option<AccountChoice>, String>,
    history: impl FnOnce() -> Result<Option<String>, String>,
) -> Result<Conversation, String> {
    if !rotate_account {
        match resumable() {
            Ok(account) => return Ok(Conversation::Resumed(account)),
            Err(why) => tracing::info!("cannot resume the CLI session, replaying instead: {why}"),
        }
    }
    match (history(), cause) {
        (Ok(Some(replay)), _) => Ok(Conversation::Replayed(replay)),
        (Ok(None), RestartCause::NamedFailure) => Ok(Conversation::Empty),
        (Err(why), RestartCause::NamedFailure) => Err(why),
        (no_history, RestartCause::Crash { .. }) => {
            if let Err(why) = no_history {
                tracing::warn!("no conversation history to replay: {why}");
            }
            Err("its conversation could not be restored".to_string())
        }
    }
}

/// What goes into the restarted session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Delivery {
    /// Sent at once, which starts a turn.
    pub turn: Option<String>,
    /// Kept for the operator's next message, which starts none.
    pub with_next_message: Option<String>,
}

const CONTINUE_PROMPT: &str =
    "[SYSTEM NOTE: This session's process stopped unexpectedly in the middle of your turn and was \
     restarted. The conversation above is complete. Check the state of any command or edit that \
     was under way before repeating it, then continue where you left off.]";

/// Decide what a restart sends. `unsent` are messages the operator queued
/// behind the turn the crash ended: the CLI never saw them, so its own
/// transcript does not hold them.
///
/// A crash with no turn running starts none: the operator asked for nothing,
/// and the last turn may be one they interrupted.
pub(super) fn delivery(
    conversation: &Conversation,
    cause: RestartCause,
    unsent: Vec<String>,
) -> Delivery {
    let continues = match cause {
        RestartCause::NamedFailure => true,
        RestartCause::Crash { turn_in_progress } => turn_in_progress,
    };
    let text = match conversation {
        Conversation::Resumed(_) => {
            let note = continues.then(|| CONTINUE_PROMPT.to_string());
            let parts: Vec<String> = note.into_iter().chain(unsent).collect();
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        }
        Conversation::Replayed(replay) if continues => Some(replay.clone()),
        Conversation::Replayed(replay) => Some(format!(
            "{replay}\n\n[SYSTEM NOTE: That was the earlier conversation. The user's new message \
             follows; respond to it.]"
        )),
        Conversation::Empty => None,
    };
    if continues {
        Delivery {
            turn: text,
            with_next_message: None,
        }
    } else {
        Delivery {
            turn: None,
            with_next_message: text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: RestartCause = RestartCause::Crash {
        turn_in_progress: false,
    };
    const MID_TURN: RestartCause = RestartCause::Crash {
        turn_in_progress: true,
    };

    fn account() -> AccountChoice {
        AccountChoice::Pinned("/acct/a".into())
    }

    /// A restart on the same account resumes the CLI's own session and never
    /// reads the stored history.
    #[test]
    fn a_resumable_session_is_resumed_not_replayed() {
        for cause in [IDLE, MID_TURN, RestartCause::NamedFailure] {
            let chosen = choose(
                false,
                cause,
                || Ok(Some(account())),
                || panic!("history is not read when the CLI session resumes"),
            );
            assert_eq!(chosen, Ok(Conversation::Resumed(Some(account()))));
        }
    }

    /// Chat boot recovery finds a session by its CLI id, so a resume keeps it.
    #[test]
    fn a_resume_keeps_the_cli_session_id() {
        use super::super::runner::{cli_session_pin, CliPin};
        let resumed = Conversation::Resumed(None).cli_session("cli-1");
        assert_eq!(
            cli_session_pin(resumed.as_ref()),
            CliPin::Resume("cli-1".into())
        );
        let replayed = Conversation::Replayed("history".into()).cli_session("cli-1");
        assert!(replayed.is_none());
    }

    #[test]
    fn a_session_that_cannot_be_resumed_is_replayed() {
        for cause in [IDLE, MID_TURN, RestartCause::NamedFailure] {
            let chosen = choose(
                false,
                cause,
                || Err("no transcript".into()),
                || Ok(Some("history".into())),
            );
            assert_eq!(chosen, Ok(Conversation::Replayed("history".into())));
        }
    }

    /// The transcript belongs to the account being left.
    #[test]
    fn a_rotated_restart_replays_without_asking_for_a_resume() {
        let chosen = choose(
            true,
            RestartCause::NamedFailure,
            || panic!("another account cannot resume it"),
            || Ok(Some("history".into())),
        );
        assert_eq!(chosen, Ok(Conversation::Replayed("history".into())));
    }

    #[test]
    fn a_crash_whose_conversation_is_gone_is_not_restarted() {
        for cause in [IDLE, MID_TURN] {
            for history in [Ok(None), Err("no PG connection".to_string())] {
                let refused = choose(false, cause, || Err("no transcript".into()), || history);
                assert_eq!(
                    refused,
                    Err("its conversation could not be restored".to_string())
                );
            }
        }
        // A named failure restarts as it always did.
        let named = RestartCause::NamedFailure;
        assert_eq!(
            choose(false, named, || Err("gone".into()), || Ok(None)),
            Ok(Conversation::Empty)
        );
        assert_eq!(
            choose(false, named, || Err("gone".into()), || Err("no PG".into())),
            Err("no PG".to_string())
        );
    }

    #[test]
    fn a_crash_mid_turn_continues_the_turn() {
        let resumed = delivery(&Conversation::Resumed(None), MID_TURN, Vec::new());
        assert_eq!(resumed.turn.as_deref(), Some(CONTINUE_PROMPT));
        assert_eq!(resumed.with_next_message, None);

        let replayed = delivery(
            &Conversation::Replayed("history".into()),
            MID_TURN,
            Vec::new(),
        );
        assert_eq!(replayed.turn.as_deref(), Some("history"));
        assert_eq!(replayed.with_next_message, None);
    }

    /// A message queued behind the crashed turn is not in the CLI's transcript.
    #[test]
    fn a_resume_delivers_the_messages_the_cli_never_got() {
        let sent = delivery(
            &Conversation::Resumed(None),
            MID_TURN,
            vec!["then run the tests".into()],
        );
        assert_eq!(
            sent.turn,
            Some(format!("{CONTINUE_PROMPT}\n\nthen run the tests"))
        );
    }

    #[test]
    fn an_idle_restart_starts_no_turn() {
        assert_eq!(
            delivery(&Conversation::Resumed(None), IDLE, Vec::new()),
            Delivery::default()
        );
        let replayed = delivery(&Conversation::Replayed("history".into()), IDLE, Vec::new());
        assert_eq!(replayed.turn, None);
        assert!(replayed
            .with_next_message
            .is_some_and(|kept| kept.starts_with("history")));
    }
}
