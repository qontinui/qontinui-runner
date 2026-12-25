//! What a session had open at a moment that has passed, from its transcripts.
//!
//! The session may have been opened again since, and then they went on: Claude
//! Code writes down which commands died with the closed one, and somebody asks
//! for more. So everything is read up to that moment only. An agent's record
//! tells no more than whether it has finished by now, which can be written long
//! after its last word; its own transcript says whether it was at work.

use std::path::Path;
use std::time::UNIX_EPOCH;

use session_lifecycle::closing::schedule::{self, Ahead};
use session_lifecycle::closing::Ms;

use super::ledger::{self, Ledger};
use crate::agent_worktree::custody::TranscriptCopy;
use crate::mcp::continuation_verdict::background::{background_subagents, Subagent};
use crate::session::transcript_facts::{facts_before, newest_copy, TranscriptFacts};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Then {
    /// Its last turn had not ended.
    pub turn_open: bool,
    /// Something it had started was still running.
    pub background_open: bool,
    pub schedule: Ahead,
}

/// The session of `copies` as it was at `at`. `process_started`: when the
/// `claude` that was there then had begun; what an earlier one started had died
/// with it. Reads the disk: not on the async executor.
pub(super) fn read(
    copies: Vec<TranscriptCopy>,
    process_started: Option<Ms>,
    at: Ms,
) -> Result<Then, String> {
    let copy = newest_copy(copies)?.ok_or("its transcript was not found")?;
    let (facts, ledger) = up_to(&copy.path, at)?;
    let facts = facts.ok_or("its transcript begins later")?;
    Ok(Then {
        turn_open: !facts.turn_ended,
        background_open: !ledger.running(process_started, at).is_empty()
            || an_agent_worked(&copy.path, process_started, at)?,
        schedule: schedule::ahead(ledger.seen(), process_started),
    })
}

/// One transcript as it was at `at`. No facts: it did not exist yet.
fn up_to(path: &Path, at: Ms) -> Result<(Option<TranscriptFacts>, Ledger), String> {
    let (length, ledger) = ledger::read_until(path, at)?;
    if length == 0 {
        return Ok((None, ledger));
    }
    let facts = facts_before(path, length);
    let facts = facts.ok_or_else(|| format!("{} could not be read", path.display()))?;
    Ok((Some(facts), ledger))
}

/// Was an agent at work that the session had started in the background? One that
/// was counts, also when another one cannot be read.
fn an_agent_worked(transcript: &Path, process_started: Option<Ms>, at: Ms) -> Result<bool, String> {
    let mut unread = Vec::new();
    for agent in background_subagents(transcript, &mut unread) {
        match worked(&agent, process_started, at) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(why) => unread.push(why),
        }
    }
    match unread.first() {
        None => Ok(false),
        Some(why) => Err(format!("an agent of it: {why}")),
    }
}

fn worked(agent: &Subagent, process_started: Option<Ms>, at: Ms) -> Result<bool, String> {
    let written = agent.written.duration_since(UNIX_EPOCH);
    let written = written.map_or(0, |since| since.as_millis());
    if agent.finished && Ms::try_from(written).is_ok_and(|written| written <= at) {
        return Ok(false);
    }
    let Some(facts) = up_to(&agent.transcript, at)?.0 else {
        return Ok(false);
    };
    let last = facts.last_turn_open_ms.max(facts.last_asst_ms);
    let died_before = process_started
        .zip(last)
        .is_some_and(|(start, last)| last < start);
    Ok(!facts.turn_ended && !died_before)
}

#[cfg(test)]
#[path = "as_it_was_tests.rs"]
pub(super) mod tests;
