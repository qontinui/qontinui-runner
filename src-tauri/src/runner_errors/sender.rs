//! Reads what coord knows about the runner's errors, and sends the reports.
//!
//! Only a computer that belongs to the organisation that owns the runner's
//! source does either; everybody else keeps a list on their own computer.
//! Reports do not go through the runner's outbox: on a computer with several
//! organisations it deletes what it cannot attribute.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use qontinui_runner_lib::worker_supervisor;
use qontinui_types::runner_error_triage::{
    NotStarting, OutcomeKind, Session, Status, REPORT_FIELD, RUNNER_REPO,
};
use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;

use super::capture::{self, Recorder};
use super::fixes::{Mark, MARKS};
use super::ledger::{Build, Ledger};
use super::report;
use super::standing::{Known, Standing, Why};
use crate::auth::{device_holds_usable_binding, TenantScope};
use crate::coord_findings::{self, Answer};
use crate::egress::{self, EgressVerdict, Flow, LevelSource};
use qontinui_runner_lib::repo_tenant::{cwd_tenant_for_slug, CwdTenant};

const LOOK_EVERY: Duration = Duration::from_secs(30);
/// Also the pause after a read or a report that failed.
const READ_EVERY: Duration = Duration::from_secs(600);
/// A repository changes hands rarely.
const OWNER_HOLDS_FOR: Duration = Duration::from_secs(3600);
const TIMEOUT: Duration = Duration::from_secs(20);

/// Why this runner sends no reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Hold {
    /// Not looked at since the runner started.
    NotYetChecked,
    /// Another runner of this computer is the one that sends.
    NotPrimary,
    /// Who owns the runner's source could not be read.
    OwnerUnknown,
    /// This computer does not belong to the organisation that does.
    NotOurs,
    /// It does, and is not signed in to it.
    SignedOut,
    TelemetryUnread,
    /// Off for this computer.
    TelemetryOff,
    /// Off in the organisation that would receive the reports.
    TelemetryOffThere,
    /// What coord knows could not be read.
    StatusUnread,
    /// The last report did not reach coord.
    NotDelivered,
    /// This process does not keep the list, see
    /// [`Trouble`](super::capture::Trouble).
    NoList,
}

/// For the page and `/health`.
#[derive(Debug, Clone, Serialize)]
pub struct Sending {
    pub hold: Option<Hold>,
    /// What went wrong, in the words of what failed.
    pub detail: Option<String>,
    /// A build from uncommitted source reports nothing it logs itself.
    pub clean_build: bool,
    pub checked_at: Option<DateTime<Utc>>,
}

static SENDING: Mutex<Option<Sending>> = Mutex::new(None);

pub fn sending() -> Sending {
    let last = SENDING.lock().unwrap_or_else(PoisonError::into_inner);
    last.clone().unwrap_or_else(|| Sending {
        hold: Some(Hold::NotYetChecked),
        detail: None,
        clean_build: Build::running().clean,
        checked_at: None,
    })
}

