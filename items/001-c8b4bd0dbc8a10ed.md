# Item 1: `c8b4bd0dbc8a10ed` (conflict)

Both sides changed this place.

- File: `src-tauri/src/claude_session/manager.rs`, line 633 of the result
- Plan of the lane side: `2026-12-26-structured-crash-resume-and-interrupt-race`
- Released commit `5288cca915170c52c5eda97f6c4dd3576033ef7e`, now `6b24b26eda54ade5862b6ea04e14115fe40b2d75`
- The other side was written by:
- `bf7d96468e4e` feat(session): durable run records for Claude session runs (supersedes #3794) (plan 2026-10-23-session-duration-by-work-type-and-per-device-session-load), landed

## Message of the lane commit

```
fix: record and resume a structured session whose process crashed

The waiter thread reported only the child's stderr, so a crash the
classifier did not recognise recorded nothing and restarted nothing.

- session/structured_exit.rs decides what an exit is: a stop, a failure
  that already has a name, or a crash. A crash is reported by its exit
  code or signal and resumed once per exit, at most 3 times an hour.
- A crash after an interrupt, or of a session whose caller recovers it,
  is recorded but stated as manual from its first announcement.
- A restart on the same account resumes the CLI's own session. An idle
  session is restarted without starting a turn; replayed history then
  waits for the next user message, which every message door now carries.
- Doctor Force Stop takes the pid out of the AI pid tracker first, so
  its stop is not mistaken for a crash.

Plan: 2026-12-26-structured-crash-resume-and-interrupt-race phases: 1
Session-Id: 9a4bdfab-a249-4584-ae7d-73d528a2e512
Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2

```

## Before (what both sides started from)

```
```
(nothing here: this side has no such line at this place, because it deleted it, moved it or never had it)

## Landed (the default branch)

```
    /// No session under the id: nothing holds it, so a failed resume or an
    /// exiting process may end the run.
    ///
    /// Not covered: the arm that answers `true` (a live session registered
    /// under the id) and the one that answers `false` for a closed one. A
    /// `ClaudeSession` needs a live CLI to construct, and no test builds one
    /// without it; the liveness rule itself is `SessionState::is_active`.
    #[test]
    fn an_empty_table_holds_no_live_session() {
        assert!(!SessionManager::new().holds_live_session("absent-task-run"));
    }

    /// A panicking lock holder poisons the table. The lookup runs on
    /// process-exit waiter threads and in the resume loop, so it must read
    /// that as no holder and not panic.
    #[test]
    fn a_poisoned_table_holds_no_live_session() {
        let manager = Arc::new(SessionManager::new());
        let poisoner = Arc::clone(&manager);
        let panicked = std::thread::spawn(move || {
            let _guard = poisoner.sessions.lock().expect("lock the table");
            panic!("poison the session table");
        })
        .join();
        assert!(panicked.is_err(), "the poisoning thread panicked");
        assert!(manager.sessions.lock().is_err(), "the table is poisoned");

        assert!(!manager.holds_live_session("any-task-run"));
    }

```

## Lane (the released commit)

```
    /// Context parked for a session goes out once, ahead of the message, and
    /// is not lost when the send fails.
    #[test]
    fn a_user_message_carries_the_waiting_context_once() {
        let sm = SessionManager::new();
        sm.push_pending_context("s", "earlier conversation".into());

        let refused =
            sm.deliver_with_pending_context("s", None, "hi", |_| Err("session closed".into()));
        assert!(refused.is_err());

        let mut sent = Vec::new();
        for message in ["hello", "again"] {
            let delivered = sm.deliver_with_pending_context("s", Some("note"), message, |text| {
                sent.push(text.to_string());
                Ok(true)
            });
            assert_eq!(delivered, Ok(true));
        }
        assert_eq!(
            sent,
            ["earlier conversation\n\nnote\n\nhello", "note\n\nagain"]
        );
    }

```

## Resolved (what the closer made of it)

```
mod tests {
    use super::*;

>>> from here
    /// No session under the id: nothing holds it, so a failed resume or an
    /// exiting process may end the run.
    ///
    /// Not covered: the arm that answers `true` (a live session registered
    /// under the id) and the one that answers `false` for a closed one. A
    /// `ClaudeSession` needs a live CLI to construct, and no test builds one
    /// without it; the liveness rule itself is `SessionState::is_active`.
    #[test]
    fn an_empty_table_holds_no_live_session() {
        assert!(!SessionManager::new().holds_live_session("absent-task-run"));
    }

    /// A panicking lock holder poisons the table. The lookup runs on
    /// process-exit waiter threads and in the resume loop, so it must read
    /// that as no holder and not panic.
    #[test]
    fn a_poisoned_table_holds_no_live_session() {
        let manager = Arc::new(SessionManager::new());
        let poisoner = Arc::clone(&manager);
        let panicked = std::thread::spawn(move || {
            let _guard = poisoner.sessions.lock().expect("lock the table");
            panic!("poison the session table");
        })
        .join();
        assert!(panicked.is_err(), "the poisoning thread panicked");
        assert!(manager.sessions.lock().is_err(), "the table is poisoned");

        assert!(!manager.holds_live_session("any-task-run"));
    }

    /// Context parked for a session goes out once, ahead of the message, and
    /// is not lost when the send fails.
    #[test]
    fn a_user_message_carries_the_waiting_context_once() {
        let sm = SessionManager::new();
        sm.push_pending_context("s", "earlier conversation".into());

        let refused =
            sm.deliver_with_pending_context("s", None, "hi", |_| Err("session closed".into()));
        assert!(refused.is_err());

        let mut sent = Vec::new();
        for message in ["hello", "again"] {
            let delivered = sm.deliver_with_pending_context("s", Some("note"), message, |text| {
                sent.push(text.to_string());
                Ok(true)
            });
            assert_eq!(delivered, Ok(true));
        }
        assert_eq!(
            sent,
            ["earlier conversation\n\nnote\n\nhello", "note\n\nagain"]
        );
    }

<<< to here
    fn candidate(task_run_id: &str, path: &str, parked: bool) -> WorkdirCandidate {
        WorkdirCandidate {
            task_run_id: task_run_id.to_string(),
```

## Hints for this file

None.
