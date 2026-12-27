//! How a stream-json session restarted in place gets its conversation back.
//!
//! Plan `2026-12-26-structured-crash-resume-and-interrupt-race`, Design
//! decision 4. A restart that stays on its account resumes the dead child's own
//! CLI session, so nothing is lost; the replay of the runner's stored history
//! is the fallback, and what a rotated account gets.
//!
//! Only the choices live here, free of any process or database;
//! `ClaudeSession::restart_in_place` carries them out.

use super::manager::SessionManager;
use super::outgoing::{is_copy, without_history, Outgoing};
use super::resume::{build_replay_prompt, ConversationTurn};
use super::runner::CliSessionContext;
use super::turn_start::{CliHistory, Continues, Undelivered};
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
    /// The undelivered messages then, kept for the same, behind what the
    /// operator stopped if no history mentions it.
    pub messages_for_later: Vec<Outgoing>,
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

const STOPPED_WORK_NOTE: &str =
    "[SYSTEM NOTE: You were working on what follows when the user stopped you. Do not continue it \
     unless they ask.]";

const STOPPED_WORK_END: &str = "[SYSTEM NOTE: End of what the user stopped.]";

/// What the operator `stopped`, for a CLI that is given `history` and knows
/// nothing else of it. `None` when the history says it all. The end is marked,
/// because the operator's next message follows.
fn stopped_work(stopped: Vec<Outgoing>, history: &[ConversationTurn]) -> Option<Outgoing> {
    let mut work = stopped
        .into_iter()
        .fold(Outgoing::default(), Outgoing::then);
    work.drop_known_from(history);
    (!work.is_empty()).then(|| {
        Outgoing::note(STOPPED_WORK_NOTE)
            .then(work)
            .then(Outgoing::note(STOPPED_WORK_END))
    })
}

impl Delivery {
    /// Whether `turn` brings an earlier conversation along.
    pub(super) fn replays_history(&self) -> bool {
        matches!(&self.if_unread.cli_history, CliHistory::Unread(turns) if !turns.is_empty())
    }

    /// Leave with `sessions` what waits for the next message to `session_id`.
    pub(super) fn park(
        &self,
        conversation: &Conversation,
        sessions: &SessionManager,
        session_id: &str,
    ) {
        if matches!(conversation, Conversation::Replayed(_)) || self.history_for_later.is_some() {
            sessions.set_waiting_history(session_id, self.history_for_later.clone());
        }
        for message in &self.messages_for_later {
            sessions.push_waiting(session_id, message.clone());
        }
    }
}

