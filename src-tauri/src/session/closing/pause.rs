//! Closing by itself stops on this computer after a close that ended something
//! (D8), until the cause is recorded or a person lets it go on.

use uuid::Uuid;

pub(crate) use super::memory::{Answer, Pause, SeenPause};
use super::state;

/// Closing may go on: `finding` names the cause of the pause. Answers what had
/// paused it: a finding may speak of one of several closes only.
pub(crate) async fn end(finding: Uuid) -> Option<Pause> {
    let was = state::with(|s| s.memory.pause.take())?;
    tracing::info!(%finding, ?was, "closing: no longer paused");
    super::pass::save().await;
    Some(was)
}

/// Closing may go on although nobody has named the cause: a person ordered it, with
/// `seen` before them.
pub(crate) async fn let_go_on(seen: &SeenPause) -> Answer {
    let (answer, order) = state::with(|s| {
        let answer = s.memory.let_go_on(seen, super::now());
        (answer, s.memory.let_go_on.clone())
    });
    match answer {
        Answer::GoesOn { .. } => {
            tracing::warn!(
                ?order,
                "closing: no longer paused, because a person ordered it"
            );
            super::pass::save().await;
        }
        Answer::Changed | Answer::NotPaused => {
            tracing::info!(
                ?answer,
                ?seen,
                "closing: a person's order to go on changed nothing"
            );
        }
    }
    answer
}
