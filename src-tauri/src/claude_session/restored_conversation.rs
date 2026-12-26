//! How a stream-json session restarted in place gets its conversation back.
//!
//! Plan `2026-12-26-structured-crash-resume-and-interrupt-race`, Design
//! decision 4. A restart that stays on its account resumes the dead child's own
//! CLI session, so nothing is lost; the replay of the runner's stored history
//! is the fallback, and what a rotated account gets.
//!
//! Only the choices live here, free of any process or database;
//! `ClaudeSession::restart_in_place` carries them out.

use super::resume::{build_replay_prompt, ConversationTurn, TurnRole};
use super::runner::CliSessionContext;
use super::turn_start::{Continues, Undelivered};
use crate::ai_provider::AccountChoice;
use crate::session::structured_exit::RestartCause;

/// Where a restarted session's conversation comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Conversation {
    /// `--resume` the dead child's CLI session on the account that holds it
    /// (`None`: the ambient default account).
    Resumed(Option<AccountChoice>),
    /// The history the runner stored (never empty), sent as a prompt.
    Replayed(Vec<ConversationTurn>),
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
/// the CLI session, or why it cannot be resumed; `history` is `None` when
/// nothing was stored. `Err` when the restart must not happen: a crash whose conversation is gone would come back as a different
/// session under the same name.
pub(super) fn choose(
    rotate_account: bool,
    cause: RestartCause,
    resumable: impl FnOnce() -> Result<Option<AccountChoice>, String>,
    history: impl FnOnce() -> Result<Option<Vec<ConversationTurn>>, String>,
) -> Result<Conversation, String> {
    if !rotate_account {
        match resumable() {
            Ok(account) => return Ok(Conversation::Resumed(account)),
            Err(why) => tracing::info!("cannot resume the CLI session, replaying instead: {why}"),
        }
    }
    match (history(), cause) {
        (Ok(Some(turns)), _) => Ok(Conversation::Replayed(turns)),
        (Ok(None), RestartCause::NamedFailure { .. }) => Ok(Conversation::Empty),
        (Err(why), RestartCause::NamedFailure { .. }) => Err(why),
        (no_history, RestartCause::Crash { .. }) => {
            if let Err(why) = no_history {
                tracing::warn!("no conversation history to replay: {why}");
            }
            Err("its conversation could not be restored".to_string())
        }
    }
}

/// What goes into the restarted session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Delivery {
    /// Sent at once, which starts a turn.
    pub turn: Option<String>,
    /// The replayed history when no turn is started: kept for the operator's
    /// next message.
    pub history_for_later: Option<String>,
    /// The undelivered messages then, kept for the same.
    pub messages_for_later: Option<String>,
    /// What `turn` still owes, should this CLI die before reading it too.
    pub if_unread: Undelivered,
}

const CONTINUE_PROMPT: &str =
    "[SYSTEM NOTE: This session's process stopped unexpectedly in the middle of your turn and was \
     restarted. The last steps of that turn may be missing above. Check the state of any command \
     or edit that was under way before repeating it, then continue where you left off.]";

const UNSEEN_MESSAGES_NOTE: &str =
    "[SYSTEM NOTE: That was the earlier conversation. You have not seen what follows; respond to \
     it.]";

const NEXT_MESSAGE_NOTE: &str =
    "[SYSTEM NOTE: That was the earlier conversation. The user's new message follows; respond to \
     it.]";

const STARTED_MESSAGES_NOTE: &str =
    "[SYSTEM NOTE: You had already started on what follows when the session stopped unexpectedly. \
     Check what is already done, then finish it.]";