/// Decide what a restart sends. Every undelivered message goes in exactly once,
/// after the conversation it belongs to; so does the message of the turn that is
/// continued, unless the CLI has it already. `parked` are the stored messages
/// that an earlier restart left waiting: they still wait, so they only leave the
/// replayed history.
///
/// A turn is started only for work somebody asked for: the turn that was cut
/// off, or a message the CLI never got to. After an interrupt none is started,
/// because the operator had just stopped the session.
pub(super) fn delivery(
    conversation: &Conversation,
    cause: RestartCause,
    undelivered: Undelivered,
    parked: &[String],
) -> Delivery {
    let Undelivered {
        mut messages,
        started,
        continues,
        cli_history,
        interrupted,
    } = undelivered;
    let (interrupted, cut_off) = match cause {
        RestartCause::NamedFailure { turn_interrupted } => (interrupted || turn_interrupted, true),
        RestartCause::Crash { turn_in_progress } => (interrupted, turn_in_progress),
    };
    let mut continues = !interrupted
        && match continues {
            Continues::IfCutOff => cut_off,
            Continues::No => false,
            Continues::Yes => true,
        };
    let (mut started, stopped) = if continues {
        (started, Vec::new())
    } else {
        (Vec::new(), started)
    };
    let cli_has_history =
        matches!(conversation, Conversation::Resumed(_)) && cli_history == CliHistory::Complete;
    let history = if let Conversation::Replayed(turns) = conversation {
        let copies = messages.iter().flat_map(Outgoing::stored_texts);
        let history = without_copies(turns, copies.chain(parked.iter().map(String::as_str)));

        let unread = !messages.is_empty();
        started = without_history(started);
        messages = without_history(messages);
        // The CLI never read a prompt that was only a replay. The new replay
        // starts the turn which that one was to start.
        continues |= unread && messages.is_empty() && !interrupted;
        history
    } else if let CliHistory::Unread(turns) = cli_history {
        turns
    } else {
        Vec::new()
    };
    // A started message that is sent leaves the history too: standing somewhere
    // in it does not say that it is still to be done.
    let sent_again = started.iter().flat_map(Outgoing::stored_texts);
    let replayed = without_copies(&history, sent_again);
    let replay = (!replayed.is_empty()).then(|| build_replay_prompt(&replayed, None));

    if !continues && (messages.is_empty() || interrupted) {
        if interrupted && !cli_has_history {
            let stopped = stopped_work(stopped, &history);
            messages.splice(0..0, stopped);
        }
        return Delivery {
            turn: None,
            history_for_later: replay.map(|replay| format!("{replay}\n\n{NEXT_MESSAGE_NOTE}")),
            messages_for_later: messages,
            if_unread: Undelivered::default(),
        };
    }

    let mut parts: Vec<String> = Vec::new();
    if cli_has_history {
        // The CLI has the turn itself: continued, never sent again.
        if continues {
            parts.push(CONTINUE_PROMPT.to_string());
        }
    } else {
        parts.extend(replay);
        if !started.is_empty() {
            parts.push(STARTED_MESSAGES_NOTE.to_string());
            parts.extend(started.iter().map(Outgoing::text));
        }
        if !parts.is_empty() && !messages.is_empty() {
            parts.push(UNSEEN_MESSAGES_NOTE.to_string());
        }
    }
    parts.extend(messages.iter().map(Outgoing::text));
    Delivery {
        turn: (!parts.is_empty()).then(|| parts.join("\n\n")),
        history_for_later: None,
        messages_for_later: Vec::new(),
        if_unread: Undelivered {
            messages,
            started,
            continues: if continues {
                Continues::Yes
            } else {
                Continues::No
            },
            cli_history: if cli_has_history {
                CliHistory::Complete
            } else {
                CliHistory::Unread(history)
            },
            interrupted: false,
        },
    }
}

/// Replay `turns` into the session that a worktree promotion put in the place of
/// `session_id`'s old one. What still waits in `sessions` goes in with the next
/// message, so its copies stay out of the replay, and a replay that waited there
/// is superseded by this one.
pub(super) fn replay_after_promotion(
    sessions: &SessionManager,
    session_id: &str,
    turns: &[ConversationTurn],
    send: impl FnOnce(Outgoing) -> Result<(), String>,
) -> Result<(), String> {
    let parked = sessions.waiting_stored_texts(session_id);
    let turns = without_copies(turns, parked.iter().map(String::as_str));
    if turns.is_empty() {
        return Ok(());
    }
    send(Outgoing::history(build_replay_prompt(&turns, None)))?;
    sessions.set_waiting_history(session_id, None);
    Ok(())
}

/// `turns` without the stored copy of each of `texts`: for each the newest turn
/// that has its words, because an older one was a different message.
fn without_copies<'a>(
    turns: &[ConversationTurn],
    texts: impl IntoIterator<Item = &'a str>,
) -> Vec<ConversationTurn> {
    let mut turns = turns.to_vec();
    for text in texts {
        if let Some(at) = turns.iter().rposition(|turn| is_copy(turn, text)) {
            turns.remove(at);
        }
    }
    turns
}

#[cfg(test)]
mod tests {
    use super::super::outgoing::LogCopy;
    use super::super::resume::TurnRole;
    use super::super::turn_start::test_support::typed;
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

    fn delivery(
        conversation: &Conversation,
        cause: RestartCause,
        undelivered: Undelivered,
    ) -> Delivery {
        super::delivery(conversation, cause, undelivered, &[])
    }

    /// A message its door put into the `output_log`.
    fn logged(text: &str) -> Outgoing {
        Outgoing::message(text, LogCopy::Stored)
    }

    /// The turn at the exit was under way, with `queued` behind it.
    fn queued(queued: &[&str]) -> Undelivered {
        Undelivered {
            messages: queued.iter().map(|m| typed(m)).collect(),
            ..Undelivered::default()
        }
    }

    /// The turn at the exit was `message`, which the CLI never read.
    fn unread(message: &str) -> Undelivered {
        Undelivered {
            messages: vec![typed(message)],
            continues: Continues::No,
            ..Undelivered::default()
        }
    }

