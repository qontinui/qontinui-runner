//! Closing by itself stops on this computer after a close that ended something
//! (D8), until the cause is recorded.

use uuid::Uuid;

use super::state;

/// Closing may go on: `finding` names the cause of the pause. Answers whether it
/// was paused.
pub(crate) async fn end(finding: Uuid) -> bool {
    let was = state::with(|s| s.memory.pause.take());
    if let Some(pause) = &was {
        tracing::info!(%finding, session = %pause.claude_session_id, "closing: no longer paused");
        super::pass::save().await;
    }
    was.is_some()
}
