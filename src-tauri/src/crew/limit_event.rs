//! The usage-limit event: a session that stopped at a provider limit, posted to
//! coord BEFORE the runner decides what to do about it.
//!
//! Coord holds the account for placement until the reset, and answers whether
//! the session held a crew task lease. A session that did is never migrated to
//! another account: coord has released its lease and re-opens the task
//! elsewhere, so a migrated copy would do the same work twice.
//!
//! | What came back | The runner |
//! |---|---|
//! | `holds_crew_lease: true`, `"unknown"`, or a 2xx with no readable answer | never migrates |
//! | `holds_crew_lease: false` | as without the event |
//! | 404 (a coord predating the door holds no leases) | as without the event |
//! | any other 4xx, a transport failure or 5xx | never migrates when the session's durable record carries crew identity, else as without the event |
//! | not asked: the stop was hit on another account ([`carried_here`]) | coord's latest answer for the session decides ([`known_lease`]) |
//! | not asked: which session the pane runs is not proven | as without the event, which moves no such pane |
//!
//! Answers live in memory. A stop that is still there after a runner restart is
//! asked about again, so coord may hear of it once per runner process; it is
//! the same stop, with the same times.
//!
//! The hint path reads a stop, and so posts it, only while auto-migrate or
//! auto-continue is on: with both off the runner does not look at limits.
//!
//! Two lanes post: a PTY pane from `terminal::limit_hint::run_hint`
//! ([`report_pane_stop`]), and a stream-json session from
//! `session::failure_recovery` before a restart that rotates the account
//! ([`before_rotating_restart`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde::Serialize;
use tracing::{debug, info, warn};

use crate::session::session_lifecycle_store::TerminalSessionRecord;
use crate::terminal::limit_stop::{transcript_limit_stop, LimitStop, LimitStopRead};
use crate::terminal::transcript::{
    same_dir, session_transcript_path, transcript_copies_in, transcript_search_dirs,
};

/// The post sits in front of the limit decision, so it is bounded short.
const POST_TIMEOUT: Duration = Duration::from_secs(5);

/// What this build does with a session whose crew lease a limit ended: it
/// yields the work and never migrates the session.
const CREW_LIMIT_ACTION: &str = "yield";

/// No field of the durable session record carries crew identity in this build,
/// so an unanswered event changes nothing for any session.
const RECORD_CARRIES_CREW_IDENTITY: bool = false;

/// Whether the session's crew lease decides its limit stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CrewLease {
    /// No lease: the runner decides as it would have without the event.
    NotHeld,
    /// A lease was held, or coord could not say: never migrate the session.
    Held,
}

/// The body of `POST /coord/accounts/limit-events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LimitEvent {
    /// The harness session id of the pane or child that stopped.
    pub(crate) pane_session_id: String,
    /// The account's label, as this device's usage report spells it.
    pub(crate) account_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) account_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rate_limit_type: Option<String>,
    /// `fable`, `opus`, `sonnet` or `haiku`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model_family: Option<&'static str>,
    /// RFC 3339; `null` when the stop recorded no reset.
    pub(crate) reset_at: Option<String>,
    /// RFC 3339.
    pub(crate) classified_at: String,
    pub(crate) crew_limit_action: &'static str,
}

/// How one post ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PostOutcome {
    /// Coord recorded the event and answered.
    Answered(CrewLease),
    /// 404: this coord has no such door.
    NoDoor,
    /// Any other status below 500: the event was not recorded.
    Refused(u16),
    /// A transport failure or a 5xx: whether it was recorded is unknown.
    Failed(String),
}

impl PostOutcome {
    /// The module table. `crew_identity`: the session's durable record says it
    /// belongs to a crew.
    fn lease(&self, crew_identity: bool) -> CrewLease {
        match self {
            Self::Answered(lease) => *lease,
            Self::NoDoor => CrewLease::NotHeld,
            Self::Refused(_) | Self::Failed(_) if crew_identity => CrewLease::Held,
            Self::Refused(_) | Self::Failed(_) => CrewLease::NotHeld,
        }
    }
}

/// `holds_crew_lease` of a 2xx body. Only an explicit `false` reads as no
/// lease.
fn lease_from_body(body: &[u8]) -> CrewLease {
    let answer = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("holds_crew_lease").cloned());
    match answer {
        Some(serde_json::Value::Bool(false)) => CrewLease::NotHeld,
        _ => CrewLease::Held,
    }
}

