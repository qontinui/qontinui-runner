//! Telling a session that its finish was taken back (D4), by a sentence the
//! runner types into its tab. The session believes that it is finished, and
//! nobody else would come to say otherwise.

use std::collections::HashMap;
use std::slice::from_ref;

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use session_lifecycle::closing::may_be_told;
use tracing::{info, warn};

use super::coord::SessionRow;
use super::facts::Round;
use super::memory::Pause;
use super::tabs::Tab;
use super::{state, Here};
use crate::terminal::limit_stop::transcript_countdown_armed;
use crate::terminal::session::PtyWriteCaller;

/// How many sessions one pass tells at most. Each of them then starts a turn, and
/// the product may start four of those a minute on one computer. There are two
/// passes in a minute.
pub(super) const PER_PASS: usize = 2;

/// Look at the tab once more, and type the sentence when it still may be typed.
/// Between the pass and this moment somebody may have come to the tab.
pub(super) async fn tell(here: &Here, tab: &Tab, row: SessionRow) {
    let id = tab.claude_session_id();
    let (kept, paused) = state::with(|s| {
        let kept = s.memory.sessions.get(id).cloned();
        (kept, s.memory.pause.as_ref().map(Pause::by))
    });
    let Some(kept) = kept.filter(|kept| kept.to_say.is_some()) else {
        return;
    };
    let rows = HashMap::from([(id.to_string(), row)]);
    let Some(round) = Round::take(here, from_ref(tab), rows, true, paused).await else {
        return;
    };
    let Some(look) = round.look(tab, &kept, None).await else {
        return;
    };
    let Some(transcript) = look.transcript.filter(|_| may_be_told(&look.facts)) else {
        return;
    };
    let (tab, id, store) = (tab.clone(), id.to_string(), here.store.clone());
    let typed = spawn_blocking_tracked(move || {
        // It may have reported finished again since the pass began.
        let record = store.get_checked(&id).ok().flatten();
        if record.is_none_or(|record| record.finished_at.is_some()) {
            return Ok(());
        }
        // Claude Code goes on by itself when a usage limit ends: a sentence
        // typed before that is one prompt too many.
        if transcript_countdown_armed(&transcript, super::now())? {
            return Ok(());
        }
        // Said once, whatever comes of it.
        let Some(said) = state::with(|s| s.take_to_say(&id)) else {
            return Ok(());
        };
        state::save();
        info!(session = %id, tab = %tab.id, ?said, "closing: telling a session that its finish was taken back");
        let caller = PtyWriteCaller::FinishTakenBack;
        tab.session.submit_prompt(&said.sentence(), caller)?;
        state::with(|s| s.heard(&id));
        state::save();
        Ok(())
    });
    match typed.await.map_err(|e| e.to_string()).and_then(|t| t) {
        Ok(()) => {}
        Err(why) => warn!(%why, "closing: a session was not told that its finish was taken back"),
    }
}
