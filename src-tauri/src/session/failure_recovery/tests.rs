use super::*;
use crate::session::failure::classify;

#[derive(Default)]
struct Recorder(Mutex<Vec<SessionFailureNotice>>);

impl FailureNoticeSink for Recorder {
    fn notify(&self, notice: &SessionFailureNotice) {
        self.0.lock().unwrap().push(notice.clone());
    }
}

impl Recorder {
    fn take(&self) -> Vec<(FailureKind, bool)> {
        self.0
            .lock()
            .unwrap()
            .drain(..)
            .map(|n| (n.failure.kind, n.active))
            .collect()
    }

    fn notices(&self) -> Vec<SessionFailureNotice> {
        self.0.lock().unwrap().drain(..).collect()
    }
}

/// A structured restart that records each call and refuses (or, with
/// `wanted == false`, reports the session gone).
struct Counting {
    calls: Mutex<Vec<bool>>,
    wanted: Mutex<bool>,
}

impl Counting {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            wanted: Mutex::new(true),
        })
    }
    fn calls(&self) -> Vec<bool> {
        self.calls.lock().unwrap().clone()
    }
}

impl StructuredRestart for Counting {
    fn still_wanted(&self) -> Result<(), String> {
        if *self.wanted.lock().unwrap() {
            Ok(())
        } else {
            Err("the session was closed".into())
        }
    }
    fn restart(&self, rotate: bool) -> Result<(), String> {
        self.calls.lock().unwrap().push(rotate);
        Err("not in a test".into())
    }
}

fn pty(key: &str) -> RecoveryTarget {
    RecoveryTarget::Pty {
        terminal_id: key.to_string(),
        record: None,
    }
}

fn structured(key: &str, restart: Arc<Counting>) -> RecoveryTarget {
    RecoveryTarget::Structured {
        session_id: key.to_string(),
        restart,
    }
}

fn provider() -> &'static str {
    qontinui_runner_lib::cli_profile::claude::ID
}

fn grid(phrase: &str) -> FailureSignal {
    FailureSignal::GridPhrase {
        provider: provider().to_string(),
        phrase: phrase.to_string(),
    }
}

fn no_sleep(_: Duration) {}

/// Classify, record and announce — no decision, no recovery.
fn record_and_announce(
    sink: &dyn FailureNoticeSink,
    target: &RecoveryTarget,
    provider: &str,
    account: Option<String>,
    signal: &FailureSignal,
) -> Option<SessionFailure> {
    let profile = qontinui_runner_lib::cli_profile::profile_for(provider);
    let mut failure = classify_for(signal, provider, profile)?;
    failure.account = account;
    let stored = upsert(target.key(), target.lane(), failure);
    announce(sink, target.key(), stored.clone(), true);
    Some(stored)
}

/// [`report_with`] on the structured lane, synchronously, sleeping
/// through `sleep`.
fn report_structured(
    sink: &dyn FailureNoticeSink,
    key: &str,
    restart: &Arc<Counting>,
    signal: FailureSignal,
    now: Instant,
    sleep: &dyn Fn(Duration),
) -> Option<SessionFailure> {
    report_with(
        sink,
        structured(key, restart.clone()),
        provider(),
        None,
        signal,
        now,
        sleep,
        |_| {},
    )
}

fn structured_frame(rate_limit_status: Option<&str>, api_status: Option<u16>) -> FailureSignal {
    FailureSignal::StructuredEvent {
        error_code: None,
        api_status,
        rate_limit_status: rate_limit_status.map(str::to_string),
        message: None,
        reset_at: None,
    }
}

/// Every kind has exactly the clear rule the module docs state.
#[test]
fn clear_rules_table() {
    assert!(cleared_by(
        FailureKind::ResumeFailed,
        Evidence::HandshakeVerified
    ));
    assert!(!cleared_by(
        FailureKind::QuotaExhausted,
        Evidence::HandshakeVerified
    ));
    assert!(cleared_by(
        FailureKind::QuotaExhausted,
        Evidence::QuotaNotExhausted
    ));
    assert!(!cleared_by(
        FailureKind::RateLimited,
        Evidence::QuotaNotExhausted
    ));
    assert!(!cleared_by(
        FailureKind::ResumeFailed,
        Evidence::QuotaNotExhausted
    ));
    for kind in [
        FailureKind::Unknown,
        FailureKind::ProcessExited,
        FailureKind::QuotaExhausted,
        FailureKind::BadRequest,
    ] {
        assert!(cleared_by(kind, Evidence::SessionReplaced));
        assert!(cleared_by(kind, Evidence::TurnSucceeded));
    }
}

/// Plan Phase 8: an errored stream-json turn recorded from its frame, then
/// the child's non-zero exit (and its stderr), is ONE failure — the exit
/// executes the recorded failure's policy instead of recording another.
#[test]
fn structured_exit_after_a_typed_failure_is_one_failure() {
    let key = "fr-test-structured-dedupe";
    let restart = Counting::new();
    let sink = Recorder::default();
    let now = Instant::now();
    // The stream's rate_limit_event said `rejected`: recorded, not executed.
    let frame = record_only(
        key,
        Lane::Structured,
        provider(),
        &structured_frame(Some("rejected"), None),
    )
    .unwrap();
    assert_eq!(frame.kind, FailureKind::QuotaExhausted);
    assert!(
        restart.calls().is_empty(),
        "no recovery while the child runs"
    );

    // The exit, carrying a stderr the classifier would call a rate limit.
    let exit = report_structured(
        &sink,
        key,
        &restart,
        FailureSignal::Stderr("API error (429): rate limit".into()),
        now,
        &no_sleep,
    )
    .unwrap();
    assert_eq!(exit.id, frame.id, "the exit is the recorded failure");
    assert_eq!(active(key).len(), 1, "one failure, not two");
    // Its policy ran once, at exit: migrate (rotate) for a quota.
    assert_eq!(restart.calls(), vec![true]);

    // A non-zero exit with no stderr folds the same way.
    report_structured(
        &sink,
        key,
        &restart,
        FailureSignal::Exit {
            code: Some(1),
            signal: None,
        },
        now,
        &no_sleep,
    )
    .unwrap();
    assert_eq!(active(key).len(), 1);

    // A successful turn clears it; a later exit is then its own failure.
    clear_on_evidence_with(&Recorder::default(), key, Evidence::TurnSucceeded);
    assert!(active(key).is_empty());
    let fresh = report_structured(
        &sink,
        key,
        &restart,
        FailureSignal::Exit {
            code: Some(1),
            signal: None,
        },
        now,
        &no_sleep,
    )
    .unwrap();
    assert_ne!(fresh.id, frame.id);
    assert_eq!(fresh.kind, FailureKind::ProcessExited);
    remove_where(key, |_| true);

    // The PTY lane never folds: its exit is always its own observation.
    let pty_key = "fr-test-structured-dedupe-pty";
    record_only(
        pty_key,
        Lane::Pty,
        provider(),
        &FailureSignal::StructuredEvent {
            error_code: Some("model_not_found".into()),
            api_status: None,
            rate_limit_status: None,
            message: None,
            reset_at: None,
        },
    )
    .unwrap();
    assert!(exit_tail_of_structured_failure(
        &pty(pty_key),
        &FailureSignal::Exit {
            code: Some(1),
            signal: None
        },
        Instant::now(),
    )
    .is_none());
    remove_where(pty_key, |_| true);
}

