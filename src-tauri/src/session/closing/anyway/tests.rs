use super::*;
use crate::session::in_flight::is_in_flight;
use crate::session::local_store::OutboxWriter;
use crate::session::run_record_emitter::tests::bodies;
use crate::session::run_record_emitter::{AgenticRunLedger, RunRecordEmitter};
use crate::session::run_seq_counter::RunSeqCounter;
use crate::session::session_lifecycle_store::{test_open_record, ORIGIN_AUTHORITATIVE};
use crate::terminal::session::tests::{
    bare_shell_pane, live_claude_pane, live_claude_pane_with_child, npm_claude_pane,
    shell_pane_with, ScriptedPane,
};
use crate::terminal::types::RemoteTabIdentity;

/// A runner with one tab and the session in it.
pub(crate) struct OneTab {
    manager: Arc<TerminalManager>,
    records: Arc<SessionLifecycleStore>,
    pane: ScriptedPane,
    id: String,
    session: String,
    outbox: Arc<OutboxWriter>,
    _folder: tempfile::TempDir,
}

impl OneTab {
    pub(crate) fn with(pane: ScriptedPane) -> Self {
        let folder = tempfile::tempdir().unwrap();
        // Which tabs are ending and which sessions are moving is known to the
        // whole process, so no two tests may use the same ids.
        let [id, session] = [(); 2].map(|()| Uuid::new_v4().to_string());
        let counter = Arc::new(RunSeqCounter::in_memory());
        let file = folder.path().join("records.json");
        let records = SessionLifecycleStore::open_with_counter(file, counter.clone()).unwrap();
        let outbox = Arc::new(OutboxWriter::open(folder.path().join("outbox.jsonl")).unwrap());
        records.attach_run_record_emitter(Arc::new(RunRecordEmitter::with_parts(
            outbox.clone(),
            Uuid::from_u128(7),
            Box::new(|_: &str| None),
            Box::new(|| true),
            AgenticRunLedger::open(None, counter),
        )));
        records.record_open(TerminalSessionRecord {
            terminal_id: id.clone(),
            origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
            confirmed_at: Some(1),
            ..test_open_record(&session)
        });
        let manager = Arc::new(TerminalManager::new());
        manager.insert_for_test(&id, pane.session.clone());
        OneTab {
            manager,
            records: Arc::new(records),
            pane,
            id,
            session,
            outbox,
            _folder: folder,
        }
    }

    /// Where a session of its own runs in the tab, this one belongs there.
    fn of_session(mut self, session: &str) -> Self {
        self.records.record_open(TerminalSessionRecord {
            terminal_id: self.id.clone(),
            origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
            confirmed_at: Some(1),
            ..test_open_record(session)
        });
        self.session = session.to_string();
        self
    }

    pub(crate) async fn order(&self, order: Order) -> Answer {
        let session = Some(self.session.as_str());
        end_with_its_session(&self.manager, &self.records, &self.id, session, order).await
    }