fn say(result: Result<(), No>) {
    let no = result.err();
    let sending = Sending {
        hold: no.as_ref().map(|no| no.hold),
        detail: no.and_then(|no| no.detail),
        clean_build: Build::running().clean,
        checked_at: Some(Utc::now()),
    };
    *SENDING.lock().unwrap_or_else(PoisonError::into_inner) = Some(sending);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct No {
    pub hold: Hold,
    pub detail: Option<String>,
}

impl No {
    fn because(hold: Hold, detail: String) -> Self {
        let detail = Some(detail);
        Self { hold, detail }
    }
}

impl From<Hold> for No {
    fn from(hold: Hold) -> Self {
        Self { hold, detail: None }
    }
}

// ------------------------------------------------------------- who may

/// May this computer ask coord about the runner's errors? Then with this
/// credential.
fn may_read(
    owner: &CwdTenant,
    signed_in_to: &dyn Fn(&Uuid) -> bool,
) -> Result<(Uuid, TenantScope), No> {
    let owner = match owner {
        CwdTenant::Resolved { tenant_id, .. } => *tenant_id,
        CwdTenant::Unknown { reason, .. } => {
            return Err(No {
                hold: Hold::OwnerUnknown,
                detail: Some(reason.clone()),
            })
        }
        CwdTenant::Several { .. } => return Err(Hold::OwnerUnknown.into()),
        CwdTenant::NoRepo | CwdTenant::RepoUnregistered { .. } => return Err(Hold::NotOurs.into()),
    };
    let scope = TenantScope::for_bound_session(Some(owner), signed_in_to);
    if scope.declared_tenant() == Some(owner) {
        Ok((owner, scope))
    } else {
        Err(Hold::SignedOut.into())
    }
}

/// May it also send? `here` is the Telemetry switch of this computer, `there`
/// the one of the organisation that receives the reports.
fn may_send(primary: bool, here: EgressVerdict, there: EgressVerdict) -> Result<(), Hold> {
    if !primary {
        return Err(Hold::NotPrimary);
    }
    for (verdict, off) in [(here, Hold::TelemetryOff), (there, Hold::TelemetryOffThere)] {
        if verdict.source == LevelSource::Unknown {
            return Err(Hold::TelemetryUnread);
        }
        if !verdict.allowed {
            return Err(off);
        }
    }
    Ok(())
}

/// The rule of this moment. Asked again right before every report.
fn may_send_now(owner: Uuid) -> Result<(), Hold> {
    may_send(
        crate::instance::owns_shared_root_state(),
        egress::permit(Flow::Telemetry),
        egress::permit_for(Flow::Telemetry, Some(owner)),
    )
}

// ------------------------------------------------------------- one errand

/// The way to coord, and the list. Tests bring their own.
#[derive(Clone)]
struct Errand {
    base: String,
    scope: TenantScope,
    recorder: &'static Mutex<Option<Recorder>>,
    build: Build,
    marks: &'static [Mark],
}

/// Why a report did not reach coord.
#[derive(Debug, PartialEq, Eq)]
enum Failed {
    /// Not the report's fault: the next ones would fail too.
    Unreachable(String),
    /// coord, or the contract, found something wrong with it.
    Refused(String),
}

impl Errand {
    /// Read the list, away from the async threads: the recorder holds it while
    /// it writes the file. `None`: this process does not keep it.
    async fn read_list<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Ledger) -> T + Send + 'static,
    ) -> Option<T> {
        let recorder = self.recorder;
        let work = move || {
            let recorder = recorder.lock().unwrap_or_else(PoisonError::into_inner);
            recorder.as_ref()?.own_list().map(f)
        };
        spawn_blocking_tracked(work).await.ok().flatten()
    }

    /// Change the list, in the same way.
    async fn with_list<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Ledger) -> T + Send + 'static,
    ) -> Option<T> {
        let recorder = self.recorder;
        let work = move || {
            let mut recorder = recorder.lock().unwrap_or_else(PoisonError::into_inner);
            recorder.as_mut()?.change(f)
        };
        spawn_blocking_tracked(work).await.ok().flatten()
    }

    /// Ask coord what it knows, and remember it.
    async fn read(&self) -> Result<Known, String> {
        let client = crate::coord_http::coord_client().ok_or("no HTTP client")?;
        let mut url = format!(
            "{}/coord/agent-runner-error-triage",
            self.base.trim_end_matches('/')
        );
        // Nobody can say what a build from uncommitted source contains.
        if self.build.clean {
            url = format!("{url}?build={}", self.build.commit);
        }
        // coord-tenant-scope(owned): the reports belong to the organisation that
        // owns the runner's source, and coord answers for the presented one.
        let response = crate::coord_http::coord_get_for(client, &url, self.scope)
            .timeout(TIMEOUT)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("coord answered {status}"));
        }
        let status: Status = response.json().await.map_err(|e| e.to_string())?;
        if status.repo != RUNNER_REPO {
            return Err(format!("coord answered for {}", status.repo));
        }
        let known = Known::new(status, Utc::now());
        let told = known.clone();
        let (build, marks) = (self.build.clone(), self.marks);
        let learn = move |list: &mut Ledger| {
            list.coord_said(told);
            list.note_fixes(&build, marks, Utc::now());
        };
        self.with_list(learn).await;
        Ok(known)
    }

    /// Report one error, and remember what came of it.
    async fn send(&self, sig: &str, why: Why) -> Result<Uuid, Failed> {
        let (ours, marks, reason) = (sig.to_owned(), self.marks, why.clone());
        let body = self
            .read_list(move |list| {
                let entry = list.get(&ours).ok_or("it is not in the list any more")?;
                let tally = entry.last_tally().ok_or("nothing of it may be sent")?;
                report::finding(list, entry, tally, &reason, marks)
            })
            .await;
        let answer = match body {
            None => {
                return Err(Failed::Unreachable(
                    "this process does not keep the list".into(),
                ))
            }
            Some(Err(fault)) => Err(Failed::Refused(fault)),
            Some(Ok(body)) => self.post(sig, &body).await,
        };
        let (ours, build, now) = (sig.to_owned(), self.build.id.clone(), Utc::now());
        match &answer {
            Ok(_) => {
                self.with_list(move |list| list.reported(&ours, &why, &build, now))
                    .await;
            }
            Err(Failed::Refused(reason)) => {
                let reason = reason.clone();
                self.with_list(move |list| list.refused(&ours, reason, &build, now))
                    .await;
            }
            Err(Failed::Unreachable(_)) => {
                self.with_list(move |list| list.undelivered(&ours)).await;
            }
        }
        answer
    }

    async fn post(&self, sig: &str, body: &Value) -> Result<Uuid, Failed> {
        let Some(client) = crate::coord_http::coord_client() else {
            return Err(Failed::Unreachable("no HTTP client".into()));
        };
        let url = coord_findings::url(&self.base);
        // coord-tenant-scope(owned): coord files a finding under the presented
        // organisation, which is the one that owns the runner's source.
        let request = crate::coord_http::coord_post_for(client, &url, self.scope)
            .timeout(TIMEOUT)
            .json(body);
        let unclear = |what: String| Err(Failed::Unreachable(what));
        match coord_findings::post(request).await {
            Answer::Confirmed(answer) => {
                let finding = &answer["finding"];
                // coord can answer with an earlier finding of the same words.
                let ours = finding["artifact_refs"][REPORT_FIELD]["sig"] == sig;
                let id = finding["finding_id"]
                    .as_str()
                    .and_then(|id| id.parse().ok());
                match id.filter(|_| ours) {
                    Some(id) => Ok(id),
                    None => unclear("coord answered with another finding".into()),
                }
            }
            Answer::Refused {
                status: 400 | 413 | 422,
                reason,
            } => Err(Failed::Refused(reason)),
            Answer::Refused { status, .. } => unclear(format!("coord answered {status}")),
            Answer::NotStored(reason) => unclear(reason.unwrap_or("it was not stored".into())),
            Answer::Unreadable(reason) | Answer::NotSent(reason) => unclear(reason),
        }
    }

    /// Send what is due, after a look at what coord knows now.
    async fn send_due(&self, may_send: &(dyn Fn() -> Result<(), Hold> + Sync)) -> Result<(), No> {
        let due = {
            let (build, marks) = (self.build.clone(), self.marks);
            move |list: &Ledger| {
                let now = Utc::now();
                let open = list.next_report_at(now).is_none();
                open.then(|| list.to_report(&build, marks, now)).flatten()
            }
        };
        // Before coord was ever asked, nobody can say what is due.
        let due_now = due.clone();
        let look = move |list: &Ledger| list.coord.is_none() || due_now(list).is_some();
        if !self.read_list(look).await.ok_or(Hold::NoList)? {
            return Ok(());
        }
        self.read().await.map_err(unread)?;
        while let Some((sig, why)) = self.read_list(due.clone()).await.flatten() {
            if may_send().is_err() {
                return Ok(());
            }
            match self.send(&sig, why).await {
                Ok(id) => tracing::info!("runner_errors: {sig} is reported as finding {id}"),
                Err(Failed::Refused(reason)) => {
                    tracing::warn!("runner_errors: the report of {sig} was refused: {reason}");
                }
                Err(Failed::Unreachable(reason)) => {
                    return Err(No::because(Hold::NotDelivered, reason));
                }
            }
        }
        Ok(())
    }
}

