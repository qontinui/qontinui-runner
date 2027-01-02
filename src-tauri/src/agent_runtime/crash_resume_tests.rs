//! Tests of [`super`]. Each holds the registry's test lock and uses terminal,
//! gate and anchor names of its own.

use super::*;
use crate::session::continuation_outcome_outbox::remember_episode;
use crate::terminal::session::PaneExitFacts;
use std::time::{Duration, Instant};

const EPISODE: &str = "2027-01-02T09:00:00.000000+00:00";

fn lock() -> std::sync::MutexGuard<'static, ()> {
    CONTINUATION_REGISTRY_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

struct Crashed {
    terminal_id: String,
    anchor: String,
    gate_id: uuid::Uuid,
    device_id: uuid::Uuid,
}

/// A registered continuation with an anchor, a gate and a consuming device.
fn registered() -> Crashed {
    let c = Crashed {
        terminal_id: format!("crash-{}", uuid::Uuid::new_v4()),
        anchor: format!("unit:{}:phase", uuid::Uuid::new_v4()),
        gate_id: uuid::Uuid::new_v4(),
        device_id: uuid::Uuid::new_v4(),
    };
    register_continuation_session_with_device(
        c.terminal_id.clone(),
        Some(c.anchor.clone()),
        Some("run_skill:x".to_string()),
        Some(c.gate_id),
        Some(c.device_id),
    );
    remember_episode(c.gate_id, Some(EPISODE));
    c
}

fn slot(c: &Crashed) -> AnchorSlot {
    AnchorSlot {
        anchor: c.anchor.clone(),
        work_identity: Some("run_skill:x".to_string()),
    }
}

fn anchor_is_reserved(c: &Crashed) -> bool {
    lock_recover(continuation_sessions(), "continuation_sessions")
        .pending_slot_holder(&slot(c))
        .is_some()
}

fn crash(code: i32) -> Option<(PaneExitFacts, Instant)> {
    Some((
        PaneExitFacts {
            code: Some(code),
            close_requested: false,
        },
        Instant::now(),
    ))
}

#[test]
fn after_the_lift_the_exit_hook_has_nothing_to_report_and_the_anchor_is_held() {
    let _amb = crate::test_env::isolated_ambient();
    let _g = lock();
    let c = registered();
    let handoff = lift_with(&c.terminal_id, crash(1), || None).expect("a registered continuation");
    assert!(!hosts_live_continuation(&c.terminal_id));
    assert!(
        deregister_exited_continuation(&c.terminal_id).is_none(),
        "the exit hook finds no registration"
    );
    assert!(
        anchor_is_reserved(&c),
        "a second dispatch for the anchor waits"
    );
    let id = handoff.gate_identity().expect("the gate goes along");
    assert_eq!(
        (id.gate_id, id.consuming_device_id),
        (c.gate_id, c.device_id)
    );
    drop(handoff);
}

#[test]
fn a_pane_without_a_continuation_lifts_nothing() {
    let _g = lock();
    assert!(lift_with("an-operators-pane", crash(1), || None).is_none());
}

#[test]
fn a_resumed_session_is_the_continuation_in_its_new_pane() {
    let _amb = crate::test_env::isolated_ambient();
    let _g = lock();
    let c = registered();
    let new = format!("{}-resumed", c.terminal_id);
    lift_with(&c.terminal_id, crash(1), || None)
        .unwrap()
        .moved_to(&new);
    {
        let registry = lock_recover(continuation_sessions(), "continuation_sessions");
        let live = registry.live.get(&new).expect("registered on the new pane");
        assert_eq!(live.anchor_key.as_deref(), Some(c.anchor.as_str()));
        assert_eq!(live.work_identity.as_deref(), Some("run_skill:x"));
        assert_eq!(live.gate_id, Some(c.gate_id));
        assert_eq!(live.consuming_device_id, Some(c.device_id));
        assert!(!live.shell_hosted);
    }
    assert!(!anchor_is_reserved(&c), "the live row holds the anchor now");
    // The episode stays for the session's own later end.
    let ended = deregister_exited_continuation(&new).unwrap();
    assert_eq!(
        ended.report_to().unwrap().dispatched_at.as_deref(),
        Some(EPISODE)
    );
}

#[test]
fn an_unresumed_crash_owes_one_report_of_the_original_exit() {
    let _amb = crate::test_env::isolated_ambient();
    let _g = lock();
    let c = registered();
    let owed = lift_with(&c.terminal_id, crash(137), || None)
        .unwrap()
        .give_up_for_test();
    assert_eq!(
        owed.gate,
        Some(ExitedGate {
            gate_id: c.gate_id,
            dispatched_at: Some(EPISODE.to_string()),
        })
    );
    assert_eq!(owed.consuming_device_id, Some(c.device_id));
    assert!(
        owed.detail.starts_with("exit=crashed code=137 "),
        "{}",
        owed.detail
    );
    assert!(owed.detail.ends_with(&c.terminal_id), "{}", owed.detail);
    assert!(!anchor_is_reserved(&c));
    assert!(
        deregister_exited_continuation(&c.terminal_id).is_none(),
        "nothing is left that could report a second time"
    );
}

/// The resume's task panicked or was aborted before a new pane had the session.
#[test]
fn a_handoff_dropped_without_a_new_pane_gives_the_session_up() {
    let _amb = crate::test_env::isolated_ambient();
    let _g = lock();
    let c = registered();
    drop(lift_with(&c.terminal_id, crash(1), || None).unwrap());
    assert!(!anchor_is_reserved(&c));
    assert!(!hosts_live_continuation(&c.terminal_id));
    assert_eq!(
        crate::session::continuation_outcome_outbox::take_episode(c.gate_id),
        None,
        "the report took the episode"
    );
}

/// The same, after the new pane had taken the session's row over.
#[test]
fn a_handoff_dropped_after_the_spawn_registers_the_new_pane() {
    let _amb = crate::test_env::isolated_ambient();
    let _g = lock();
    let c = registered();
    let new = format!("{}-resumed", c.terminal_id);
    let host = new.clone();
    drop(lift_with(&c.terminal_id, crash(1), move || Some(host)).unwrap());
    assert!(hosts_live_continuation(&new));
    let ended = deregister_exited_continuation(&new).unwrap();
    assert_eq!(ended.report_to().map(|g| g.gate_id), Some(c.gate_id));
}

#[test]
fn only_an_interrupt_of_a_continuation_reads_as_ended_on_purpose() {
    let _g = lock();
    let c = registered();
    assert!(continuation_ended_on_purpose(&c.terminal_id, Some(130)));
    assert!(!continuation_ended_on_purpose(&c.terminal_id, Some(1)));
    assert!(!continuation_ended_on_purpose(&c.terminal_id, None));
    deregister_continuation_for_test(&c.terminal_id);
    assert!(!continuation_ended_on_purpose(&c.terminal_id, Some(130)));
}

#[test]
fn an_exited_pane_is_dead_only_once_its_exit_has_settled() {
    assert!(pane_counts_as_live(true, None));
    assert!(pane_counts_as_live(false, None), "no exit recorded yet");
    assert!(pane_counts_as_live(false, Some(Duration::from_millis(50))));
    assert!(!pane_counts_as_live(false, Some(EXIT_SETTLE_GRACE)));
}