    /// Claude Code leaves as soon as `now` holds.
    pub(crate) async fn leaves_when(&self, now: impl Fn(&ScriptedPane) -> bool) {
        for _ in 0..3_000 {
            if now(&self.pane) {
                return self.pane.claude_leaves();
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("Claude Code was never made to leave");
    }

    pub(crate) fn is_there(&self) -> bool {
        self.manager.get(&self.id).is_some()
    }

    /// The run began, and its start is out.
    fn running(self) -> Self {
        self.records.touch(&self.session);
        self
    }

    /// Every start and end reported: which, of which run, and why.
    fn runs(&self) -> Vec<(String, u64, Option<String>)> {
        let all = bodies(&self.outbox).into_iter();
        all.filter(|b| b["event"] != "merge")
            .map(|b| {
                (
                    b["event"].as_str().unwrap().to_string(),
                    b["run_seq"].as_u64().unwrap(),
                    b["close_reason"].as_str().map(str::to_string),
                )
            })
            .collect()
    }

    /// When the run ended, as it was reported.
    fn ended_at(&self) -> i64 {
        let all = bodies(&self.outbox);
        let end = all.iter().find(|b| b["event"] == "end").unwrap();
        let at = end["ended_at"].as_str().unwrap();
        let at = chrono::DateTime::parse_from_rfc3339(at).unwrap();
        at.timestamp_millis()
    }

    /// The order, up to where the tab is taken away.
    async fn held_and_closed(&self) -> RunHeld {
        let session = self.session.as_str();
        let run = RunHeld::of(
            &self.manager,
            &self.records,
            &self.id,
            session,
            Order::Anyway,
        );
        write_on_purpose(&self.manager, &self.records, &self.id, Some(session))
            .await
            .unwrap();
        run
    }

    /// Why the session's record is closed; `None` while it is open.
    fn closed_for(&self) -> Option<String> {
        self.records.get(&self.session).unwrap().close_reason
    }

    pub(crate) fn was_left_alone(&self) -> bool {
        let untouched = self.pane.typed().is_empty() && self.pane.kills() == 0;
        untouched && self.is_there() && self.closed_for().is_none()
    }
}

pub(crate) fn exit_typed(pane: &ScriptedPane) -> bool {
    pane.typed().ends_with(b"/exit\r")
}

fn killed(pane: &ScriptedPane) -> bool {
    pane.kills() > 0
}

fn on_purpose() -> Option<String> {
    Some(CLOSE_REASON_EXPLICIT.to_string())
}

#[tokio::test(start_paused = true)]
async fn a_session_idle_at_an_empty_prompt_leaves_by_exit() {
    for order in [Order::Exit, Order::Anyway] {
        let tab = OneTab::with(live_claude_pane());
        let (answer, ()) = tokio::join!(tab.order(order), tab.leaves_when(exit_typed));
        assert_eq!(answer, Answer::Ended(Way::Exit), "{order:?}");
        assert_eq!(tab.pane.typed(), b"/exit\r");
        assert!(!tab.is_there());
        assert_eq!(tab.closed_for(), on_purpose());
    }
}

/// Something runs under Claude Code and its status cannot be read: it may be at
/// work.
#[tokio::test(start_paused = true)]
async fn a_session_that_may_be_at_work_is_typed_nothing_and_goes_by_its_x() {
    let tab = OneTab::with(live_claude_pane_with_child(77));
    let (answer, ()) = tokio::join!(tab.order(Order::Anyway), tab.leaves_when(killed));
    assert_eq!(answer, Answer::Ended(Way::Killed));
    assert!(tab.pane.typed().is_empty());
    assert!(!tab.is_there());
    assert_eq!(tab.closed_for(), on_purpose());
}

#[tokio::test(start_paused = true)]
async fn a_session_that_does_not_leave_by_exit_goes_by_its_x() {
    let tab = OneTab::with(live_claude_pane());
    let (answer, ()) = tokio::join!(tab.order(Order::Anyway), tab.leaves_when(killed));
    assert_eq!(answer, Answer::Ended(Way::Killed));
    assert!(exit_typed(&tab.pane));
    assert!(!tab.is_there());
}

#[tokio::test(start_paused = true)]
async fn without_anyway_nothing_but_exit_ends_it() {
    let tab = OneTab::with(live_claude_pane_with_child(77));
    let answer = tab.order(Order::Exit).await;
    let refused = matches!(
        answer,
        Answer::StillThere(Ok(GracefulExitOutcome::Refused { .. }))
    );
    assert!(refused, "{answer:?}");
    assert!(tab.was_left_alone());

    let tab = OneTab::with(live_claude_pane());
    let answer = tab.order(Order::Exit).await;
    let stuck = matches!(
        answer,
        Answer::StillThere(Ok(GracefulExitOutcome::ExitStuck { .. }))
    );
    assert!(stuck, "{answer:?}");
    assert_eq!((tab.pane.kills(), tab.is_there()), (0, true));
    assert_eq!(tab.closed_for(), None);
}

#[tokio::test(start_paused = true)]
async fn a_tab_without_claude_code_is_taken_away() {
    let the_process_is_gone = bare_shell_pane();
    the_process_is_gone.session.set_alive_for_test(false);
    for (pane, order) in [
        (shell_pane_with(&[]), Order::Exit),
        (bare_shell_pane(), Order::Anyway),
        (shell_pane_with(&[(77, "cargo")]), Order::Anyway),
        (the_process_is_gone, Order::Exit),
    ] {
        let tab = OneTab::with(pane);
        assert_eq!(tab.order(order).await, Answer::Ended(Way::Empty));
        assert!(tab.pane.typed().is_empty());
        assert!(!tab.is_there());
        assert_eq!(tab.closed_for(), on_purpose());
    }
}

/// Whoever only wanted the session to end keeps the build that runs in its shell.
#[tokio::test(start_paused = true)]
async fn without_anyway_a_tab_in_which_something_else_runs_stays() {
    let tab = OneTab::with(shell_pane_with(&[(77, "cargo")]));
    let answer = tab.order(Order::Exit).await;
    let why = "cargo still runs in its shell".to_string();
    assert_eq!(answer, Answer::StillThere(Err(why)));
    assert!(tab.was_left_alone());

    // What runs there cannot be read.
    let tab = OneTab::with(bare_shell_pane());
    let answer = tab.order(Order::Exit).await;
    assert!(matches!(answer, Answer::StillThere(Err(_))), "{answer:?}");
    assert!(tab.was_left_alone());
}

/// Windows still knows under which shell it was started.
#[tokio::test(start_paused = true)]
async fn claude_code_that_outlived_its_shell_is_not_called_closed() {
    let pane = live_claude_pane();
    pane.session.set_alive_for_test(false);
    let tab = OneTab::with(pane);
    let answer = tab.order(Order::Exit).await;
    assert_eq!(answer, Answer::LivesOn(tab.pane.claude_pids.clone()));
    assert!(!tab.is_there());
}

/// Claude Code's own record names it. The tab's is older.
#[tokio::test(start_paused = true)]
async fn another_session_in_the_tab_is_not_ended() {
    for order in [Order::Exit, Order::Anyway] {
        let tab = OneTab::with(npm_claude_pane());
        let answer = tab.order(order).await;
        assert_eq!(answer, Answer::Refused(Refusal::SessionChanged));
        assert!(tab.was_left_alone());
    }
    let tab = OneTab::with(npm_claude_pane()).of_session("npm-session");
    assert!(tab.order(Order::Anyway).await.tab_is_gone());
}

#[tokio::test(start_paused = true)]
async fn a_tab_that_belongs_to_no_session_ends_as_well() {
    let tab = OneTab::with(live_claude_pane());
    let order = end_with_its_session(&tab.manager, &tab.records, &tab.id, None, Order::Anyway);
    let (answer, ()) = tokio::join!(order, tab.leaves_when(exit_typed));
    assert_eq!(answer, Answer::Ended(Way::Exit));
    assert!(!tab.is_there());
}

/// Claude Code may outlive its tab. That is not called closed.
#[tokio::test(start_paused = true)]
async fn what_lives_on_is_named() {
    let tab = OneTab::with(live_claude_pane_with_child(77));
    let answer = tab.order(Order::Anyway).await;
    assert_eq!(answer, Answer::LivesOn(tab.pane.claude_pids.clone()));
    assert!(answer.tab_is_gone() && !tab.is_there());
    assert_eq!(tab.closed_for(), on_purpose());
}

#[tokio::test(start_paused = true)]
async fn whether_it_lives_on_may_be_unreadable() {
    let tab = OneTab::with(live_claude_pane());
    let answer = end_by_its_x(&tab.manager, &tab.id, None).await;
    assert!(matches!(answer, Answer::Unread(_)), "{answer:?}");
    assert!(answer.tab_is_gone() && !tab.is_there());
}

#[tokio::test(start_paused = true)]
async fn a_look_that_failed_is_made_once_more() {
    let unread = || ClaudeProbe::Unreadable("no table".into());
    let pane = live_claude_pane();
    let readable = probe_claude_under(pane.session.child_pid(), Vec::new()).await;
    assert_ne!(readable, unread());
    for (looks, comes_to, made) in [
        ([unread(), readable.clone()], readable.clone(), 2),
        ([unread(), unread()], unread(), 2),
        ([readable.clone(), unread()], readable.clone(), 1),
    ] {
        let next = std::cell::Cell::new(0);
        let look = || {
            let look = looks[next.get()].clone();
            next.set(next.get() + 1);
            async move { look }
        };
        assert_eq!(look_twice(look).await, comes_to);
        assert_eq!(next.get(), made);
    }
}

#[test]
fn a_tab_is_away_only_when_somebody_took_it() {
    let failed = |why: &str| Err(why.to_string());
    assert_eq!(is_away(Ok(()), false), Ok(()));
    assert!(is_away(Ok(()), true).is_err());
    let gone_already = failed("Terminal session not found: t");
    assert_eq!(is_away(gone_already, false), Ok(()));
    // Nobody can see it then, and it is there.
    let unread = failed("Sessions lock poisoned: PoisonError");
    assert_eq!(is_away(unread.clone(), false), unread);
}

fn start_of(run: u64) -> (String, u64, Option<String>) {
    ("start".to_string(), run, None)
}

fn end_of(run: u64, why: &str) -> (String, u64, Option<String>) {
    ("end".to_string(), run, Some(why.to_string()))
}

/// The end was written down before it was tried.
#[tokio::test]
async fn a_session_whose_tab_did_not_go_comes_back_with_the_next_start() {
    let tab = OneTab::with(live_claude_pane()).running();
    let run = tab.held_and_closed().await;
    assert_eq!(tab.closed_for(), on_purpose());
    run.settle(None).await;
    let now = tab.records.get(&tab.session).unwrap();
    assert!(tabs::is_open(&now));
    assert_eq!((now.close_reason, now.terminal_id), (None, tab.id.clone()));
    // Its run went on all the time.
    tab.records.touch(&tab.session);
    tab.records.send_owed_ends();
    assert_eq!(tab.runs(), [start_of(1)]);
    tab.records.record_close(&tab.session, "pty-exit");
    assert_eq!(tab.runs(), [start_of(1), end_of(1, "pty-exit")]);

    // One that was closed before the order stays so.
    tab.held_and_closed().await.settle(None).await;
    assert_eq!(tab.closed_for(), on_purpose());
    assert_eq!(tab.runs().len(), 2);
}

/// An order that is given up half-way settles by what became of the tab.
#[tokio::test]
async fn an_order_given_up_half_way_leaves_no_run_in_doubt() {
    for goes in [false, true] {
        let tab = OneTab::with(live_claude_pane()).running();
        let run = tab.held_and_closed().await;
        if goes {
            tab.manager.close(&tab.id).unwrap();
        }
        drop(run);
        let settled = || match goes {
            true => tab.runs().len() == 2,
            false => tab.closed_for().is_none(),
        };
        for _ in 0..2_000 {
            if settled() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        assert!(settled(), "goes: {goes}");
        let expected = [start_of(1), end_of(1, CLOSE_REASON_EXPLICIT)];
        assert_eq!(tab.runs(), expected[..1 + usize::from(goes)]);
    }
}

/// The window says `pty-exit` as soon as the process is gone, before or after the
/// order has written its own close. The run ends once, on purpose, when the
/// process went.
#[tokio::test(start_paused = true)]
async fn a_forced_end_is_one_end_on_purpose_at_the_time_the_process_went() {
    for order in [Order::Exit, Order::Anyway] {
        let tab = OneTab::with(live_claude_pane()).running();
        let went = std::cell::Cell::new((0, 0));
        let leaves = async {
            tab.leaves_when(|pane| {
                let typed = exit_typed(pane);
                if typed {
                    // The order is older than the end of the process by this.
                    std::thread::sleep(Duration::from_millis(30));
                }
                typed
            })
            .await;
            let from = Utc::now().timestamp_millis();
            tab.records.record_close(&tab.session, "pty-exit");
            went.set((from, Utc::now().timestamp_millis()));
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(tab.runs(), [start_of(1)], "{order:?}: not known yet");
        };
        let (answer, ()) = tokio::join!(tab.order(order), leaves);
        assert_eq!(answer, Answer::Ended(Way::Exit));
        let expected = [start_of(1), end_of(1, CLOSE_REASON_EXPLICIT)];
        assert_eq!(tab.runs(), expected, "{order:?}");
        let (from, to) = went.get();
        assert!((from..=to).contains(&tab.ended_at()), "{order:?}");
    }
}

/// Nobody but the order saw it go: then it ended when the tab was gone.
#[tokio::test(start_paused = true)]
async fn a_forced_end_nobody_else_saw_ends_when_the_tab_is_gone() {
    let tab = OneTab::with(live_claude_pane()).running();
    let went = std::cell::Cell::new(0);
    let leaves = async {
        tab.leaves_when(|pane| {
            let typed = exit_typed(pane);
            if typed {
                std::thread::sleep(Duration::from_millis(30));
                went.set(Utc::now().timestamp_millis());
            }
            typed
        })
        .await;
    };
    let (_, ()) = tokio::join!(tab.order(Order::Anyway), leaves);
    assert_eq!(tab.runs().len(), 2);
    assert!(tab.ended_at() >= went.get());
}

/// While Claude Code still runs, its hook may open the record again.
#[tokio::test(start_paused = true)]
async fn a_record_opened_again_during_the_order_keeps_its_one_run() {
    let tab = OneTab::with(live_claude_pane()).running();
    let leaves = async {
        tab.leaves_when(|pane| {
            let typed = exit_typed(pane);
            if typed {
                assert_eq!(tab.closed_for(), on_purpose());
                let mut again = tab.records.get(&tab.session).unwrap();
                again.state = "open".to_string();
                tab.records.record_open(again);
                tab.records.touch(&tab.session);
                assert_eq!(tab.closed_for(), None);
            }
            typed
        })
        .await;
    };
    let (answer, ()) = tokio::join!(tab.order(Order::Anyway), leaves);
    assert_eq!(answer, Answer::Ended(Way::Exit));
    assert_eq!(tab.closed_for(), on_purpose());
    assert_eq!(tab.runs(), [start_of(1), end_of(1, CLOSE_REASON_EXPLICIT)]);
}

#[tokio::test(start_paused = true)]
async fn a_refused_or_failed_order_ends_no_run() {
    let tab = OneTab::with(live_claude_pane()).running();
    tab.records.hold_session_closes(&tab.session);
    assert_eq!(
        tab.order(Order::Anyway).await,
        Answer::Refused(Refusal::BeingMoved)
    );
    tab.records.release_session_hold(&tab.session);
    tab.records.touch(&tab.session);
    assert_eq!(tab.runs(), [start_of(1)]);
    // Nothing is held any more: an ordinary end is reported at once, as it was.
    tab.records.record_close(&tab.session, "pty-exit");
    assert_eq!(tab.runs(), [start_of(1), end_of(1, "pty-exit")]);

    let tab = OneTab::with(live_claude_pane()).running();
    let answer = tab.order(Order::Exit).await;
    assert!(matches!(answer, Answer::StillThere(_)), "{answer:?}");
    assert_eq!(tab.runs(), [start_of(1)]);
}

/// The runner stops while the tab is being ended: the next start reports the end
/// the order wrote down.
#[tokio::test]
async fn a_stop_during_the_order_leaves_one_end_for_the_next_start() {
    let tab = OneTab::with(live_claude_pane()).running();
    let run = tab.held_and_closed().await;
    tab.records.send_owed_ends();
    assert_eq!(
        tab.runs(),
        [start_of(1)],
        "the poll does not send it either"
    );
    let next = tempfile::tempdir().unwrap();
    for file in std::fs::read_dir(tab._folder.path()).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), next.path().join(file.file_name())).unwrap();
    }
    run.settle(None).await;
    let owed = SessionLifecycleStore::open(next.path().join("records.json"))
        .unwrap()
        .get(&tab.session)
        .unwrap()
        .run
        .owed_ends;
    assert_eq!(owed.len(), 1);
    assert_eq!(owed[0].run.close_reason, on_purpose());
}

