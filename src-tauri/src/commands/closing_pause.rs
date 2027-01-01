//! A person's order that finished sessions close by themselves again, after one
//! was closed with work left.
//!
//! On purpose only here and not at an HTTP door: nothing there tells a person from
//! an agent. An agent ends the pause with a finding that names the cause
//! (`POST /sessions/closing/unpause`, `mcp::closing_door`).

use crate::session::closing::pause::{self, Answer, SeenPause};

/// `seen`: the pause as the window showed it. When more was found since, nothing
/// is changed.
#[tauri::command]
pub async fn let_closing_go_on(seen: SeenPause) -> Answer {
    pause::let_go_on(&seen).await
}