/// M1: one turn states a quota (`rate_limit_event` `rejected`) and then a
/// rate limit (the errored `result`, HTTP 429). The exit executes the
/// QUOTA's `migrate_account` — the account is the fault — not the more
/// recently stored rate limit's backoff on the dead account. And the
/// choice does not depend on store order: a quota re-observed after the
/// rate limit wins the same way.
#[test]
fn a_quota_beats_a_later_rate_limit_in_the_same_turn() {
    let key = "fr-test-m1-precedence";
    let restart = Counting::new();
    let sink = Recorder::default();
    let now = Instant::now();
    record_only(
        key,
        Lane::Structured,
        provider(),
        &structured_frame(Some("rejected"), None),
    )
    .unwrap();
    record_only(
        key,
        Lane::Structured,
        provider(),
        &structured_frame(None, Some(429)),
    )
    .unwrap();
    assert_eq!(active(key).len(), 2);
    let slept = Mutex::new(Vec::new());
    let decided = report_structured(
        &sink,
        key,
        &restart,
        FailureSignal::Exit {
            code: Some(1),
            signal: None,
        },
        now,
        &|d| slept.lock().unwrap().push(d),
    )
    .unwrap();
    assert_eq!(decided.kind, FailureKind::QuotaExhausted);
    assert_eq!(decided.recovery_policy, RecoveryPolicy::MigrateAccount);
    assert_eq!(restart.calls(), vec![true], "migrated, with a rotation");
    assert!(
        slept.lock().unwrap().is_empty(),
        "no backoff on a dead account"
    );
    remove_where(key, |_| true);
}

/// Minor: a typed failure observed long before the exit (the session went
/// on past it with no successful turn to clear it) does not dictate what a
/// later, unrelated exit does — the exit is its own observation.
#[test]
fn a_stale_typed_failure_does_not_capture_a_later_exit() {
    let key = "fr-test-stale-fold";
    let restart = Counting::new();
    let sink = Recorder::default();
    let then = Instant::now();
    upsert_at(
        key,
        Lane::Structured,
        classify(
            &structured_frame(Some("rejected"), None),
            qontinui_runner_lib::cli_profile::profile_for(provider()).unwrap(),
        )
        .unwrap(),
        then,
    );
    let later = then + EXIT_FOLD_WINDOW + Duration::from_secs(1);
    let decided = report_structured(
        &sink,
        key,
        &restart,
        FailureSignal::Exit {
            code: Some(1),
            signal: None,
        },
        later,
        &no_sleep,
    )
    .unwrap();
    assert_eq!(decided.kind, FailureKind::ProcessExited);
    assert_eq!(restart.calls(), vec![false], "resumed, not migrated");
    remove_where(key, |_| true);
}

/// M2: a backoff restart re-checks, after its wait, that the session it
/// would restart is still the one that failed. The operator closed it
/// during the wait: nothing is restarted, and the failure stays recorded,
/// re-stated as manual.
#[test]
fn a_session_closed_during_the_backoff_is_not_resurrected() {
    let key = "fr-test-m2-closed";
    let restart = Counting::new();
    let sink = Recorder::default();
    let closer = restart.clone();
    let decided = report_structured(
        &sink,
        key,
        &restart,
        FailureSignal::Stderr("API error (529): overloaded".into()),
        Instant::now(),
        // The operator closes the session while the runner waits.
        &move |_| *closer.wanted.lock().unwrap() = false,
    )
    .unwrap();
    assert_eq!(decided.recovery_policy, RecoveryPolicy::BackoffThenRetry);
    assert!(
        restart.calls().is_empty(),
        "a closed session is not restarted"
    );
    let left = active(key);
    assert_eq!(left.len(), 1, "the failure stays recorded");
    assert_eq!(left[0].recovery_policy, RecoveryPolicy::Never);
    assert!(left[0]
        .details
        .as_deref()
        .unwrap_or_default()
        .contains("closed"));
    remove_where(key, |_| true);
}

