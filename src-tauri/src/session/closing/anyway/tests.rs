use super::*;
use crate::session::in_flight::is_in_flight;
use crate::session::session_lifecycle_store::{test_open_record, ORIGIN_AUTHORITATIVE};
use crate::terminal::session::tests::{
    bare_shell_pane, live_claude_pane, live_claude_pane_with_child, ScriptedPane,
};
use crate::terminal::types::RemoteTabIdentity;

/// A runner with one tab and the session in it.
struct OneTab {
    manager: Arc<TerminalManager>,
    records: Arc<SessionLifecycleStore>,
    pane: ScriptedPane,
    id: String,
    session: String,
    _folder: tempfile::TempDir,
}

impl OneTab {
    fn with(pane: ScriptedPane) -> Self {
        let folder = tempfile::tempdir().unwrap();
        // Which tabs are ending and which sessions are moving is known to the
        // whole process, so no two tests may use the same ids.
        let [id, session] = [(); 2].map(|()| Uuid::new_v4().to_string());
        let records = SessionLifecycleStore::open(folder.path().join("records.json")).unwrap();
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
            _folder: folder,
        }
    }

    async fn order(&self, order: Order) -> Answer {
        let session = Some(self.session.as_str());
        carry_out(&self.manager, &self.records, &self.id, session, order).await
    }

    /// Claude Code leaves as soon as `now` holds.
    async fn leaves_when(&self, now: impl Fn(&ScriptedPane) -> bool) {
        for _ in 0..3_000 {
            if now(&self.pane) {
                return self.pane.claude_leaves();
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("Claude Code was never made to leave");
    }

    fn is_there(&self) -> bool {
        self.manager.get(&self.id).is_some()
    }

    /// Why the session's record is closed; `None` while it is open.
    fn closed_for(&self) -> Option<String> {
        self.records.get(&self.session).unwrap().close_reason
    }

    fn was_left_alone(&self) -> bool {
        let untouched = self.pane.typed().is_empty() && self.pane.kills() == 0;
        untouched && self.is_there() && self.closed_for().is_none()
    }
}

fn exit_typed(pane: &ScriptedPane) -> bool {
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
        (bare_shell_pane(), Order::Exit),
        (bare_shell_pane(), Order::Anyway),
        (the_process_is_gone, Order::Exit),
    ] {
        let tab = OneTab::with(pane);
        assert_eq!(tab.order(order).await, Answer::Ended(Way::Empty));
        assert!(tab.pane.typed().is_empty());
        assert!(!tab.is_there());
        assert_eq!(tab.closed_for(), on_purpose());
    }
}

#[tokio::test(start_paused = true)]
async fn a_tab_that_belongs_to_no_session_ends_as_well() {
    let tab = OneTab::with(live_claude_pane());
    let order = carry_out(&tab.manager, &tab.records, &tab.id, None, Order::Anyway);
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
