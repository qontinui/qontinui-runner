use super::*;

use std::collections::HashMap;

use crate::process_capture::process_tree::ProcessSnapshot;
use crate::session::duplicate_hosts::HandoffExclusions;
use crate::session::reconcile::tests::{cand, no_cmdlines, pty_anchored, FakeIndex};
use crate::session::reconcile::{run_reconcile_with_provider, ReconcileAction};
use crate::session::run_record_emitter::tests::{emitter, SID};
use crate::session::session_lifecycle_store::SessionLifecycleStore;

/// A pane whose claude is known only by its start time, and the one transcript
/// that fits it.
fn bound_session(transcript: &str, live_headless: &HashSet<String>) -> Option<String> {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
    let index = FakeIndex {
        by_wd: HashMap::from([(
            "C:/repo".to_string(),
            vec![cand(transcript, "C:/cfg", Some(1_500))],
        )]),
        existing_ids: HashSet::from([transcript.to_string()]),
    };
    let actions = run_reconcile_with_provider(
        &store,
        &[pty_anchored("term-1", 100, 1_000, "C:/repo")],
        &ProcessSnapshot::default(),
        &index,
        &no_cmdlines(),
        &HashMap::new(),
        &HandoffExclusions::default(),
        live_headless,
    );
    actions.into_iter().find_map(|action| match action {
        ReconcileAction::Bind { session_id, .. } => Some(session_id),
        _ => None,
    })
}

#[test]
fn rung_three_binds_no_pane_to_a_live_headless_session_and_still_binds_another() {
    let (em, _outbox, _dir) = emitter(true);
    em.agentic_start(SID, None, None, None);
    let live = || em.open_headless_runs().into_iter().collect::<HashSet<_>>();
    assert_eq!(bound_session(SID, &live()), None);
    assert_eq!(
        bound_session("other-session", &live()).as_deref(),
        Some("other-session")
    );
    em.agentic_end(SID, None);
    assert_eq!(
        bound_session(SID, &live()).as_deref(),
        Some(SID),
        "no process runs it headless any more"
    );
}