/// A crash's exit is judged with the typed failure that came just before it:
/// the frame names it, so the exit is its tail and records nothing new. A
/// stop after such a frame reports nothing at all, so its deferred restart
/// never runs.
#[test]
fn a_typed_failure_names_the_exit_that_follows_it() {
    use crate::claude_session::SessionState;
    use crate::session::structured_exit::{
        decide, ChildExit, ExitDecision, ExitObservation, PidTracking,
    };
    let key = "fr-test-named-exit";
    assert!(!structured_exit_is_named(key, provider(), "boom"));
    record_only(
        key,
        Lane::Structured,
        provider(),
        &structured_frame(Some("rejected"), None),
    )
    .expect("recorded");
    assert!(structured_exit_is_named(key, provider(), "boom"));

    let seen = ExitObservation {
        child: ChildExit::Exited {
            code: Some(1),
            signal: None,
        },
        state_at_exit: SessionState::Ready,
        state_before_close: SessionState::Ready,
        stdin_open: true,
        had_finished: Some(false),
        pid_tracking: PidTracking::StillTracked,
        recovery_owned_by_caller: false,
        interrupt_requested: false,
        failure_is_named: true,
        stderr: "boom".into(),
    };
    let stopped = ExitObservation {
        pid_tracking: PidTracking::StopRequested,
        ..seen.clone()
    };
    assert!(matches!(decide(&stopped), ExitDecision::Nothing(_)));

    let ExitDecision::Report(report) = decide(&seen) else {
        panic!("the exit is reported");
    };
    let restart = Counting::new();
    let failure = report_structured(
        &Recorder::default(),
        key,
        &restart,
        report.signal,
        Instant::now(),
        &no_sleep,
    )
    .expect("the frame's failure");
    assert_eq!(failure.kind, FailureKind::QuotaExhausted);
    assert_eq!(restart.calls(), [true], "the frame's own policy");
    assert_eq!(active(key).len(), 1, "one failure, not two");
    remove_where(key, |_| true);
}

/// M3 + U3: every structured restart policy shares one per-session cap.
/// Past it the failure stays active, announced as manual — never as the
/// automatic action that is not coming.
#[test]
fn structured_restarts_share_one_bounded_cap() {
    let key = "fr-test-m3-cap";
    let restart = Counting::new();
    let sink = Recorder::default();
    let now = Instant::now();
    let quota = || structured_frame(Some("rejected"), None);
    for _ in 0..STRUCTURED_RESTART_CAP {
        record_only(key, Lane::Structured, provider(), &quota()).unwrap();
        report_structured(
            &sink,
            key,
            &restart,
            FailureSignal::Exit {
                code: Some(1),
                signal: None,
            },
            now,
            &no_sleep,
        )
        .unwrap();
    }
    assert_eq!(restart.calls(), vec![true; STRUCTURED_RESTART_CAP]);
    sink.notices();

    record_only(key, Lane::Structured, provider(), &quota()).unwrap();
    let capped = report_structured(
        &sink,
        key,
        &restart,
        FailureSignal::Exit {
            code: Some(1),
            signal: None,
        },
        now,
        &no_sleep,
    )
    .unwrap();
    assert_eq!(
        restart.calls().len(),
        STRUCTURED_RESTART_CAP,
        "no restart past the cap"
    );
    assert_eq!(capped.recovery_policy, RecoveryPolicy::Never);
    assert!(capped.details.as_deref().unwrap().contains("cap"));
    assert_eq!(active(key).len(), 1, "still active and visible");
    let announced = sink.notices();
    assert!(
        announced
            .iter()
            .all(|n| n.failure.recovery_policy == RecoveryPolicy::Never),
        "the capped failure is never announced as an automatic migration: {announced:?}"
    );

    // A different policy (a crash resume) is under the SAME cap.
    clear_on_evidence_with(&Recorder::default(), key, Evidence::TurnSucceeded);
    report_structured(
        &sink,
        key,
        &restart,
        FailureSignal::Exit {
            code: Some(1),
            signal: None,
        },
        now,
        &no_sleep,
    )
    .unwrap();
    assert_eq!(restart.calls().len(), STRUCTURED_RESTART_CAP);
    remove_where(key, |_| true);
}

/// The structured backoff doubles within the window.
#[test]
fn structured_backoff_doubles() {
    assert_eq!(backoff_delay(0), Duration::from_secs(30));
    assert_eq!(backoff_delay(1), Duration::from_secs(60));
    assert_eq!(backoff_delay(2), Duration::from_secs(120));

    // A LOCAL history: a far-future `now` against the process-global
    // RESTART_HISTORY pruned every concurrently running test's slots.
    let history: Mutex<Option<HashMap<String, Vec<Instant>>>> = Mutex::new(None);
    let take = |now| {
        take_slot(
            &history,
            "fr-test-backoff",
            now,
            STRUCTURED_RESTART_CAP,
            STRUCTURED_RESTART_WINDOW,
        )
    };
    let t0 = Instant::now();
    assert_eq!(take(t0), Some(0));
    assert_eq!(take(t0), Some(1));
    assert_eq!(take(t0), Some(2));
    assert_eq!(take(t0), None);
    assert_eq!(
        take(t0 + STRUCTURED_RESTART_WINDOW + Duration::from_secs(1)),
        Some(0)
    );
}

/// Minor: the restart history keeps only keys restarted within the
/// window — it does not grow with every session ever restarted.
#[test]
fn restart_history_is_pruned_by_window() {
    let history: Mutex<Option<HashMap<String, Vec<Instant>>>> = Mutex::new(None);
    let t0 = Instant::now();
    let window = Duration::from_secs(10);
    assert_eq!(take_slot(&history, "a", t0, 3, window), Some(0));
    assert_eq!(take_slot(&history, "b", t0, 3, window), Some(0));
    take_slot(
        &history,
        "c",
        t0 + window + Duration::from_secs(1),
        3,
        window,
    );
    let keys: Vec<String> = history
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, vec!["c".to_string()]);
}

/// Minor: crash resumes and quota migrations are separate budgets.
/// Spending every crash resume leaves the migration cap untouched.
#[test]
fn crash_resumes_do_not_spend_the_migration_cap() {
    let session = "fr-test-separate-budgets";
    let now = Instant::now();
    for _ in 0..RESUME_CAP {
        assert!(take_resume_slot(session, now));
    }
    assert!(!take_resume_slot(session, now), "the resume cap is spent");
    assert!(
        crate::terminal::account_migration::migration_cap_permits(
            session,
            chrono::Utc::now().timestamp_millis()
        ),
        "the migration cap is its own"
    );
}