#[tokio::test(start_paused = true)]
async fn a_tab_that_somebody_is_ending_is_left_to_them() {
    let tab = OneTab::with(live_claude_pane());
    let ending = end_slots().try_acquire(&tab.id).unwrap();
    let answer = tab.order(Order::Anyway).await;
    assert_eq!(answer, Answer::Refused(Refusal::UnderWay));
    assert!(tab.was_left_alone());
    drop(ending);
    let (answer, ()) = tokio::join!(tab.order(Order::Anyway), tab.leaves_when(exit_typed));
    assert_eq!(answer, Answer::Ended(Way::Exit));
}

#[tokio::test(start_paused = true)]
async fn a_session_that_is_being_moved_is_not_ended() {
    let tab = OneTab::with(live_claude_pane());
    let moving = SessionInFlight::claim(&tab.session, "a-mover").unwrap();
    let answer = tab.order(Order::Anyway).await;
    assert_eq!(answer, Answer::Refused(Refusal::BeingMoved));
    assert!(tab.was_left_alone());
    drop(moving);

    // Its replacement is not proven alive yet. A close that comes meanwhile is
    // carried out afterwards, and one that was refused must not be.
    tab.records.hold_session_closes(&tab.session);
    let answer = tab.order(Order::Anyway).await;
    assert_eq!(answer, Answer::Refused(Refusal::BeingMoved));
    assert!(tab.was_left_alone());
    let kept = tab.records.peek_held_close(&tab.session, &tab.id);
    assert!(kept.is_none());
}