/// Decide what a restart sends. Every undelivered message goes in exactly once,
/// after the conversation it belongs to; so does the message of the turn that is
/// continued, if a replayed history lacks it.
///
/// A turn is started only for work somebody asked for: the turn that was cut
/// off, or a message the CLI never got to. After an interrupt none is started,
/// because the operator had just stopped the session.
pub(super) fn delivery(
    conversation: &Conversation,
    cause: RestartCause,
    undelivered: Undelivered,
) -> Delivery {
    let Undelivered {
        messages,
        started,
        continues,
        interrupted,
    } = undelivered;
    let (interrupted, cut_off) = match cause {
        RestartCause::NamedFailure { turn_interrupted } => (interrupted || turn_interrupted, true),
        RestartCause::Crash { turn_in_progress } => (interrupted, turn_in_progress),
    };
    let continues = !interrupted
        && match continues {
            Continues::IfCutOff => cut_off,
            Continues::No => false,
            Continues::Yes => true,
        };
    let started = if continues { started } else { Vec::new() };
    let history = match conversation {
        Conversation::Replayed(turns) => without(turns, &messages),
        Conversation::Resumed(_) | Conversation::Empty => Vec::new(),
    };
    let replay = (!history.is_empty()).then(|| build_replay_prompt(&history, None));

    if !continues && (messages.is_empty() || interrupted) {
        return Delivery {
            turn: None,
            history_for_later: replay.map(|replay| format!("{replay}\n\n{NEXT_MESSAGE_NOTE}")),
            messages_for_later: (!messages.is_empty()).then(|| messages.join("\n\n")),
            if_unread: Undelivered::default(),
        };
    }

    let mut parts: Vec<String> = Vec::new();
    if matches!(conversation, Conversation::Resumed(_)) {
        // The CLI has the turn itself: continued, never sent again.
        if continues {
            parts.push(CONTINUE_PROMPT.to_string());
        }
    } else {
        parts.extend(replay);
        let lost = not_at_the_end_of(&history, &started);
        if !lost.is_empty() {
            parts.push(STARTED_MESSAGES_NOTE.to_string());
            parts.extend(lost);
        }
        if !parts.is_empty() && !messages.is_empty() {
            parts.push(UNSEEN_MESSAGES_NOTE.to_string());
        }
    }
    parts.extend(messages.iter().cloned());
    Delivery {
        turn: (!parts.is_empty()).then(|| parts.join("\n\n")),
        history_for_later: None,
        messages_for_later: None,
        if_unread: Undelivered {
            messages,
            started,
            continues: if continues {
                Continues::Yes
            } else {
                Continues::No
            },
            interrupted: false,
        },
    }
}

/// `turns` without the undelivered `messages`. Some doors store a message when
/// it is typed, so one that was only queued can already be in the history, ahead
/// of answers that never took it into account.
fn without(turns: &[ConversationTurn], messages: &[String]) -> Vec<ConversationTurn> {
    let mut turns = turns.to_vec();
    for message in messages.iter().rev() {
        if let Some(at) = turns.iter().rposition(|turn| stores(turn, message)) {
            turns.remove(at);
        }
    }
    turns
}

/// The `started` messages that are not the last user messages of `turns`. An
/// earlier message with the same words is not the one being answered.
fn not_at_the_end_of(turns: &[ConversationTurn], started: &[String]) -> Vec<String> {
    let mut newest_first = turns
        .iter()
        .rev()
        .filter(|turn| turn.role == TurnRole::User)
        .peekable();
    let mut missing: Vec<String> = started
        .iter()
        .rev()
        .filter(|message| newest_first.next_if(|turn| stores(turn, message)).is_none())
        .cloned()
        .collect();
    missing.reverse();
    missing
}