/// Structured arms with no mechanism do not restart; a handoff on this
/// lane is stated as manual.
#[test]
fn structured_arms_that_do_not_restart() {
    let restart = Counting::new();
    let target = || structured("fr-test-arms", restart.clone());
    let failure = |policy| {
        let mut f = classify(
            &FailureSignal::Exit {
                code: Some(1),
                signal: None,
            },
            qontinui_runner_lib::cli_profile::profile_for(provider()).unwrap(),
        )
        .unwrap();
        f.recovery_policy = policy;
        f
    };
    let now = Instant::now();
    for policy in [
        RecoveryPolicy::Never,
        RecoveryPolicy::LoginThenResume,
        RecoveryPolicy::WaitUntilReset,
    ] {
        assert!(matches!(
            plan_for(&target(), &failure(policy), now),
            Plan::Nothing
        ));
    }
    assert!(matches!(
        plan_for(&target(), &failure(RecoveryPolicy::HandoffNewSession), now),
        Plan::Declined(_)
    ));
    assert!(matches!(
        plan_for(&target(), &failure(RecoveryPolicy::MigrateAccount), now),
        Plan::StructuredRestart { rotate: true, delay } if delay.is_zero()
    ));
    assert!(matches!(
        plan_for(&target(), &failure(RecoveryPolicy::ResumeSameId), now),
        Plan::StructuredRestart { rotate: false, delay } if delay.is_zero()
    ));
}

/// Single source: the caller's hook sees the failure exactly as recorded
/// and announced — the folded typed failure, with the decided policy —
/// never its own re-classification of the exit signal.
#[test]
fn the_caller_hook_sees_what_report_decided() {
    let key = "fr-test-single-source";
    let restart = Counting::new();
    let sink = Recorder::default();
    let recorded = record_only(
        key,
        Lane::Structured,
        provider(),
        &structured_frame(Some("rejected"), None),
    )
    .unwrap();
    let seen = Mutex::new(None);
    report_with(
        &sink,
        structured(key, restart.clone()),
        provider(),
        None,
        FailureSignal::Stderr("API error (529): overloaded".into()),
        Instant::now(),
        &no_sleep,
        |f| *seen.lock().unwrap() = Some(f.clone()),
    );
    let seen = seen.lock().unwrap().clone().unwrap();
    assert_eq!(seen.id, recorded.id);
    assert_eq!(seen.kind, FailureKind::QuotaExhausted);
    let announced = sink.notices();
    assert_eq!(announced[0].failure, seen, "hook and notice agree");
    remove_where(key, |_| true);
}

/// Record → announce; a repeat of the same kind updates the same id; the
/// right evidence clears it and announces the clear; wrong evidence does
/// nothing.
#[test]
fn record_upsert_and_clear_by_evidence() {
    let sink = Recorder::default();
    let key = "fr-test-term-1";
    let target = pty(key);
    let first = record_and_announce(
        &sink,
        &target,
        provider(),
        Some("/acct".into()),
        &grid("usage limit reached"),
    )
    .unwrap();
    assert_eq!(first.kind, FailureKind::QuotaExhausted);
    assert_eq!(first.account.as_deref(), Some("/acct"));
    let again = record_and_announce(
        &sink,
        &target,
        provider(),
        None,
        &grid("usage limit reached"),
    )
    .unwrap();
    assert_eq!(again.id, first.id, "a repeat keeps the row's id");
    assert_eq!(active(key).len(), 1);
    assert_eq!(
        sink.take(),
        vec![
            (FailureKind::QuotaExhausted, true),
            (FailureKind::QuotaExhausted, true)
        ]
    );

    // A different kind stacks beside it.
    record_and_announce(
        &sink,
        &target,
        provider(),
        None,
        &FailureSignal::HandshakeTimeout,
    )
    .unwrap();
    assert_eq!(active(key).len(), 2);
    sink.take();

    clear_on_evidence_with(&sink, key, Evidence::HandshakeVerified);
    assert_eq!(sink.take(), vec![(FailureKind::ResumeFailed, false)]);
    assert_eq!(active(key).len(), 1);

    // The probe confirms: re-worded, re-announced, still active.
    confirm(&sink, key, FailureKind::QuotaExhausted);
    let confirmed = active(key);
    assert_eq!(
        confirmed[0].evidence.confidence,
        FailureConfidence::Confirmed
    );
    assert_eq!(confirmed[0].title, "Usage quota exhausted");
    assert_eq!(sink.take(), vec![(FailureKind::QuotaExhausted, true)]);

    clear_on_evidence_with(&sink, key, Evidence::SessionReplaced);
    assert!(active(key).is_empty());
    assert_eq!(sink.take(), vec![(FailureKind::QuotaExhausted, false)]);
}

/// U2: a replacement pane does not clear the failure it took over when it
/// SPAWNS — the failure moves to it and waits. Only that pane's session
/// confirming (its `SessionStart` hook) clears it; a confirmation on a
/// pane that is no replacement clears nothing.
#[test]
fn a_replacement_clears_the_failure_only_once_its_session_confirms() {
    let sink = Recorder::default();
    let old = "fr-test-u2-old";
    let new = "fr-test-u2-new";
    let f = record_and_announce(
        &sink,
        &pty(old),
        provider(),
        None,
        &FailureSignal::Exit {
            code: Some(1),
            signal: None,
        },
    )
    .unwrap();
    sink.take();

    hand_over(&sink, old, new);
    assert!(active(old).is_empty());
    let moved = active(new);
    assert_eq!(moved.len(), 1, "still active after the spawn");
    assert_eq!(moved[0].id, f.id);
    assert_eq!(
        sink.take(),
        vec![
            (FailureKind::ProcessExited, false),
            (FailureKind::ProcessExited, true)
        ]
    );

    // A failure observed on the new pane itself is not the replacement's
    // to clear.
    record_and_announce(
        &sink,
        &pty(new),
        provider(),
        None,
        &grid("usage limit reached"),
    )
    .unwrap();
    sink.take();
    on_pty_session_confirmed_with(&sink, new);
    assert_eq!(sink.take(), vec![(FailureKind::ProcessExited, false)]);
    assert_eq!(
        active(new).iter().map(|f| f.kind).collect::<Vec<_>>(),
        vec![FailureKind::QuotaExhausted]
    );

    // A pane that is no replacement keeps its failures on a confirm.
    on_pty_session_confirmed_with(&sink, new);
    assert_eq!(active(new).len(), 1);
    remove_where(new, |_| true);
}