fn unread(detail: String) -> No {
    No::because(Hold::StatusUnread, detail)
}

// ------------------------------------------------------------- the worker

#[derive(Default)]
struct Sender {
    owner: Option<(Instant, CwdTenant)>,
    /// The last read, whatever came of it.
    read_at: Option<Instant>,
    /// What failed, and until when nothing is tried.
    pause: Option<(Instant, No)>,
}

/// One at a time: the worker and the button would send the same report twice.
static SENDER: tokio::sync::Mutex<Option<Sender>> = tokio::sync::Mutex::const_new(None);

impl Sender {
    async fn owner(&mut self) -> &CwdTenant {
        let holds = self.owner.as_ref().is_some_and(|(at, owner)| {
            let long = match owner {
                CwdTenant::Unknown { .. } => READ_EVERY,
                _ => OWNER_HOLDS_FOR,
            };
            at.elapsed() < long
        });
        if !holds {
            self.owner = None;
        }
        if self.owner.is_none() {
            let owner = cwd_tenant_for_slug(RUNNER_REPO).await;
            self.owner = Some((Instant::now(), owner));
        }
        match &self.owner {
            Some((_, owner)) => owner,
            None => &CwdTenant::NoRepo,
        }
    }

    async fn errand(&mut self) -> Result<(Uuid, Errand), No> {
        let owner = self.owner().await.clone();
        let read = move || may_read(&owner, &device_holds_usable_binding);
        // It reads the stored credentials.
        let (owner, scope) = match spawn_blocking_tracked(read).await {
            Ok(read) => read?,
            Err(_) => return Err(Hold::OwnerUnknown.into()),
        };
        let base = qontinui_runner_lib::profiles::connected_coord_base().ok_or(No {
            hold: Hold::StatusUnread,
            detail: Some("this runner is not connected to coord".into()),
        })?;
        let errand = Errand {
            base,
            scope,
            recorder: &super::RECORDER,
            build: Build::running(),
            marks: MARKS,
        };
        Ok((owner, errand))
    }