/// Whether `turn` is `message` as its door stored it: without the notes and
/// context that were sent ahead of it.
fn stores(turn: &ConversationTurn, message: &str) -> bool {
    turn.role == TurnRole::User
        && message
            .trim_end()
            .strip_suffix(turn.content.as_str())
            .is_some_and(|ahead| ahead.trim().is_empty() || ahead.ends_with("\n\n"))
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

    const NAMED: RestartCause = RestartCause::NamedFailure {
        turn_interrupted: false,
    };
    const NAMED_INTERRUPTED: RestartCause = RestartCause::NamedFailure {
        turn_interrupted: true,
    };

    /// The turn at the exit was under way, with `queued` behind it.
    fn queued(queued: &[&str]) -> Undelivered {
        Undelivered {
            messages: queued.iter().map(|m| m.to_string()).collect(),
            ..Undelivered::default()
        }
    }

    /// The turn at the exit was `message`, which the CLI never read.
    fn unread(message: &str) -> Undelivered {
        Undelivered {
            messages: vec![message.to_string()],
            continues: Continues::No,
            ..Undelivered::default()
        }
    }

    /// The CLI was working on `task`.
    fn started(task: &str) -> Undelivered {
        Undelivered {
            started: vec![task.to_string()],
            ..Undelivered::default()
        }
    }

    /// All that waits for the operator's next message.
    fn later(sent: &Delivery) -> Option<String> {
        let parts: Vec<String> = [&sent.history_for_later, &sent.messages_for_later]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    fn turn(role: TurnRole, content: &str) -> ConversationTurn {
        ConversationTurn {
            role,
            content: content.to_string(),
        }
    }

    fn history() -> Vec<ConversationTurn> {
        vec![
            turn(TurnRole::User, "fix the bug"),
            turn(TurnRole::Assistant, "fixed it"),
        ]
    }

    fn account() -> AccountChoice {
        AccountChoice::Pinned("/acct/a".into())
    }

    /// A restart on the same account resumes the CLI's own session and never
    /// reads the stored history.
    #[test]
    fn a_resumable_session_is_resumed_not_replayed() {
        for cause in [IDLE, MID_TURN, NAMED] {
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
        let replayed = Conversation::Replayed(history()).cli_session("cli-1");
        assert!(replayed.is_none());
    }

    #[test]
    fn a_session_that_cannot_be_resumed_is_replayed() {
        for cause in [IDLE, MID_TURN, NAMED] {
            let chosen = choose(
                false,
                cause,
                || Err("no transcript".into()),
                || Ok(Some(history())),
            );
            assert_eq!(chosen, Ok(Conversation::Replayed(history())));
        }
    }

    /// The transcript belongs to the account being left.
    #[test]
    fn a_rotated_restart_replays_without_asking_for_a_resume() {
        let chosen = choose(
            true,
            NAMED,
            || panic!("another account cannot resume it"),
            || Ok(Some(history())),
        );
        assert_eq!(chosen, Ok(Conversation::Replayed(history())));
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
        let named = NAMED;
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
        let resumed = delivery(&Conversation::Resumed(None), MID_TURN, queued(&[]));
        assert_eq!(resumed.turn.as_deref(), Some(CONTINUE_PROMPT));
        assert_eq!(later(&resumed), None);

        let replayed = delivery(&Conversation::Replayed(history()), MID_TURN, queued(&[]));
        assert_eq!(replayed.turn, Some(build_replay_prompt(&history(), None)));
        assert_eq!(later(&replayed), None);
    }

    /// A message queued behind the crashed turn is not in the CLI's transcript.
    #[test]
    fn a_resume_delivers_the_messages_the_cli_never_got() {
        let sent = delivery(
            &Conversation::Resumed(None),
            MID_TURN,
            queued(&["then run the tests"]),
        );
        assert_eq!(
            sent.turn,
            Some(format!("{CONTINUE_PROMPT}\n\nthen run the tests"))
        );
        assert_eq!(sent.if_unread.messages, ["then run the tests"]);
        assert_eq!(sent.if_unread.continues, Continues::Yes);
    }

    /// Wherever the conversation comes from, and whatever the exit was, every
    /// undelivered message goes in exactly once.
    #[test]
    fn every_restart_delivers_each_undelivered_message_once() {
        // Stored when it was typed: before the answer to the turn it waited for.
        let mut stored = history();
        stored.insert(1, turn(TurnRole::User, "MSG-ONE"));
        for conversation in [
            Conversation::Resumed(None),
            Conversation::Replayed(history()),
            Conversation::Replayed(stored),
            Conversation::Empty,
        ] {
            for cause in [IDLE, MID_TURN, NAMED, NAMED_INTERRUPTED] {
                // The first went out with a note, which is not stored.
                let messages = queued(&["a note\n\nMSG-ONE", "MSG-TWO"]);
                let sent = delivery(&conversation, cause, messages.clone());
                let context = format!("{conversation:?} {cause:?}");
                assert!(sent.turn.is_some() != later(&sent).is_some(), "{context}");
                let text = sent.turn.clone().or(later(&sent)).unwrap();
                assert!(text.ends_with("a note\n\nMSG-ONE\n\nMSG-TWO"), "{context}");
                assert_eq!(text.matches("MSG-ONE").count(), 1, "{context}");
                if sent.turn.is_some() {
                    assert_eq!(sent.if_unread.messages, messages.messages, "{context}");
                }
            }
        }
    }

    /// An older message with the same words stays in the history.
    #[test]
    fn only_the_newest_copy_of_an_undelivered_message_leaves_the_history() {
        let go = || turn(TurnRole::User, "go on");
        let turns = [go(), turn(TurnRole::Assistant, "done"), go()];
        assert_eq!(without(&turns, &["go on".into()]), turns[..2]);
        let longer = turn(TurnRole::User, "on");
        assert_eq!(
            without(std::slice::from_ref(&longer), &["go on".into()]),
            [longer],
            "part of a message is not that message"
        );
    }

    /// The turn that was running is the message the CLI never read: it is sent
    /// again, and there is nothing else to continue.
    #[test]
    fn a_message_the_cli_never_read_is_sent_again_and_nothing_is_continued() {
        for cause in [MID_TURN, NAMED] {
            let sent = delivery(&Conversation::Resumed(None), cause, unread("do it"));
            assert_eq!(sent.turn.as_deref(), Some("do it"));
            assert_eq!(sent.if_unread, unread("do it"));
        }
    }

    /// The operator asked for this turn, so an idle crash still runs it.
    #[test]
    fn an_idle_restart_sends_a_message_that_was_waiting() {
        let sent = delivery(
            &Conversation::Resumed(None),
            IDLE,
            queued(&["now run the tests"]),
        );
        assert_eq!(sent.turn.as_deref(), Some("now run the tests"));
        assert_eq!(later(&sent), None);
    }

    /// Whatever the failure, a turn the operator interrupted is not run again,
    /// and nothing else is started either.
    #[test]
    fn a_restart_after_an_interrupt_starts_no_turn() {
        let resumed = Conversation::Resumed(None);
        let nothing = delivery(&resumed, NAMED_INTERRUPTED, queued(&[]));
        assert_eq!((&nothing.turn, later(&nothing)), (&None, None));

        let waiting = delivery(&resumed, NAMED_INTERRUPTED, queued(&["next"]));
        assert_eq!(waiting.turn, None);
        assert_eq!(later(&waiting).as_deref(), Some("next"));

        let replayed = delivery(
            &Conversation::Replayed(history()),
            NAMED_INTERRUPTED,
            queued(&[]),
        );
        assert_eq!(replayed.turn, None);
        assert!(later(&replayed).unwrap().contains("fixed it"));
    }

    #[test]
    fn an_idle_restart_starts_no_turn() {
        let resumed = delivery(&Conversation::Resumed(None), IDLE, queued(&[]));
        assert_eq!((&resumed.turn, later(&resumed)), (&None, None));

        let replayed = delivery(&Conversation::Replayed(history()), IDLE, queued(&[]));
        assert_eq!(replayed.turn, None);
        assert!(later(&replayed).unwrap().contains("fixed it"));
    }

    /// The quota ran out while the CLI worked on a message no door had stored:
    /// the new account's conversation must still contain it, once.
    #[test]
    fn a_replay_includes_the_running_task_its_history_lacks() {
        for (conversation, cause) in [
            (Conversation::Replayed(history()), NAMED),
            (Conversation::Replayed(history()), MID_TURN),
            (Conversation::Empty, NAMED),
        ] {
            let sent = delivery(&conversation, cause, started("deploy it"));
            let text = sent.turn.expect("the turn is tried again");
            assert!(text.contains(STARTED_MESSAGES_NOTE));
            assert_eq!(text.matches("deploy it").count(), 1);
            assert_eq!(sent.if_unread.started, ["deploy it"]);
        }

        // Stored already, also when a note went out ahead of it.
        let mut stored = history();
        stored.push(turn(TurnRole::User, "deploy it"));
        let replayed = Conversation::Replayed(stored);
        let sent = delivery(&replayed, NAMED, started("a note\n\ndeploy it"));
        assert_eq!(sent.turn.unwrap().matches("deploy it").count(), 1);

        // The same words, answered long ago, are not this task.
        let sent = delivery(
            &Conversation::Replayed(vec![
                turn(TurnRole::User, "go on"),
                turn(TurnRole::Assistant, "done"),
                turn(TurnRole::User, "thanks"),
            ]),
            NAMED,
            started("go on"),
        );
        assert_eq!(sent.turn.unwrap().matches("go on").count(), 2);
    }

    /// What the CLI has read is in the conversation it resumes.
    #[test]
    fn a_resume_never_sends_the_running_task_again() {
        let sent = delivery(&Conversation::Resumed(None), MID_TURN, started("deploy it"));
        assert_eq!(sent.turn.as_deref(), Some(CONTINUE_PROMPT));
        assert_eq!(sent.if_unread.started, ["deploy it"]);
    }

    /// The restart before this one could not send its prompt, so its CLI died
    /// idle. The turn is still owed.
    #[test]
    fn a_turn_an_earlier_restart_could_not_continue_is_continued() {
        let owed = delivery(&Conversation::Resumed(None), MID_TURN, started("task")).if_unread;
        let sent = delivery(&Conversation::Resumed(None), IDLE, owed);
        assert_eq!(sent.turn.as_deref(), Some(CONTINUE_PROMPT));
    }

    /// The operator pressed stop while the restart was under way.
    #[test]
    fn a_stop_during_the_restart_starts_no_turn() {
        for cause in [MID_TURN, NAMED] {
            for continues in [Continues::IfCutOff, Continues::Yes] {
                let stopped = Undelivered {
                    messages: vec!["next".into()],
                    started: vec!["task".into()],
                    continues,
                    interrupted: true,
                };
                let sent = delivery(&Conversation::Resumed(None), cause, stopped);
                assert_eq!(sent.turn, None);
                assert_eq!(later(&sent).as_deref(), Some("next"));
            }
        }
    }
}