    /// The CLI was working on `task`.
    fn started(task: &str) -> Undelivered {
        working_on(typed(task))
    }

    fn working_on(task: Outgoing) -> Undelivered {
        Undelivered {
            started: vec![task],
            ..Undelivered::default()
        }
    }

    /// All that waits for the operator's next message.
    fn later(sent: &Delivery) -> Option<String> {
        let messages = sent.messages_for_later.iter().map(Outgoing::text);
        let parts: Vec<String> = sent
            .history_for_later
            .iter()
            .cloned()
            .chain(messages)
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
        assert_eq!(sent.if_unread.messages, [typed("then run the tests")]);
        assert_eq!(sent.if_unread.continues, Continues::Yes);
    }

    /// Wherever the conversation comes from, and whatever the exit was, every
    /// undelivered message goes in exactly once.
    #[test]
    fn every_restart_delivers_each_undelivered_message_once() {
        // Stored when it was typed: before the answer to the turn it waited for.
        let mut stored = history();
        stored.insert(1, turn(TurnRole::User, "MSG-ONE"));
        let one = |copy| Outgoing::unstored("a note").then(Outgoing::message("MSG-ONE", copy));
        for (conversation, copy) in [
            (Conversation::Resumed(None), LogCopy::Stored),
            (Conversation::Replayed(history()), LogCopy::NotStored),
            (Conversation::Replayed(stored), LogCopy::Stored),
            (Conversation::Empty, LogCopy::Stored),
        ] {
            for cause in [IDLE, MID_TURN, NAMED, NAMED_INTERRUPTED] {
                // The first went out with a note, which is not stored.
                let messages = Undelivered {
                    messages: vec![one(copy), typed("MSG-TWO")],
                    ..Undelivered::default()
                };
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
    fn only_the_newest_copy_of_a_stored_message_leaves_the_history() {
        let go = || turn(TurnRole::User, "go on");
        let turns = [go(), turn(TurnRole::Assistant, "done"), go()];
        assert_eq!(without_copies(&turns, [" go on\n"]), turns[..2]);
        assert_eq!(without_copies(&turns, ["go on", "go on"]), turns[1..2]);
        let longer = turn(TurnRole::User, "go on then");
        assert_eq!(
            without_copies(std::slice::from_ref(&longer), ["go on"]),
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
            assert_eq!(sent.if_unread.started, [typed("deploy it")]);
        }

        // Stored already, also when a note went out ahead of it.
        let mut stored = history();
        stored.push(turn(TurnRole::User, "deploy it"));
        let replayed = Conversation::Replayed(stored);
        let task = Outgoing::unstored("a note").then(logged("deploy it"));
        let sent = delivery(&replayed, NAMED, working_on(task));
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
        assert_eq!(sent.if_unread.started, [typed("deploy it")]);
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
                    messages: vec![typed("next")],
                    started: vec![typed("task")],
                    continues,
                    interrupted: true,
                    ..Undelivered::default()
                };
                let sent = delivery(&Conversation::Resumed(None), cause, stopped);
                assert_eq!(sent.turn, None);
                assert_eq!(later(&sent).as_deref(), Some("next"));
            }
        }
    }

    /// A message no door stored has no copy in the history: an older one with
    /// the same words was answered, and stays.
    #[test]
    fn an_unstored_message_removes_nothing_from_the_history() {
        let answered = Conversation::Replayed(vec![
            turn(TurnRole::User, "go on"),
            turn(TurnRole::Assistant, "done"),
        ]);
        let sent = delivery(&answered, IDLE, queued(&["go on"]));
        assert_eq!(sent.turn.unwrap().matches("go on").count(), 2);
    }

    /// The first prompt of a session can itself be a replay. When that turn is
    /// cut off, the next replay takes its place.
    #[test]
    fn a_replay_that_was_the_running_turn_is_not_replayed_twice() {
        use super::super::state::SessionState;
        use super::super::turn_start::test_support::{harness, tracker_at};
        let h = harness(&tracker_at(&[
            SessionState::Initializing,
            SessionState::Ready,
        ]));
        let replay = build_replay_prompt(&history(), None);
        h.turns.start_first(Outgoing::history(replay)).unwrap();
        h.turns.first_frame_arrived();
        let sent = delivery(
            &Conversation::Replayed(history()),
            MID_TURN,
            h.turns.take_undelivered(),
        );
        assert_eq!(sent.turn.unwrap().matches("fixed it").count(), 1);
    }

