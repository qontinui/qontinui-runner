//! Closing by itself stops on this computer after a close that ended something
//! (D8), until the cause is recorded.

use uuid::Uuid;

pub(crate) use super::memory::Pause;
use super::state;

/// Closing may go on: `finding` names the cause of the pause. Answers what had
/// paused it: a finding may speak of one of several closes only.
pub(crate) async fn end(finding: Uuid) -> Option<Pause> {
    let was = state::with(|s| s.memory.pause.take())?;
    tracing::info!(%finding, ?was, "closing: no longer paused");
    super::pass::save().await;
    Some(was)
}