#[tokio::test(start_paused = true)]
async fn nobody_moves_a_session_while_it_is_ended() {
    let tab = OneTab::with(live_claude_pane());
    let leaves = async {
        tab.leaves_when(|pane| {
            let typed = exit_typed(pane);
            assert!(!typed || is_in_flight(&tab.session));
            typed
        })
        .await;
    };
    let (answer, ()) = tokio::join!(tab.order(Order::Anyway), leaves);
    assert_eq!(answer, Answer::Ended(Way::Exit));
    assert!(!is_in_flight(&tab.session));
}

#[tokio::test(start_paused = true)]
async fn a_tab_that_shows_a_session_of_another_computer_is_not_ended_here() {
    let tab = OneTab::with(live_claude_pane());
    tab.manager.set_remote_identity(
        &tab.id,
        RemoteTabIdentity {
            device_id: "d".into(),
            device_label: "another computer".into(),
            session_id: "s".into(),
            remote_terminal_id: "t".into(),
            grant_jti: "g".into(),
            history_available: false,
            tenant: None,
            last_reattach: None,
        },
    );
    let answer = tab.order(Order::Anyway).await;
    assert_eq!(answer, Answer::Refused(Refusal::OtherComputer));
    assert!(tab.was_left_alone());
}

/// The runner is stopping and has given the tab to the next one.
#[tokio::test(start_paused = true)]
async fn a_tab_that_was_handed_over_is_not_ended() {
    let tab = OneTab::with(live_claude_pane());
    tab.records.mark_terminal_handed_off(&tab.id);
    let answer = tab.order(Order::Anyway).await;
    assert_eq!(answer, Answer::Refused(Refusal::Starting));
    assert!(tab.was_left_alone());
}