    /// A message stored after the running task, but refused, does not make the
    /// task look missing.
    #[test]
    fn a_running_task_ahead_of_a_refused_message_goes_in_once() {
        let stored = Conversation::Replayed(vec![
            turn(TurnRole::User, "deploy it"),
            turn(TurnRole::User, "refused"),
        ]);
        let sent = delivery(&stored, MID_TURN, working_on(logged("deploy it")));
        assert_eq!(sent.turn.unwrap().matches("deploy it").count(), 1);
    }

    /// What `sessions` sends along with the next message to session `s`.
    fn next_message(sessions: &SessionManager) -> String {
        let mut text = String::new();
        sessions
            .deliver_with_pending_context("s", None, typed("hi"), |sent| {
                text = sent.text();
                Ok(true)
            })
            .unwrap();
        text
    }

    /// Restart session `s`, whose messages wait in `sessions`.
    fn restart(
        sessions: &SessionManager,
        conversation: &Conversation,
        cause: RestartCause,
        undelivered: Undelivered,
    ) -> Delivery {
        let parked = sessions.waiting_stored_texts("s");
        let sent = super::delivery(conversation, cause, undelivered, &parked);
        sent.park(conversation, sessions, "s");
        sent
    }

    /// `history()`, then the user's "run the tests".
    fn history_with_tests() -> Vec<ConversationTurn> {
        let mut turns = history();
        turns.push(turn(TurnRole::User, "run the tests"));
        turns
    }

    fn unread_message(message: Outgoing) -> Undelivered {
        Undelivered {
            messages: vec![message],
            continues: Continues::No,
            ..Undelivered::default()
        }
    }

    /// A message parked by one restart is still parked at the next one, which
    /// must not bring it back with the history as well.
    #[test]
    fn a_parked_message_goes_in_once_after_a_second_restart() {
        let sessions = SessionManager::new();
        let stored = Conversation::Replayed(history_with_tests());
        for (cause, undelivered) in [
            (NAMED_INTERRUPTED, unread_message(logged("run the tests"))),
            (IDLE, queued(&[])),
        ] {
            assert_eq!(restart(&sessions, &stored, cause, undelivered).turn, None);
        }
        let text = next_message(&sessions);
        assert_eq!(text.matches("run the tests").count(), 1, "{text}");
        assert_eq!(text.matches("fixed it").count(), 1, "{text}");
    }

    /// A replay that starts a turn leaves the parked message waiting.
    #[test]
    fn a_replayed_turn_does_not_say_what_is_still_parked() {
        let sessions = SessionManager::new();
        sessions.push_waiting("s", logged("run the tests"));
        let stored = Conversation::Replayed(history_with_tests());
        let sent = restart(&sessions, &stored, MID_TURN, started("deploy it"));
        assert!(!sent.turn.unwrap().contains("run the tests"));
        assert_eq!(next_message(&sessions), "run the tests\n\nhi");
    }

    /// Being in the history covers only the stored part of a message, whether
    /// the CLI had started on it or not.
    #[test]
    fn an_unstored_text_ahead_of_a_stored_one_is_sent_again() {
        let stored = Conversation::Replayed(history_with_tests());
        let message = || typed("from a worker").then(logged("run the tests"));
        for owed in [unread_message(message()), working_on(message())] {
            let text = delivery(&stored, MID_TURN, owed).turn.unwrap();
            assert_eq!(text.matches("from a worker").count(), 1, "{text}");
            assert_eq!(text.matches("run the tests").count(), 1, "{text}");
        }
    }

    /// A replay joined ahead of a message is dropped by the next replay, and
    /// kept by a resume, whose CLI never read it.
    #[test]
    fn only_a_new_replay_drops_an_unread_one() {
        let message = || Outgoing::history("the old replay").then(typed("do it"));
        let replayed = Conversation::Replayed(history());
        let text = delivery(&replayed, IDLE, unread_message(message()))
            .turn
            .unwrap();
        assert!(text.ends_with("do it") && !text.contains("the old replay"));
        for conversation in [Conversation::Resumed(None), Conversation::Empty] {
            let sent = delivery(&conversation, IDLE, unread_message(message()));
            assert_eq!(sent.turn.as_deref(), Some("the old replay\n\ndo it"));
        }
    }