/// Post one event to the coord at `base`.
async fn post(base: &str, event: &LimitEvent) -> PostOutcome {
    let url = format!("{}/coord/accounts/limit-events", base.trim_end_matches('/'));
    let client = match reqwest::Client::builder().timeout(POST_TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => return PostOutcome::Failed(e.to_string()),
    };
    // coord-tenant-scope(device): coord admits the event only for an account this device itself reports, and reads it by that account's key; the device's usage report presents the same slot.
    let req = qontinui_runner_lib::auth::attach_device_auth(client.post(&url));
    let outcome = match req.json(event).send().await {
        Err(e) => PostOutcome::Failed(e.to_string()),
        Ok(resp) => match resp.status().as_u16() {
            200..=299 => match resp.bytes().await {
                Ok(body) => PostOutcome::Answered(lease_from_body(&body)),
                Err(e) => {
                    warn!(error = %e, "limit event accepted, but its answer could not be read");
                    PostOutcome::Answered(CrewLease::Held)
                }
            },
            404 => PostOutcome::NoDoor,
            status @ 500..=599 => PostOutcome::Failed(format!("HTTP {status}")),
            status => PostOutcome::Refused(status),
        },
    };
    let (session, account) = (&event.pane_session_id, &event.account_label);
    match &outcome {
        PostOutcome::Answered(lease) => {
            info!(session, account, ?lease, "limit event recorded by coord")
        }
        PostOutcome::NoDoor => debug!(session, "limit event: this coord predates the door (404)"),
        PostOutcome::Refused(status) => {
            warn!(session, account, status, "limit event refused by coord")
        }
        PostOutcome::Failed(why) => warn!(session, account, why, "limit event not delivered"),
    }
    outcome
}

/// The label coord knows the account by: a bare name, never a path.
fn wire_label(config_dir: &str) -> Option<String> {
    let label = crate::commands::ai_settings::account_label(config_dir);
    crate::commands::ai_settings::usage_twin_report::wire_label(&label).map(str::to_string)
}

fn rfc3339(ms: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(ms).map(|t| t.to_rfc3339())
}

/// The family a model id names.
fn model_family(model: &str) -> Option<&'static str> {
    ["fable", "opus", "sonnet", "haiku"]
        .into_iter()
        .find(|family| model.contains(family))
}

/// The family of the request that stopped, read from the session's own
/// transcript. `None` when the stop is not in that file: a background
/// subagent's stop, whose model the session's turns do not say.
fn stopped_model_family(transcript: &Path, entry_uuid: &str) -> Option<&'static str> {
    if !file_names(transcript, entry_uuid).ok()? {
        return None;
    }
    model_family(&crate::terminal::resume_facts::resume_facts(transcript).model?)
}

/// Whether any line of the file at `path` names `entry_uuid`. Read a line at a
/// time, since a transcript can run to tens of megabytes; a line that is not
/// UTF-8 fails nothing, as in the stop's own parser.
fn file_names(path: &Path, entry_uuid: &str) -> std::io::Result<bool> {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        if String::from_utf8_lossy(&line).contains(entry_uuid) {
            return Ok(true);
        }
        line.clear();
    }
    Ok(false)
}