    async fn look(&mut self) -> Result<(), No> {
        let (owner, errand) = match self.errand().await {
            Ok(ready) => ready,
            Err(no) => {
                // With the next credential it may work at once.
                (self.pause, self.read_at) = (None, None);
                return Err(no);
            }
        };
        capture::reports_go_to(owner);
        let now = Instant::now();
        let may = may_send_now(owner);
        if let Some((_, no)) = self.pause.as_ref().filter(|(until, _)| now < *until) {
            return why_not(may, Err(no.clone()));
        }
        let mut result = Ok(());
        if self.read_at.is_none_or(|at| at.elapsed() >= READ_EVERY) {
            self.read_at = Some(now);
            result = errand.read().await.map(drop).map_err(unread);
        }
        if result.is_ok() && may.is_ok() {
            result = errand.send_due(&|| may_send_now(owner)).await;
        }
        // A list that is not kept here costs coord nothing to look at again.
        let failed = result.as_ref().err().filter(|no| no.hold != Hold::NoList);
        self.pause = failed.map(|no| (now + READ_EVERY, no.clone()));
        why_not(may, result)
    }
}

/// A rule that forbids sending says more than a failure that passes.
fn why_not(may: Result<(), Hold>, result: Result<(), No>) -> Result<(), No> {
    may?;
    result
}

