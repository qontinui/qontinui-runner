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
//! | not asked: the stop is older than this runner process | as the row above |
//!
//! That last row is a gap to close before coord can answer `true`. Parks and
//! answers live in memory, so a stop parked for its crew lease is read afresh
//! after a runner restart and may migrate. The crew identity on the durable
//! record ([`RECORD_CARRIES_CREW_IDENTITY`]) is what closes it.
//!
//! Two lanes post: a PTY pane from `terminal::limit_hint::run_hint`
//! ([`report_pane_stop`]), and a stream-json session from
//! `session::failure_recovery` before a restart that rotates the account
//! ([`before_rotating_restart`]).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde::Serialize;
use tracing::{debug, info, warn};

use crate::session::session_lifecycle_store::TerminalSessionRecord;
use crate::terminal::limit_stop::LimitStop;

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
    let bare = !label.is_empty() && !matches!(label.as_str(), "." | "..");
    (bare && !label.contains(['/', '\\', ':'])).then_some(label)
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
    if !std::fs::read_to_string(transcript)
        .ok()?
        .contains(entry_uuid)
    {
        return None;
    }
    model_family(&crate::terminal::account_migration::transcript_last_model(
        transcript,
    )?)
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
        let transcript = crate::terminal::transcript::session_transcript_path(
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

/// When this runner process started, epoch ms; `None` when never anchored.
fn process_started_at_ms() -> Option<i64> {
    let uptime = i64::try_from(crate::util::egress_context::process_uptime_ms()?).ok()?;
    Some(chrono::Utc::now().timestamp_millis() - uptime)
}

/// The stop is older than this runner process. Which account it was hit on is
/// then unknown: a migration since is remembered only by the process that made
/// it, and posting the old account's reset against the current account would
/// have coord hold a healthy one. So coord may never hear of a stop whose post
/// failed, or that a pane hit while no runner was watching.
fn predates_process(stop: &LimitStop, process_started_at_ms: Option<i64>) -> bool {
    matches!(
        (stop.stopped_at_ms, process_started_at_ms),
        (Some(stopped), Some(started)) if stopped < started
    )
}

/// Post a pane's stop, once, and say whether its crew lease decides it.
pub(crate) async fn report_pane_stop(
    record: &TerminalSessionRecord,
    config_dir: &str,
    stop: &LimitStop,
) -> CrewLease {
    if predates_process(stop, process_started_at_ms()) {
        debug!(
            session = record.claude_session_id,
            "limit stop predates this runner process: no limit event"
        );
        return PostOutcome::Failed("the stop predates this process".to_string())
            .lease(RECORD_CARRIES_CREW_IDENTITY);
    }
    let cell = {
        let mut answered = ANSWERED.lock().unwrap_or_else(|e| e.into_inner());
        answered
            .entry((record.claude_session_id.clone(), stop.entry_uuid.clone()))
            .or_default()
            .clone()
    };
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
                PostOutcome::Answered(lease) => Ok(lease),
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
    let Some(event) = event_for(
        &subject.pane_session_id,
        &subject.config_dir,
        // The failure this lane acts on keeps neither the limit's type nor the
        // model it was hit on.
        None,
        None,
        reset_at.map(str::to_string),
        None,
    ) else {
        return Ok(());
    };
    let outcome = std::thread::scope(|scope| {
        scope
            .spawn(|| tauri::async_runtime::block_on(post(&base, &event)))
            .join()
    })
    .unwrap_or_else(|_| PostOutcome::Failed("the post panicked".to_string()));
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