/// A replacement whose SessionStart confirmed BEFORE the hand-over (the
/// spawn returned after the CLI was up) clears the failures it takes over
/// at once — no second confirm is coming to clear them.
#[test]
fn a_replacement_confirmed_before_the_hand_over_clears_at_once() {
    let sink = Recorder::default();
    let old = "fr-test-early-old";
    let new = "fr-test-early-new";
    record_and_announce(
        &sink,
        &pty(old),
        provider(),
        None,
        &FailureSignal::Exit {
            code: Some(1),
            signal: None,
        },
    )
    .unwrap();
    sink.take();

    on_pty_session_confirmed_with(&sink, new); // early: nothing there yet
    assert!(sink.take().is_empty());
    hand_over(&sink, old, new);
    assert!(active(old).is_empty());
    assert!(
        active(new).is_empty(),
        "not left awaiting a confirm that came already"
    );
    assert_eq!(
        sink.take(),
        vec![
            (FailureKind::ProcessExited, false),
            (FailureKind::ProcessExited, true),
            (FailureKind::ProcessExited, false)
        ]
    );
}

/// PTY lane: a backoff-then-retry failure says the CLI retries and the
/// account is kept — never that the runner waits or retries, since
/// `Plan::PtyHoldAccount` does nothing. A migration settings rule out is
/// declined (manual) at decision time.
#[test]
fn pty_plans_are_worded_and_declined_up_front() {
    let f = classify_for(
        &FailureSignal::Stderr("API error (529): overloaded".into()),
        provider(),
        qontinui_runner_lib::cli_profile::profile_for(provider()),
    )
    .unwrap();
    assert_eq!(f.recovery_policy, RecoveryPolicy::BackoffThenRetry);
    let now = Instant::now();
    let plan = plan_for_with(&pty("fr-test-hold"), &f, now, &|| Ok(()));
    assert!(matches!(plan, Plan::PtyHoldAccount));
    let details = decided_failure(f, &plan).details.unwrap();
    assert!(
        details.contains("The CLI retries on its own; the account is kept."),
        "{details}"
    );
    assert!(!details.contains("The runner waits"), "{details}");

    let mut q = classify_for(
        &grid("usage limit reached"),
        provider(),
        qontinui_runner_lib::cli_profile::profile_for(provider()),
    )
    .unwrap();
    q.recovery_policy = RecoveryPolicy::MigrateAccount;
    let plan = plan_for_with(&pty("fr-test-mig"), &q, now, &|| {
        Err("fewer than two accounts")
    });
    assert!(matches!(&plan, Plan::Declined(why) if why == "fewer than two accounts"));
    let manual = decided_failure(q.clone(), &plan);
    assert_eq!(manual.recovery_policy, RecoveryPolicy::Never);
    assert!(matches!(
        plan_for_with(&pty("fr-test-mig"), &q, now, &|| Ok(())),
        Plan::PtyMigrate
    ));
    assert_eq!(
        crate::terminal::account_migration::migration_precondition(false, false, 3),
        Err("auto-migration disabled")
    );
    assert_eq!(
        crate::terminal::account_migration::migration_precondition(true, false, 1),
        Err("fewer than two accounts")
    );
    assert_eq!(
        crate::terminal::account_migration::migration_precondition(true, false, 2),
        Ok(())
    );
    // The reset-continue needs neither auto-migration nor a second
    // account, so with it on the hint path must always get to run.
    assert_eq!(
        crate::terminal::account_migration::migration_precondition(false, true, 1),
        Ok(())
    );
}

/// Every way the usage-limit path can end leaves the pane's failure
/// saying what is true next: gone, parked until the reset, or manual.
#[test]
fn a_usage_limit_outcome_settles_the_recorded_failure() {
    use crate::terminal::account_migration::HintOutcome;
    let key = "fr-test-hint-outcome";
    let settle = |outcome: HintOutcome| {
        remove_where(key, |_| true);
        record_only(key, Lane::Pty, provider(), &grid("usage limit reached")).unwrap();
        settle_usage_limit_hint(&Recorder::default(), key, outcome);
        active(key).pop().map(|f| f.recovery_policy)
    };
    assert_eq!(settle(HintOutcome::NotConfirmed), None);
    assert_eq!(settle(HintOutcome::Continued), None);
    assert_eq!(
        settle(HintOutcome::Parked),
        Some(RecoveryPolicy::WaitUntilReset)
    );
    assert_eq!(
        settle(HintOutcome::HandledElsewhere),
        Some(RecoveryPolicy::MigrateAccount)
    );
    for manual in [
        HintOutcome::Confirmed { migrated_to: None },
        HintOutcome::NotApplicable("why"),
    ] {
        assert_eq!(settle(manual), Some(RecoveryPolicy::Never));
    }
    remove_where(key, |_| true);
}

/// A signal that reports no failure records and announces nothing.
#[test]
fn a_non_failure_records_nothing() {
    let sink = Recorder::default();
    let key = "fr-test-term-2";
    assert!(record_and_announce(
        &sink,
        &pty(key),
        provider(),
        None,
        &FailureSignal::Exit {
            code: Some(0),
            signal: None
        }
    )
    .is_none());
    assert!(active(key).is_empty());
    assert!(sink.take().is_empty());
}