    /// The CLI died before it read a restart's prompt. Its session has none of
    /// what that said, so a resume sends all of it again, and so does a restart
    /// that finds no stored history.
    #[test]
    fn an_unread_restart_prompt_is_sent_again() {
        let replayed = Conversation::Replayed(history());
        let first = delivery(&replayed, NAMED, started("deploy it"));
        for conversation in [Conversation::Resumed(None), Conversation::Empty] {
            for unread in [
                &first,
                &delivery(&Conversation::Empty, NAMED, started("task")),
            ] {
                let again = delivery(&conversation, IDLE, unread.if_unread.clone());
                assert_eq!(again.turn, unread.turn);
                assert_eq!(again.if_unread, unread.if_unread);
            }

            // Stopped meanwhile: the conversation waits for the next message.
            let sessions = SessionManager::new();
            restart(
                &sessions,
                &conversation,
                NAMED_INTERRUPTED,
                first.if_unread.clone(),
            );
            let text = next_message(&sessions);
            assert_eq!(text.matches("fixed it").count(), 1, "{text}");
        }
        let again = delivery(&replayed, IDLE, first.if_unread.clone());
        assert_eq!(again.turn, first.turn, "a new replay takes its place");
    }

    /// A started task whose stored copy left the replay must come back to the
    /// conversation when the operator stops the session: it is not sent again
    /// then, but their next message may refer to it.
    #[test]
    fn a_stopped_task_returns_to_the_unread_history() {
        let mut turns = history();
        turns.push(turn(TurnRole::User, "deploy it"));
        let replayed = Conversation::Replayed(turns);
        let first = delivery(&replayed, NAMED, working_on(logged("deploy it")));
        let text = first.turn.clone().unwrap();
        assert_eq!(text.matches("deploy it").count(), 1, "{text}");
        for conversation in [Conversation::Resumed(None), Conversation::Empty] {
            let again = delivery(&conversation, IDLE, first.if_unread.clone());
            assert_eq!(again.turn, first.turn);
            assert_eq!(again.if_unread, first.if_unread);

            let stopped = delivery(&conversation, NAMED_INTERRUPTED, first.if_unread.clone());
            assert_eq!(stopped.turn, None);
            let text = later(&stopped).unwrap();
            assert_eq!(text.matches("deploy it").count(), 1, "{text}");
            assert!(!text.contains(STARTED_MESSAGES_NOTE), "{text}");
        }
    }

    /// However a stopped task was sent, a CLI that does not have it is told of it
    /// once, also after another restart and also on a second stop. A note of the
    /// runner's is not the task.
    #[test]
    fn a_stopped_task_is_mentioned_once_wherever_it_came_from() {
        let mut stored = history();
        stored.push(turn(TurnRole::User, "deploy it"));
        let first_message = || Outgoing::note("answer the user").then(logged("deploy it"));
        let resumed = Conversation::Resumed(None);
        for (conversation, unread) in [
            (Conversation::Replayed(stored.clone()), None),
            (Conversation::Replayed(history()), None),
            (resumed.clone(), Some(stored)),
            (resumed.clone(), Some(history())),
            (Conversation::Empty, None),
        ] {
            for task in [typed("deploy it"), logged("deploy it"), first_message()] {
                let has_copy = matches!(&conversation, Conversation::Replayed(t) if t.len() > 2)
                    || matches!(&unread, Some(t) if t.len() > 2);
                if has_copy && task == typed("deploy it") {
                    continue; // An older message with the same words.
                }
                let sessions = SessionManager::new();
                let stopped = Undelivered {
                    messages: vec![typed("and then test it")],
                    cli_history: unread
                        .clone()
                        .map_or(CliHistory::Complete, CliHistory::Unread),
                    interrupted: true,
                    ..working_on(task.clone())
                };
                let sent = restart(&sessions, &conversation, MID_TURN, stopped);
                assert_eq!(sent.turn, None);
                restart(&sessions, &conversation, IDLE, queued(&[]));
                let text = next_message(&sessions);
                let context = format!("{conversation:?} {unread:?} {task:?}: {text}");
                assert_eq!(text.matches("deploy it").count(), 1, "{context}");
                assert!(text.ends_with("and then test it\n\nhi"), "{context}");
                assert!(!text.contains(STARTED_MESSAGES_NOTE), "{context}");
                assert!(!text.contains("answer the user"), "{context}");
                assert_eq!(text.contains(STOPPED_WORK_NOTE), !has_copy, "{context}");
            }
        }

        // The CLI that is resumed has the task.
        let sent = delivery(&resumed, NAMED_INTERRUPTED, started("deploy it"));
        assert_eq!(later(&sent), None);
    }