#[tokio::test(start_paused = true)]
async fn a_tab_that_is_not_there_is_not_ended() {
    let tab = OneTab::with(live_claude_pane());
    tab.manager.close(&tab.id).unwrap();
    let answer = tab.order(Order::Anyway).await;
    assert_eq!(answer, Answer::Refused(Refusal::NoTab));
    assert_eq!(tab.closed_for(), None);
}

/// The window notes that a tab's process has ended as soon as it has, and a
/// session that ended like that comes back with the next start.
#[tokio::test(start_paused = true)]
async fn it_was_on_purpose_whoever_notes_the_end_first() {
    let tab = OneTab::with(live_claude_pane());
    let leaves = async {
        tab.leaves_when(exit_typed).await;
        tab.records.record_close(&tab.session, "pty-exit");
    };
    let (answer, ()) = tokio::join!(tab.order(Order::Exit), leaves);
    assert_eq!(answer, Answer::Ended(Way::Exit));
    assert_eq!(tab.closed_for(), on_purpose());
}

#[test]
fn only_an_end_in_this_tab_becomes_one_on_purpose() {
    let tab = OneTab::with(bare_shell_pane());
    tab.records.closed_on_purpose(&tab.session, &tab.id);
    assert_eq!(tab.closed_for(), None);
    tab.records.record_close(&tab.session, "pty-exit");
    tab.records.closed_on_purpose(&tab.session, "another-tab");
    assert_eq!(tab.closed_for().as_deref(), Some("pty-exit"));
    tab.records.closed_on_purpose(&tab.session, &tab.id);
    assert_eq!(tab.closed_for(), on_purpose());
}