/// Dismissal and dead-session pruning remove, and only for their lane
/// and key.
#[test]
fn dismiss_and_prune() {
    let sink = Recorder::default();
    let live_key = "fr-prune-live".to_string();
    let dead_key = "fr-prune-dead".to_string();
    let structured_key = "fr-prune-structured".to_string();
    let dead_structured_key = "fr-prune-structured-gone".to_string();
    let f = record_and_announce(
        &sink,
        &pty(&live_key),
        provider(),
        None,
        &FailureSignal::HandshakeTimeout,
    )
    .unwrap();
    record_and_announce(
        &sink,
        &pty(&dead_key),
        provider(),
        None,
        &FailureSignal::HandshakeTimeout,
    )
    .unwrap();
    for key in [&structured_key, &dead_structured_key] {
        record_and_announce(
            &sink,
            &structured(key, Counting::new()),
            provider(),
            None,
            &FailureSignal::Stderr("API error (529): overloaded".into()),
        )
        .unwrap();
    }

    let live: HashSet<&String> = [&live_key].into_iter().collect();
    prune_dead(Lane::Pty, &live, |k| k.starts_with("fr-prune-"));
    assert!(
        active(&dead_key).is_empty(),
        "a closed terminal's failures go with it"
    );
    assert_eq!(active(&live_key).len(), 1);
    assert_eq!(
        active(&structured_key).len(),
        1,
        "structured keys are not terminals"
    );

    // A structured session the SessionManager no longer holds.
    let live: HashSet<&String> = [&structured_key].into_iter().collect();
    prune_dead(Lane::Structured, &live, |k| k.starts_with("fr-prune-"));
    assert!(active(&dead_structured_key).is_empty());
    assert_eq!(active(&structured_key).len(), 1);
    assert_eq!(active(&live_key).len(), 1, "terminals are not sessions");

    assert!(!dismiss(&live_key, "not-an-id"));
    assert!(dismiss(&live_key, &f.id));
    assert!(active(&live_key).is_empty());
    remove_where(&structured_key, |_| true);
}

/// C1: a PTY exit is an AI session's failure only when the exiting
/// process was an AI CLI AND a CONFIRMED session of that provider is open
/// on the pane. The spawn-time provisional row every pane gets — a plain
/// shell's included — never is, so a shell's `exit 1` resumes nothing.
#[test]
fn a_pty_exit_needs_an_ai_child_and_a_confirmed_session() {
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
    let claude = qontinui_runner_lib::cli_profile::claude::ID;
    let open = |id: &str, term: &str| {
        crate::commands::terminal::record_pinned_session_open(
            &store,
            id.to_string(),
            term.to_string(),
            Some("/acct".to_string()),
            "/w".to_string(),
            "t".to_string(),
            "default".to_string(),
            0,
            claude.to_string(),
            None,
        )
    };

    // The identity seam's provisional row on a plain shell pane.
    open("minted-uuid", "shell-pane");
    assert!(
        pty_exit_session(&store, "shell-pane", Some(claude)).is_none(),
        "an unconfirmed spawn-time row is not a session"
    );
    assert!(pty_exit_session(&store, "shell-pane", None).is_none());

    // A real, confirmed claude session on a pane whose child is a shell
    // (`claude`, then its own `/exit`, then the shell's `exit 3`): the
    // PTY exit is the shell's.
    open("real-sess", "shell-with-claude");
    store.confirm_session("real-sess");
    assert!(
        pty_exit_session(&store, "shell-with-claude", None).is_none(),
        "a shell's exit is not the AI session's"
    );

    // A direct-exec claude whose session is confirmed: its exit is.
    open("direct-sess", "direct-pane");
    store.confirm_session("direct-sess");
    assert_eq!(
        pty_exit_session(&store, "direct-pane", Some(claude)).map(|r| r.claude_session_id),
        Some("direct-sess".to_string())
    );
    // ...but not when the confirmed session is another CLI's.
    assert!(pty_exit_session(
        &store,
        "direct-pane",
        Some(qontinui_runner_lib::cli_profile::codex::ID)
    )
    .is_none());
}

