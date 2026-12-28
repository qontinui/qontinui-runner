//! Did a close end something after all (D8)?
//!
//! One hour and twenty hours after every close the closer made it looks at the
//! session once more: at its transcript as it was at the close, at its
//! worktrees, and at what coord says about its questions. A close that ended
//! something pauses closing on this computer, because the next one could do the
//! same. A look that could not read all of this was not made: nothing is said
//! about it, and it comes again.

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use session_lifecycle::closing::audit::{left_open, Found, Look};
use session_lifecycle::closing::{tell, Ms, Read};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tracing::{info, warn};

use super::coord::{self, SessionRow};
use super::events::{self, Message};
use super::memory::{Closed, Memory};
use super::trees::{self, Own};
use super::{activity, as_it_was, state, Here};
use crate::agent_worktree::custody::TranscriptCopy;

/// How many closes one round looks at.
const A_ROUND: usize = 4;
/// How long one transcript may take.
const LIMIT: Duration = Duration::from_secs(60);

/// Look again at the sessions that were closed an hour or twenty hours ago.
/// Beside the pass, because git can take minutes, and one round at a time.
pub(super) fn look_again(here: &Here) {
    static ROUND: Mutex<()> = Mutex::const_new(());
    let Ok(round) = ROUND.try_lock() else {
        return;
    };
    let now = super::now();
    let old = state::with(|s| s.memory.forget_old_closes(now));
    for close in old {
        let why = close.not_looked.as_deref().unwrap_or("nobody tried");
        warn!(session = %close.claude_session_id, %why, "closing: nobody will find out whether this close ended something");
    }
    let due = state::with(|s| s.memory.looks_due(now, A_ROUND));
    if due.is_empty() {
        return;
    }
    let here = here.clone();
    tokio::spawn(async move {
        let _until_its_end = round;
        look_at_all(&here, due).await;
    });
}

async fn look_at_all(here: &Here, due: Vec<(Closed, Look)>) {
    let ids = due.iter().map(|(close, _)| close.claude_session_id.clone());
    let ids: HashSet<String> = ids.collect();
    let homes = due.iter().map(|(close, _)| {
        let tenant = close.coord.and_then(|about| about.tenant_id);
        (close.claude_session_id.clone(), tenant)
    });
    let homes: Vec<_> = homes.collect();
    let asked = spawn_blocking_tracked(move || {
        let asked = homes.into_iter();
        let asked = asked.map(|(id, tenant)| (id, coord::scope_of(tenant)));
        asked.collect::<Vec<_>>()
    });
    let (transcripts, asked) = tokio::join!(activity::look_up(ids, false), asked);
    let asked = match asked {
        Ok(asked) => asked,
        Err(e) => {
            warn!(error = %e, "closing: no closed session was looked at");
            return;
        }
    };
    let rows = coord::rows(&asked).await;
    let scopes = asked.into_iter().map(|(_, scope)| scope);
    for ((close, look), scope) in due.into_iter().zip(scopes) {
        let id = close.claude_session_id.as_str();
        let found = match transcripts.of(id) {
            Ok(copies) => {
                // Found again: at the close some may not have been readable.
                let known = close.was.trees.clone();
                let trees = trees::look_after_close(id, scope, known, super::now());
                look_at(&close, copies, rows.get(id), trees).await
            }
            Err(why) => Err(why),
        };
        let found = match found {
            Ok(found) => found,
            Err(why) => {
                info!(session = %id, look = look.word(), %why, "closing: a closed session could not be looked at yet");
                state::with(|s| s.memory.not_looked(&close, why));
                continue;
            }
        };
        let now = super::now();
        let event = state::with(|s| {
            let message = keep(&mut s.memory, &close, look, &found, now);
            let event = message.event.clone();
            s.say([message]);
            event
        });
        if event.false_close {
            warn!(session = %id, reasons = ?event.reasons, "closing: this close ended something, so closing is paused on this computer until the cause is recorded");
        }
        events::deliver(here).await;
    }
}

/// What the session had open when it was closed. An error says what could not be
/// read.
///
/// `trees`: looks at its worktrees. Only asked when the rest could be read,
/// because it can take minutes.
async fn look_at(
    close: &Closed,
    copies: Vec<TranscriptCopy>,
    row: Option<&SessionRow>,
    trees: impl Future<Output = Own>,
) -> Result<Found, String> {
    let Some(Read::Known(question_asked)) = row.map(coord::question_asked) else {
        return Err("coord did not say whether a question of it is open".into());
    };
    let (closed_at, started) = (close.at, close.was.process_started);
    let then = spawn_blocking_tracked(move || as_it_was::read(copies, started, closed_at));
    let Ok(then) = timeout(LIMIT, then).await else {
        return Err("its transcript took too long to read".into());
    };
    let then = then.map_err(|e| e.to_string())??;
    let only_here_since = only_here_since(closed_at, &trees.await)?;
    // The rule went by the record. The transcript decides only where that could
    // not be read, here as there.
    let by_transcript = !close.was.nothing_ran;
    Ok(Found {
        closed_at,
        turn_open: by_transcript && then.turn_open,
        background_open: by_transcript && then.background_open,
        schedule: then.schedule,
        question_asked,
        only_here_since,
    })
}

/// Since when there is work only in its worktrees. One tree with such work from
/// before the close is an answer, also when another cannot be read.
fn only_here_since(closed_at: Ms, own: &Own) -> Result<Option<Ms>, String> {
    let oldest = own.only_here.iter().map(|tree| tree.since).min();
    let answers = oldest.is_some_and(|since| since <= closed_at);
    match own.unread.first() {
        Some(why) if !answers => Err(why.clone()),
        _ => Ok(oldest),
    }
}

/// Remember what a look found. Answers what coord is to hear.
fn keep(memory: &mut Memory, close: &Closed, look: Look, found: &Found, now: Ms) -> Message {
    let news = memory.looked(close, look, left_open(found), now);
    Message {
        about: close.coord,
        event: tell::looked(look, news),
        inputs: format!("{found:?}"),
        at: now,
    }
}

#[cfg(test)]
#[path = "audit_tests.rs"]
mod tests;