pub fn spawn_sender() {
    worker_supervisor::spawn_supervised("runner_errors.sender", || async {
        let mut clock = tokio::time::interval(LOOK_EVERY);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            clock.tick().await;
            let mut sender = SENDER.lock().await;
            say(sender.get_or_insert_default().look().await);
        }
    });
}

// ------------------------------------------------------------- the button

/// Why the button did not send a report.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Declined {
    NotInTheList,
    /// This runner may not send, see [`Hold`].
    Held(Hold),
    /// A session has it on its list, or will.
    AlreadyOpen,
    /// The last answer says that somebody is on it, or that nothing is to be
    /// done.
    Answered,
    /// It was only seen by a build from uncommitted source, or while Telemetry
    /// was off.
    NothingToSend,
    LimitUntil(DateTime<Utc>),
    Refused(String),
    Failed(String),
}

#[derive(Debug, Serialize)]
pub struct Sent {
    pub finding_id: Uuid,
    /// Read after the report: when a session can start.
    pub session: Option<Session>,
    pub not_starting: Option<NotStarting>,
}

/// May a report that is not due be sent because somebody asks for it? When
/// nobody has answered it, and when the answer leaves it undone.
fn may_ask(list: &Ledger, sig: &str, errand: &Errand, now: DateTime<Utc>) -> Result<(), Declined> {
    let entry = list.get(sig).ok_or(Declined::NotInTheList)?;
    match entry.standing(list.coord.as_ref(), &errand.build, errand.marks, now) {
        Standing::Unknown => return Err(Declined::Held(Hold::StatusUnread)),
        Standing::Open => return Err(Declined::AlreadyOpen),
        Standing::Report(_) => {}
        Standing::FixedLater
        | Standing::QuietUntil(_)
        | Standing::Answered
        | Standing::Fixed(_) => {
            let undone = entry
                .answer
                .as_ref()
                .is_some_and(|answer| match answer.outcome {
                    Some(OutcomeKind::Unknown) => true,
                    Some(OutcomeKind::Dossier) => answer.under_way != Some(true),
                    _ => false,
                });
            if !undone {
                return Err(Declined::Answered);
            }
        }
    }
    if entry.about.is_some() || entry.last_tally().is_none() {
        return Err(Declined::NothingToSend);
    }
    match list.next_report_at(now) {
        Some(at) => Err(Declined::LimitUntil(at)),
        None => Ok(()),
    }
}

/// Report this error now.
pub async fn ask(sig: String) -> Result<Sent, Declined> {
    let mut sender = SENDER.lock().await;
    let held = |no: No| Declined::Held(no.hold);
    let (owner, errand) = sender
        .get_or_insert_default()
        .errand()
        .await
        .map_err(held)?;
    let may_send = move || may_send_now(owner);
    may_send().map_err(Declined::Held)?;
    ask_with(&errand, sig, &may_send).await
}

async fn ask_with(
    errand: &Errand,
    sig: String,
    may_send: &(dyn Fn() -> Result<(), Hold> + Sync),
) -> Result<Sent, Declined> {
    let unread = |_| Declined::Held(Hold::StatusUnread);
    errand.read().await.map_err(unread)?;
    let (this, asked) = (errand.clone(), sig.clone());
    let may = move |list: &Ledger| may_ask(list, &asked, &this, Utc::now());
    errand
        .read_list(may)
        .await
        .unwrap_or(Err(Declined::Held(Hold::NoList)))?;
    // A switch may have gone off while coord was read.
    may_send().map_err(Declined::Held)?;
    let finding_id = match errand.send(&sig, Why::Asked).await {
        Ok(id) => id,
        Err(Failed::Refused(reason)) => return Err(Declined::Refused(reason)),
        Err(Failed::Unreachable(reason)) => return Err(Declined::Failed(reason)),
    };
    let after = errand.read().await.ok().map(|known| known.status);
    let (session, not_starting) = after.map_or((None, None), |s| (s.session, s.not_starting));
    Ok(Sent {
        finding_id,
        session,
        not_starting,
    })
}

#[cfg(test)]
#[path = "sender_tests.rs"]
mod tests;