    /// A replay that the stopped message brought along is kept until there is a
    /// newer one.
    #[test]
    fn a_stopped_message_keeps_the_only_replay() {
        let sessions = SessionManager::new();
        let message = Outgoing::history("the old replay").then(typed("deploy it"));
        let empty = Conversation::Empty;
        let sent = restart(&sessions, &empty, NAMED_INTERRUPTED, working_on(message));
        let parked = later(&sent).unwrap();
        assert_eq!(parked.matches("the old replay").count(), 1, "{parked}");

        let replayed = Conversation::Replayed(history());
        restart(&sessions, &replayed, IDLE, queued(&[]));
        let text = next_message(&sessions);
        assert!(!text.contains("the old replay"), "{text}");
        assert_eq!(text.matches("fixed it").count(), 1, "{text}");
        assert_eq!(text.matches("deploy it").count(), 1, "{text}");
    }

    /// Stopped again while on the message that brought the stopped task along.
    #[test]
    fn a_second_stop_keeps_one_note_on_all_that_was_stopped() {
        let first = delivery(
            &Conversation::Empty,
            NAMED_INTERRUPTED,
            started("deploy it"),
        );
        let message = first.messages_for_later[0]
            .clone()
            .then(typed("no, test it"));
        let second = delivery(&Conversation::Empty, NAMED_INTERRUPTED, working_on(message));
        assert_eq!(
            later(&second).unwrap(),
            format!("{STOPPED_WORK_NOTE}\n\ndeploy it\n\nno, test it\n\n{STOPPED_WORK_END}")
        );
    }

    /// The same for one that is parked inside another entry.
    #[test]
    fn a_new_replay_drops_the_history_in_parked_entries() {
        let sessions = SessionManager::new();
        let message = Outgoing::history("the old replay").then(typed("do it"));
        let resumed = Conversation::Resumed(None);
        restart(
            &sessions,
            &resumed,
            NAMED_INTERRUPTED,
            unread_message(message),
        );
        let replayed = Conversation::Replayed(history());
        restart(&sessions, &replayed, IDLE, queued(&[]));
        let text = next_message(&sessions);
        assert!(text.ends_with("do it\n\nhi"), "{text}");
        assert!(!text.contains("the old replay"), "{text}");
        assert_eq!(text.matches("fixed it").count(), 1, "{text}");
    }

    /// The CLI died before it read a first prompt that was only a replay. The
    /// turn that prompt was to start is started by the new one, also when this
    /// one goes unread too.
    #[test]
    fn an_unread_replay_is_replayed_again_at_once() {
        let replayed = Conversation::Replayed(history());
        let prompt = Some(build_replay_prompt(&history(), None));
        let sent = delivery(
            &replayed,
            MID_TURN,
            unread_message(Outgoing::history("the old replay")),
        );
        assert_eq!(sent.turn, prompt);
        let sent = delivery(&replayed, IDLE, sent.if_unread);
        assert_eq!(sent.turn, prompt);

        let stopped = delivery(
            &replayed,
            NAMED_INTERRUPTED,
            unread_message(Outgoing::history("the old replay")),
        );
        assert_eq!(stopped.turn, None);
    }

    /// Promotion replays everything but what still waits, which goes in with the
    /// next message. It keeps a waiting replay only if it could send none.
    #[test]
    fn a_promotion_replays_without_what_still_waits() {
        for sends in [true, false] {
            let sessions = SessionManager::new();
            sessions.push_waiting("s", logged("run the tests"));
            sessions.set_waiting_history("s", Some("the old replay".into()));
            let mut sent = None;
            let result = replay_after_promotion(&sessions, "s", &history_with_tests(), |out| {
                sent = Some(out);
                sends.then_some(()).ok_or_else(|| "broken pipe".to_string())
            });
            assert_eq!(result.is_ok(), sends);
            assert_eq!(
                sent,
                Some(Outgoing::history(build_replay_prompt(&history(), None)))
            );
            let next = next_message(&sessions);
            assert!(next.ends_with("run the tests\n\nhi"));
            assert_eq!(next.contains("the old replay"), !sends);
        }
    }
}