/// Whether the session copy at `transcript` has the stop: in its own file, or
/// in one of its background subagents' files beside it, where a subagent's stop
/// is recorded.
fn copy_has_stop(transcript: &Path, entry_uuid: &str) -> std::io::Result<bool> {
    if file_names(transcript, entry_uuid)? {
        return Ok(true);
    }
    let subagents = match std::fs::read_dir(transcript.with_extension("").join("subagents")) {
        Ok(entries) => entries,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false)
        }
        Err(e) => return Err(e),
    };
    for entry in subagents {
        let path = entry?.path();
        if path.extension().is_some_and(|x| x == "jsonl") && file_names(&path, entry_uuid)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An event for the session `pane_session_id` under `config_dir`. `None` when
/// the account has no name coord could know. Blocking: it reads the account's
/// identity.
fn event_for(
    pane_session_id: &str,
    config_dir: &str,
    rate_limit_type: Option<String>,
    model_family: Option<&'static str>,
    reset_at: Option<String>,
    classified_at: Option<String>,
) -> Option<LimitEvent> {
    let Some(account_label) = wire_label(config_dir) else {
        warn!(
            session = pane_session_id,
            "limit event not posted: the session's account has no bare-name label"
        );
        return None;
    };
    Some(LimitEvent {
        pane_session_id: pane_session_id.to_string(),
        account_label,
        account_hash: crate::commands::ai_settings::account_hash_for(
            config_dir,
            dirs::home_dir().as_deref(),
        ),
        rate_limit_type,
        model_family,
        reset_at,
        classified_at: classified_at.unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
        crew_limit_action: CREW_LIMIT_ACTION,
    })
}

/// The event for a pane's stop. Blocking.
fn pane_event(
    record: &TerminalSessionRecord,
    config_dir: &str,
    stop: &LimitStop,
) -> Option<LimitEvent> {
    let family = record.working_dir.as_deref().and_then(|working_dir| {
        let transcript = session_transcript_path(
            Path::new(config_dir),
            working_dir,
            &record.claude_session_id,
        );
        stopped_model_family(&transcript, &stop.entry_uuid)
    });
    event_for(
        &record.claude_session_id,
        config_dir,
        stop.rate_limit_type.clone(),
        family,
        stop.resets_at_ms.and_then(rfc3339),
        // The stop's own time: a stop read late is not a fresh one.
        stop.stopped_at_ms.and_then(rfc3339),
    )
}

/// The stops coord has answered for, by (session, entry uuid). A parked stop
/// comes back to the hint path; it is one stop, so it is one event, and the
/// answer it got the first time keeps deciding.
///
/// Only an answer is kept. A post that did not reach coord is tried again when
/// the stop comes back.
type AnsweredCell = Arc<tokio::sync::OnceCell<CrewLease>>;
static ANSWERED: LazyLock<Mutex<HashMap<(String, String), AnsweredCell>>> =
    LazyLock::new(Default::default);

/// Coord's latest answer for each session, whichever stop it was about.
static LATEST_ANSWER: LazyLock<Mutex<HashMap<String, CrewLease>>> = LazyLock::new(Default::default);

/// When this runner process started, epoch ms; `None` when never anchored.
fn process_started_at_ms() -> Option<i64> {
    let uptime = i64::try_from(crate::util::egress_context::process_uptime_ms()?).ok()?;
    Some(chrono::Utc::now().timestamp_millis() - uptime)
}

/// The stop is older than this runner process, so a migration since is not
/// remembered: only the process that made one keeps its time.
fn predates_process(stop: &LimitStop, process_started_at_ms: Option<i64>) -> bool {
    matches!(
        (stop.stopped_at_ms, process_started_at_ms),
        (Some(stopped), Some(started)) if stopped < started
    )
}

/// Whether a stop this process has no memory of may have been hit on another
/// account. Posting it against the account the session runs on now would have
/// coord hold a healthy one.
///
/// Moving a session copies its transcript and leaves the source file behind
/// (`terminal::session_carry`), so the files say it. A session no other account
/// in `search_dirs` holds was never moved. One that was moved hit the stop here
/// only when this account's copy has the stop and no other copy does; a copy
/// that cannot be read settles nothing. Blocking.
fn carried_here(
    session_id: &str,
    config_dir: &str,
    entry_uuid: &str,
    search_dirs: &[PathBuf],
) -> bool {
    let own = Path::new(config_dir);
    let elsewhere: Vec<PathBuf> = search_dirs
        .iter()
        .filter(|dir| !same_dir(dir, own))
        .flat_map(|dir| transcript_copies_in(dir, session_id))
        .collect();
    if elsewhere.is_empty() {
        return false;
    }
    let here = transcript_copies_in(own, session_id)
        .iter()
        .any(|copy| matches!(copy_has_stop(copy, entry_uuid), Ok(true)));
    !here
        || elsewhere
            .iter()
            .any(|copy| !matches!(copy_has_stop(copy, entry_uuid), Ok(false)))
}

/// Coord's latest answer for a session, for a hint that has no stop of its own
/// to ask about. [`CrewLease::NotHeld`] when coord was never asked.
pub(crate) fn known_lease(session_id: &str) -> CrewLease {
    LATEST_ANSWER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .copied()
        .unwrap_or(CrewLease::NotHeld)
}

/// Keep coord's answer for a session, for [`known_lease`].
fn remember_answer(session_id: &str, lease: CrewLease) {
    LATEST_ANSWER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.to_string(), lease);
}

/// Post a pane's stop, once, and say whether its crew lease decides it.
pub(crate) async fn report_pane_stop(
    record: &TerminalSessionRecord,
    config_dir: &str,
    stop: &LimitStop,
) -> CrewLease {
    let unremembered = predates_process(stop, process_started_at_ms());
    report_stop(
        record,
        config_dir,
        stop,
        unremembered,
        transcript_search_dirs,
    )
    .await
}