/// U1: a respawned `--resume` that fails — its screen shows the profile's
/// resume-failure marker, or it exits within seconds — is `resume_failed`
/// (never retried), not `process_exited` (resumed again, up to the cap).
#[test]
fn a_failed_resume_exit_is_resume_failed_not_a_crash_to_resume() {
    let profile = qontinui_runner_lib::cli_profile::profile_for(provider()).unwrap();
    let exit = |resumed: bool, lifetime: u64, screen: &'static str, code: i32| PtyExit {
        code: Some(code),
        provider: Some(provider()),
        resumed,
        lifetime: Duration::from_secs(lifetime),
        screen,
    };
    let kind_of = |e: &PtyExit<'_>| {
        classify(&pty_exit_signal(Some(profile), e), profile).map(|f| (f.kind, f.recovery_policy))
    };

    let marker = "No conversation found with session ID: 0b7e2a3c-1d4f-4a5b-9c8d-7e6f5a4b3c2d\n$ ";
    // The marker on screen, however long it ran.
    assert_eq!(
        kind_of(&exit(true, 300, marker, 1)),
        Some((FailureKind::ResumeFailed, RecoveryPolicy::Never))
    );
    // No marker, but gone within seconds.
    assert_eq!(
        kind_of(&exit(true, 2, "", 1)),
        Some((FailureKind::ResumeFailed, RecoveryPolicy::Never))
    );
    // A resumed session that ran a while and then crashed is a crash.
    assert_eq!(
        kind_of(&exit(true, 300, "", 1)),
        Some((FailureKind::ProcessExited, RecoveryPolicy::ResumeSameId))
    );
    // A fresh launch is never a failed resume, marker or not.
    assert_eq!(
        kind_of(&exit(false, 2, marker, 1)),
        Some((FailureKind::ProcessExited, RecoveryPolicy::ResumeSameId))
    );
    // A clean exit (an operator's own `/exit`) is no failure at all.
    assert_eq!(kind_of(&exit(true, 2, marker, 0)), None);
    // The marker in the scrollback ABOVE the last rows — a long resumed
    // session that quoted it, then crashed — is a crash, not a failed
    // resume that is never retried.
    let quoted: &'static str = Box::leak(
        format!(
            "{marker}\n{}",
            (0..RESUME_MARKER_ROWS)
                .map(|i| format!("later output {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
        .into_boxed_str(),
    );
    assert_eq!(
        kind_of(&exit(true, 300, quoted, 1)),
        Some((FailureKind::ProcessExited, RecoveryPolicy::ResumeSameId))
    );
}

/// C2: the PTY resume relaunches the Claude CLI, so it refuses any other
/// provider's record (and an id unsafe on a command line) instead of
/// typing `claude --resume <codex id>`.
#[test]
fn in_place_resume_refuses_a_session_it_cannot_relaunch() {
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
    let record = |id: &str, provider: &str| {
        crate::commands::terminal::record_pinned_session_open(
            &store,
            id.to_string(),
            format!("term-{id}"),
            Some("/acct".to_string()),
            "/w".to_string(),
            "t".to_string(),
            "default".to_string(),
            0,
            provider.to_string(),
            None,
        );
        store.get(id).unwrap()
    };
    let claude = record(
        "0b7e2a3c-1d4f-4a5b-9c8d-7e6f5a4b3c2d",
        qontinui_runner_lib::cli_profile::claude::ID,
    );
    assert_eq!(resume_in_place_supported(&claude), Ok(()));
    let codex = record(
        "01a0ef49-1234-7abc-8def-0123456789ab",
        qontinui_runner_lib::cli_profile::codex::ID,
    );
    let why = resume_in_place_supported(&codex).unwrap_err();
    assert!(why.contains("codex"), "{why}");
    let mut unsafe_id = claude.clone();
    unsafe_id.claude_session_id = "x;rm -rf ~".to_string();
    assert!(resume_in_place_supported(&unsafe_id).is_err());

    // And the decision says so up front: a codex exit is never planned
    // as a resume, even under a policy that asks for one.
    let mut f = classify(
        &FailureSignal::Exit {
            code: Some(1),
            signal: None,
        },
        qontinui_runner_lib::cli_profile::profile_for(qontinui_runner_lib::cli_profile::claude::ID)
            .unwrap(),
    )
    .unwrap();
    f.recovery_policy = RecoveryPolicy::ResumeSameId;
    let target = RecoveryTarget::Pty {
        terminal_id: "term-codex".into(),
        record: Some(Box::new(codex)),
    };
    assert!(matches!(
        plan_for(&target, &f, Instant::now()),
        Plan::Declined(why) if why.contains("codex")
    ));
}

/// A crash resume stands down for a gate continuation, which coord
/// re-delivers. A session another mover holds is still planned — the resume
/// waits for that mover — so its crash is never dropped.
#[test]
fn a_crash_resume_stands_down_for_another_owner_of_the_session() {
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
    let sid = uuid::Uuid::new_v4().to_string();
    let term = format!("term-{sid}");
    crate::commands::terminal::record_pinned_session_open(
        &store,
        sid.clone(),
        term.clone(),
        Some("/acct".to_string()),
        "/w".to_string(),
        "t".to_string(),
        "default".to_string(),
        0,
        qontinui_runner_lib::cli_profile::claude::ID.to_string(),
        None,
    );
    let record = store.get(&sid).unwrap();
    let f = classify(
        &FailureSignal::Exit {
            code: Some(1),
            signal: None,
        },
        qontinui_runner_lib::cli_profile::profile_for(qontinui_runner_lib::cli_profile::claude::ID)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(f.recovery_policy, RecoveryPolicy::ResumeSameId);
    let target = RecoveryTarget::Pty {
        terminal_id: term.clone(),
        record: Some(Box::new(record)),
    };
    let now = Instant::now();

    let claim = super::super::in_flight::SessionInFlight::claim(&sid, "account-migration").unwrap();
    assert!(matches!(plan_for(&target, &f, now), Plan::PtyResume(_)));
    drop(claim);

    crate::agent_runtime::register_restored_continuation(term.clone(), uuid::Uuid::new_v4(), None);
    assert!(matches!(
        plan_for(&target, &f, now),
        Plan::Declined(why) if why.contains("continuation")
    ));
    crate::agent_runtime::deregister_continuation_for_test(&term);
    assert!(matches!(plan_for(&target, &f, now), Plan::PtyResume(_)));

    // One that had finished is not announced as coming back.
    store.set_finished(&sid, true, None).unwrap();
    let finished = RecoveryTarget::Pty {
        terminal_id: term,
        record: store.get(&sid).map(Box::new),
    };
    assert!(matches!(
        plan_for(&finished, &f, now),
        Plan::Declined(why) if why == SESSION_HAD_FINISHED
    ));
}

fn open_claude_row(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    sid: &str,
    term: &str,
) -> TerminalSessionRecord {
    crate::commands::terminal::record_pinned_session_open(
        store,
        sid.to_string(),
        term.to_string(),
        Some("/acct".to_string()),
        "/w".to_string(),
        "t".to_string(),
        "default".to_string(),
        0,
        qontinui_runner_lib::cli_profile::claude::ID.to_string(),
        None,
    );
    store.confirm_session(sid);
    store.get(sid).unwrap()
}

/// An exit inside a mover's proof is the mover's. One while the mover only
/// still holds the session — a migration typing its follow-up — is a
/// failure to report.
#[test]
fn an_exit_under_proof_is_its_movers() {
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
    let sid = uuid::Uuid::new_v4().to_string();
    let record = open_claude_row(&store, &sid, "pane");

    let _claim =
        super::super::in_flight::SessionInFlight::claim(&sid, "account-migration").unwrap();
    store.hold_session_closes(&sid);
    assert!(exit_under_proof(&store, &record));
    store.release_session_hold(&sid);
    assert!(
        !exit_under_proof(&store, &record),
        "the claim outlives the proof and answers for nothing"
    );
}

/// An adopted pane's child is known by its command line: the AI CLI and
/// whether it resumed, on both platforms' forms; a shell stays a shell.
#[test]
fn an_adopted_child_is_identified_by_its_command_line() {
    use session_lifecycle::Argv;
    let cli = |argv: Argv| PaneCli::from_argv(&argv_words(&argv));
    let sid = "0b7e2a3c-1d4f-4a5b-9c8d-7e6f5a4b3c2d";
    let resumed = cli(Argv::Line(format!(
        r#""C:\Program Files\claude\claude.exe" --resume {sid} "do \"it\" now""#
    )))
    .unwrap();
    assert_eq!(
        resumed.provider,
        qontinui_runner_lib::cli_profile::claude::ID
    );
    assert!(resumed.resumed);
    let fresh = cli(Argv::Elements(vec![
        "/home/u/.local/bin/claude".into(),
        "--resume is only prompt text".into(),
    ]))
    .unwrap();
    assert!(!fresh.resumed);
    assert_eq!(cli(Argv::Line("powershell.exe -NoLogo".into())), None);
    assert_eq!(
        argv_words(&Argv::Line(r#"a "b \"c\" d" "" e"#.into())),
        ["a", "b \"c\" d", "", "e"]
    );
    // A quoted path ending in an escaped backslash does not swallow what
    // follows it.
    let after_dir = cli(Argv::Line(format!(
        r#"claude.exe --add-dir "D:\my dir\\" --resume {sid}"#
    )))
    .unwrap();
    assert!(after_dir.resumed);
}

/// The proof watches the dead pane for as long as it runs: closed mid-proof
/// it ends the proof at once, closed by the time the proof answers it is
/// still filed, and a pane that stays listed changes nothing.
#[tokio::test]
async fn the_proof_ends_when_the_dead_pane_is_closed() {
    use crate::terminal::respawn_liveness::LivenessVerdict;
    use std::cell::Cell;
    let tick = Duration::from_millis(1);

    let (looks, closed) = (Cell::new(0), Cell::new(false));
    let verdict = resume_in_place::proof_while_dead_pane_listed(
        std::future::pending(),
        || {
            looks.set(looks.get() + 1);
            looks.get() < 4
        },
        tick,
        || closed.set(true),
    )
    .await;
    assert_eq!(verdict, LivenessVerdict::Pending);
    assert!(closed.get());

    let (listed, closed) = (Cell::new(true), Cell::new(false));
    let proof = async {
        listed.set(false);
        LivenessVerdict::Alive
    };
    resume_in_place::proof_while_dead_pane_listed(
        proof,
        || listed.get(),
        tick,
        || closed.set(true),
    )
    .await;
    assert!(closed.get());

    let closed = Cell::new(false);
    let proof = std::future::ready(LivenessVerdict::Alive);
    let verdict =
        resume_in_place::proof_while_dead_pane_listed(proof, || true, tick, || closed.set(true))
            .await;
    assert_eq!(verdict, LivenessVerdict::Alive);
    assert!(!closed.get());
}

/// The operator closing the DEAD pane's tab during the proof reaches the
/// respawn as a user close of the pane under proof.
#[test]
fn a_dead_pane_closed_during_the_proof_ends_the_resume() {
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
    let sid = uuid::Uuid::new_v4().to_string();
    let dead = open_claude_row(&store, &sid, "dead");
    store.hold_session_closes(&sid);
    open_claude_row(&store, &sid, "new");
    resume_in_place::forward_close_of_dead_pane(&store, &dead, "new");
    assert!(store
        .peek_held_user_close(&sid, &["new".to_string()])
        .is_some());
}

/// What happened while a crash resume waited for its slot decides whether
/// it still spawns.
#[test]
fn a_waiting_crash_resume_yields_to_the_operator() {
    use crate::session::session_lifecycle_store::{
        SessionLifecycleStore, CLOSE_REASON_EXPLICIT, CLOSE_REASON_PTY_EXIT,
    };
    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
    let open = |term: &str| {
        crate::commands::terminal::record_pinned_session_open(
            &store,
            "sess".to_string(),
            term.to_string(),
            Some("/acct".to_string()),
            "/w".to_string(),
            "t".to_string(),
            "default".to_string(),
            0,
            qontinui_runner_lib::cli_profile::claude::ID.to_string(),
            None,
        )
    };
    open("dead");
    store.confirm_session("sess");
    let record = store.get("sess").unwrap();
    assert_eq!(
        resume_in_place::resume_overtaken(&store, &record, true),
        None
    );
    store.record_close_checked("sess", Some("dead"), CLOSE_REASON_PTY_EXIT);
    assert_eq!(
        resume_in_place::resume_overtaken(&store, &record, true),
        None,
        "the pane's own death does not cancel its resume"
    );
    // A session that had finished has nothing to come back for.
    store.set_finished("sess", true, None).unwrap();
    assert_eq!(
        resume_in_place::resume_overtaken(&store, &record, true),
        Some("the session had finished")
    );
    store.set_finished("sess", false, None).unwrap();
    assert_eq!(
        resume_in_place::resume_overtaken(&store, &record, true),
        None
    );
    // The operator closes the dead tab: the row's reason stays `pty-exit`.
    store.record_close_checked("sess", Some("dead"), CLOSE_REASON_EXPLICIT);
    assert_eq!(
        resume_in_place::resume_overtaken(&store, &record, true),
        None
    );
    assert_eq!(
        resume_in_place::resume_overtaken(&store, &record, false),
        Some("its pane was closed")
    );
    open("elsewhere");
    assert_eq!(
        resume_in_place::resume_overtaken(&store, &record, true),
        Some("the session already runs in another pane")
    );
    store.record_close_checked("sess", Some("elsewhere"), CLOSE_REASON_EXPLICIT);
    assert_eq!(
        resume_in_place::resume_overtaken(&store, &record, true),
        Some("the operator closed the session")
    );
}

/// The notice's wire shape: camelCase envelope around the schemas type.
#[test]
fn notice_wire_shape() {
    let profile = qontinui_runner_lib::cli_profile::profile_for(provider()).unwrap();
    let failure = classify(&FailureSignal::HandshakeTimeout, profile).unwrap();
    let v = serde_json::to_value(SessionFailureNotice {
        terminal_id: "t".into(),
        failure,
        active: true,
    })
    .unwrap();
    assert_eq!(v["terminalId"], "t");
    assert_eq!(v["active"], true);
    assert_eq!(v["failure"]["kind"], "resume_failed");
    assert_eq!(v["failure"]["evidence"]["confidence"], "hint");
    assert_eq!(v["failure"]["recoveryPolicy"], "never");
}