/// [`report_pane_stop`]; `unremembered` says a migration since the stop would
/// not be known, and `search_dirs` lists the accounts to look in then.
async fn report_stop(
    record: &TerminalSessionRecord,
    config_dir: &str,
    stop: &LimitStop,
    unremembered: bool,
    search_dirs: impl FnOnce(Option<&str>) -> Vec<PathBuf> + Send + 'static,
) -> CrewLease {
    let session = &record.claude_session_id;
    let cell = {
        let mut answered = ANSWERED.lock().unwrap_or_else(|e| e.into_inner());
        answered
            .entry((session.clone(), stop.entry_uuid.clone()))
            .or_default()
            .clone()
    };
    // A stop coord has answered for keeps that answer: the files are not read
    // again, so one that cannot be read later changes nothing.
    if unremembered && cell.get().is_none() {
        let (id, dir, entry) = (
            session.clone(),
            config_dir.to_string(),
            stop.entry_uuid.clone(),
        );
        let carried = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
            carried_here(&id, &dir, &entry, &search_dirs(Some(&dir)))
        })
        .await
        .unwrap_or(true);
        if carried {
            debug!(
                session,
                "limit stop may have been hit on another account: no limit event"
            );
            return known_lease(session);
        }
    }
    let posted = cell
        .get_or_try_init(|| async {
            let (record, config_dir, stop) = (record.clone(), config_dir.to_string(), stop.clone());
            let ready = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
                let base = qontinui_runner_lib::profiles::connected_coord_base()?;
                Some((base, pane_event(&record, &config_dir, &stop)?))
            })
            .await
            .unwrap_or_else(|e| {
                warn!(error = %e, "limit event not posted: its facts could not be read");
                None
            });
            // No coord, or nothing to say to it: nobody holds a lease.
            let Some((base, event)) = ready else {
                return Err(CrewLease::NotHeld);
            };
            match post(&base, &event).await {
                PostOutcome::Answered(lease) => {
                    remember_answer(session, lease);
                    Ok(lease)
                }
                unanswered => Err(unanswered.lease(RECORD_CARRIES_CREW_IDENTITY)),
            }
        })
        .await;
    match posted {
        Ok(lease) => *lease,
        Err(lease) => lease,
    }
}

/// A stream-json session about to be restarted on another account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneSubject {
    /// The harness session id the dead child ran under.
    pub(crate) pane_session_id: String,
    /// The config dir it ran under.
    pub(crate) config_dir: String,
    /// The directory it ran in, which names its transcript.
    pub(crate) working_dir: String,
}

/// How old a transcript's stop may be and still be the failure a restart is
/// about.
const LANE_STOP_MAX_AGE_MS: i64 = 15 * 60 * 1000;

/// The stop a structured session just failed on, from its transcript. The
/// failure itself keeps neither the limit's type nor the model it was hit on,
/// and without them coord would hold the account for every model. Blocking.
fn lane_stop(transcript: &Path, now_ms: i64) -> Option<LimitStop> {
    match transcript_limit_stop(transcript) {
        LimitStopRead::Stopped(stop) => stop
            .stopped_at_ms
            .is_some_and(|at| now_ms - at <= LANE_STOP_MAX_AGE_MS)
            .then_some(stop),
        LimitStopRead::NotStopped | LimitStopRead::Unreadable(_) => None,
    }
}

/// Post a structured session's limit before the restart that would move it to
/// another account. `Err(why)` refuses that restart: the session held a crew
/// lease.
///
/// Blocking, for the session's own waiter thread. The request runs on a thread
/// of its own, so a caller that is itself on an async worker is safe too.
pub(crate) fn before_rotating_restart(
    subject: Option<LaneSubject>,
    reset_at: Option<&str>,
) -> Result<(), String> {
    let Some(subject) = subject else {
        debug!("rotating restart of a session that names no account: no limit event");
        return Ok(());
    };
    let Some(base) = qontinui_runner_lib::profiles::connected_coord_base() else {
        return Ok(());
    };
    let transcript = session_transcript_path(
        Path::new(&subject.config_dir),
        &subject.working_dir,
        &subject.pane_session_id,
    );
    let stop = lane_stop(&transcript, chrono::Utc::now().timestamp_millis());
    let Some(event) = event_for(
        &subject.pane_session_id,
        &subject.config_dir,
        stop.as_ref().and_then(|s| s.rate_limit_type.clone()),
        stop.as_ref()
            .and_then(|s| stopped_model_family(&transcript, &s.entry_uuid)),
        reset_at
            .map(str::to_string)
            .or_else(|| stop.as_ref().and_then(|s| s.resets_at_ms.and_then(rfc3339))),
        stop.as_ref()
            .and_then(|s| s.stopped_at_ms.and_then(rfc3339)),
    ) else {
        return Ok(());
    };
    let outcome = std::thread::scope(|scope| {
        scope
            .spawn(|| tauri::async_runtime::block_on(post(&base, &event)))
            .join()
    })
    .unwrap_or_else(|_| PostOutcome::Failed("the post panicked".to_string()));
    if let PostOutcome::Answered(lease) = &outcome {
        remember_answer(&subject.pane_session_id, *lease);
    }
    match outcome.lease(RECORD_CARRIES_CREW_IDENTITY) {
        CrewLease::NotHeld => Ok(()),
        CrewLease::Held => Err(
            "a usage limit ended its crew task, so it is not moved to another account".to_string(),
        ),
    }
}

#[cfg(test)]
#[path = "limit_event_tests.rs"]
mod tests;
