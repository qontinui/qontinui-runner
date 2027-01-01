use std::sync::Arc;

use axum::extract::{RawQuery, State as Shared};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::runner_errors::capture::Inbox;
use crate::runner_errors::kind::{About, Kind, Os};
use crate::runner_errors::ledger::{Sendable, Sighting, Source, State};

const COMMIT: &str = "4101fb1305ccdde235e90331f3ca5cb15e5a3fd8";
const FINDING: &str = "eb0228b0-da88-4862-9b5c-ef4810e578a4";

fn build() -> Build {
    Build {
        version: "1.0.13".into(),
        commit: COMMIT.into(),
        id: "4101fb130-1798075267351".into(),
        clean: true,
    }
}

/// A coord: what it was asked and sent, and what it answers.
#[derive(Default)]
struct Coord {
    queries: Vec<String>,
    posts: Vec<Value>,
    /// Signatures it says are open; every report adds one.
    open: Vec<String>,
    /// Answers of the status route in place of `errors`.
    errors: Option<Value>,
    status_code: u16,
    post_code: u16,
    /// It fails on the report of this error.
    fails_on: Option<String>,
    /// The repository it speaks of, when that is not the runner's.
    repo: Option<&'static str>,
    /// It answers with a finding about this error.
    finds: Option<String>,
}

type Told = Arc<Mutex<Coord>>;

async fn status(
    Shared(coord): Shared<Told>,
    RawQuery(query): RawQuery,
) -> impl axum::response::IntoResponse {
    let mut coord = coord.lock().unwrap();
    coord.queries.push(query.unwrap_or_default());
    let open = |sig: &String| {
        json!({"sig": sig, "open": true, "since": null, "report_id": FINDING, "on_list": false,
               "left_over": false, "answer": null})
    };
    let errors = coord.errors.clone();
    let errors = errors.unwrap_or_else(|| coord.open.iter().map(open).collect());
    let body = json!({
        "schema": "runner-error-triage-status/v1", "as_of": Utc::now(),
        "repo": coord.repo.unwrap_or(RUNNER_REPO),
        "errors": errors, "truncated": false, "marks_on_main": [], "session": null,
        "not_starting": {"code": "pause", "until": null}, "failed_start": null,
        "ended_without_answer": 0, "unread": [],
    });
    let code = axum::http::StatusCode::from_u16(coord.status_code).unwrap();
    (code, Json(body))
}

async fn finding(
    Shared(coord): Shared<Told>,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    let mut coord = coord.lock().unwrap();
    let sig = &body["artifact_refs"][REPORT_FIELD]["sig"];
    let fails = coord.fails_on.as_ref().is_some_and(|on| sig == on);
    let code = if fails { 500 } else { coord.post_code };
    let code = axum::http::StatusCode::from_u16(code).unwrap();
    if code.is_success() {
        let sig = body["artifact_refs"][REPORT_FIELD]["sig"].as_str().unwrap();
        coord.open.push(sig.to_owned());
    }
    let mut refs = body["artifact_refs"].clone();
    if let Some(another) = &coord.finds {
        refs[REPORT_FIELD]["sig"] = json!(another);
    }
    coord.posts.push(body);
    let row = json!({"finding_id": FINDING, "artifact_refs": refs});
    (code, Json(json!({"posted": true, "finding": row})))
}

struct Setup {
    coord: Told,
    errand: Errand,
    _dir: TempDir,
}

impl Setup {
    async fn new(errors: &[&str]) -> Self {
        let coord = Told::default();
        {
            let mut coord = coord.lock().unwrap();
            (coord.status_code, coord.post_code) = (200, 201);
        }
        let app = Router::new()
            .route("/coord/agent-runner-error-triage", get(status))
            .route("/coord/agent-findings", axum::routing::post(finding))
            .with_state(coord.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let dir = TempDir::new().unwrap();
        let (inbox, receive) = Inbox::new();
        let crashes = dir.path().join("crashes");
        let mut recorder = Recorder::new(inbox, receive, build(), dir.path(), crashes);
        recorder.tick(Utc::now(), false);
        recorder
            .change(|list| {
                for text in errors {
                    list.see(seen(text), Utc::now());
                }
            })
            .unwrap();
        let errand = Errand {
            base,
            scope: TenantScope::Device,
            recorder: Box::leak(Box::new(Mutex::new(Some(recorder)))),
            build: build(),
            marks: &[],
        };
        Self {
            coord,
            errand,
            _dir: dir,
        }
    }

    async fn send_due(&self) -> Result<(), No> {
        self.errand.send_due(&|| Ok(())).await
    }

    fn posted(&self) -> Vec<String> {
        let coord = self.coord.lock().unwrap();
        let sig = |body: &Value| body["resource_keys"][0].as_str().unwrap().to_owned();
        coord.posts.iter().map(sig).collect()
    }

    fn list<T>(&self, f: impl FnOnce(&mut Ledger) -> T) -> T {
        let mut recorder = self.errand.recorder.lock().unwrap();
        recorder.as_mut().unwrap().change(f).unwrap()
    }
}

fn seen(text: &str) -> Sighting {
    Sighting {
        source: Source::Log,
        target: "a::b".into(),
        file: format!(
            "src-tauri/src/{}.rs",
            text.replace(|c: char| !c.is_ascii_alphanumeric(), "_")
        ),
        line: Some(10),
        frames: Vec::new(),
        text: text.into(),
        about: None,
        kind: Kind::of("a::b", "", text, None, Os::Linux),
        build: build(),
        at: Utc::now(),
        sendable: Sendable::Yes,
    }
}

fn sig(text: &str) -> String {
    seen(text).kind.sig
}

fn key(text: &str) -> String {
    format!("runner-error:{}", sig(text))
}

#[tokio::test]
async fn each_error_is_reported_once() {
    let coord = Setup::new(&["it broke", "it fell"]).await;
    coord.send_due().await.unwrap();
    coord.send_due().await.unwrap();
    assert_eq!(coord.posted(), [key("it broke"), key("it fell")]);
    assert_eq!(
        coord.coord.lock().unwrap().queries,
        [format!("build={COMMIT}")]
    );
    // it goes on while the report waits for an answer
    coord.list(|list| list.see(seen("it broke"), Utc::now()));
    coord.send_due().await.unwrap();
    assert_eq!(coord.posted().len(), 2);
}

/// It is logged again while the others are being sent.
#[tokio::test]
async fn a_noisy_error_is_reported_once_too() {
    let coord = Setup::new(&["it broke", "it fell", "it bent"]).await;
    let goes_on = || {
        coord.list(|list| list.see(seen("it broke"), Utc::now()));
        Ok(())
    };
    coord.errand.send_due(&goes_on).await.unwrap();
    let all = [key("it broke"), key("it fell"), key("it bent")];
    assert_eq!(coord.posted(), all);
}

/// coord fails on one body and takes every other.
#[tokio::test]
async fn a_report_that_never_arrives_does_not_block_the_others() {
    let coord = Setup::new(&["it broke", "it fell"]).await;
    coord.coord.lock().unwrap().fails_on = Some(sig("it broke"));
    for _ in 0..3 {
        coord.send_due().await.unwrap_err();
    }
    assert!(!coord.posted().contains(&key("it fell")));
    coord.send_due().await.unwrap_err();
    assert!(coord.posted().contains(&key("it fell")));
}

#[tokio::test]
async fn a_process_that_does_not_keep_the_list_says_so() {
    let setup = Setup::new(&["it broke"]).await;
    let (inbox, receive) = Inbox::new();
    let dir = setup._dir.path();
    let mut second = Recorder::new(inbox, receive, build(), dir, dir.join("crashes"));
    second.tick(Utc::now(), false);
    let errand = Errand {
        recorder: Box::leak(Box::new(Mutex::new(Some(second)))),
        ..setup.errand.clone()
    };
    let no = errand.send_due(&|| Ok(())).await.unwrap_err();
    assert_eq!(no.hold, Hold::NoList);
}

/// Another computer has reported it since this one last looked.
#[tokio::test]
async fn an_error_that_is_open_already_is_not_reported() {
    let coord = Setup::new(&["it broke"]).await;
    coord.errand.read().await.unwrap();
    coord.coord.lock().unwrap().open.push(sig("it broke"));
    coord.send_due().await.unwrap();
    assert!(coord.posted().is_empty());
}

#[tokio::test]
async fn nothing_is_sent_while_the_status_cannot_be_read() {
    let coord = Setup::new(&["it broke"]).await;
    coord.coord.lock().unwrap().status_code = 404;
    let error = coord.send_due().await.unwrap_err();
    assert_eq!(error.hold, Hold::StatusUnread);
    assert!(error.detail.unwrap().contains("404"));
    {
        let mut coord = coord.coord.lock().unwrap();
        coord.status_code = 200;
        coord.errors = Some(json!("unreadable"));
    }
    coord.send_due().await.unwrap_err();
    // coord could not read them itself
    coord.coord.lock().unwrap().errors = Some(Value::Null);
    coord.send_due().await.unwrap();
    assert!(coord.posted().is_empty());
}

#[tokio::test]
async fn a_status_of_another_repository_is_none() {
    let coord = Setup::new(&["it broke"]).await;
    coord.coord.lock().unwrap().repo = Some("somebody/else");
    let error = coord.send_due().await.unwrap_err();
    assert_eq!(error.hold, Hold::StatusUnread);
    assert!(error.detail.unwrap().contains("somebody/else"));
    assert!(coord.posted().is_empty());
}

/// coord can answer with an earlier finding, which reports nothing of ours.
#[tokio::test]
async fn an_answer_about_another_error_delivers_nothing() {
    let coord = Setup::new(&["it broke"]).await;
    coord.coord.lock().unwrap().finds = Some(sig("it fell"));
    let error = coord.send_due().await.unwrap_err();
    assert_eq!(error.hold, Hold::NotDelivered);
}

#[tokio::test]
async fn nothing_is_sent_when_it_is_no_longer_allowed() {
    let coord = Setup::new(&["it broke"]).await;
    let off = || Err(Hold::TelemetryOff);
    coord.errand.send_due(&off).await.unwrap();
    assert!(coord.posted().is_empty());
}

#[tokio::test]
async fn a_build_from_uncommitted_source_names_no_commit() {
    let mut coord = Setup::new(&[]).await;
    coord.errand.build.clean = false;
    coord.errand.read().await.unwrap();
    assert_eq!(coord.coord.lock().unwrap().queries, [""]);
}

#[tokio::test]
async fn a_refused_report_is_tried_twice_by_one_build() {
    let mut coord = Setup::new(&["it broke"]).await;
    coord.coord.lock().unwrap().post_code = 422;
    coord.send_due().await.unwrap();
    coord.send_due().await.unwrap();
    assert_eq!(coord.posted().len(), 2);
    let state = |list: &mut Ledger| {
        let entry = list.get(&sig("it broke")).unwrap();
        (
            entry.state(&Standing::Report(Why::New)),
            entry.refused.clone().unwrap().times,
        )
    };
    assert_eq!(coord.list(state), (State::Refused, 2));
    // the next build does the same
    coord.errand.build.id = "abcdef0-2".into();
    coord.coord.lock().unwrap().post_code = 201;
    coord.send_due().await.unwrap();
    assert_eq!(coord.posted().len(), 3);
    assert!(coord.list(|list| list.get(&sig("it broke")).unwrap().refused.is_none()));
}

#[tokio::test]
async fn a_failure_of_coord_refuses_nothing() {
    for code in [401, 429, 503] {
        let coord = Setup::new(&["it broke", "it fell"]).await;
        coord.coord.lock().unwrap().post_code = code;
        let error = coord.send_due().await.unwrap_err();
        assert_eq!(error.hold, Hold::NotDelivered);
        assert_eq!(coord.posted().len(), 1, "{code}");
        coord.coord.lock().unwrap().post_code = 201;
        coord.send_due().await.unwrap();
        assert_eq!(coord.posted().len(), 3, "{code}");
    }
}

#[tokio::test]
async fn five_reports_go_out_at_a_time() {
    let words = [
        "it broke", "it fell", "it bent", "it hung", "it stuck", "it sank",
    ];
    let coord = Setup::new(&words).await;
    coord.send_due().await.unwrap();
    coord.send_due().await.unwrap();
    assert_eq!(coord.posted().len(), 5);
}

fn answered(outcome: &str) -> Value {
    json!([{"sig": sig("it broke"), "open": false, "since": null, "report_id": FINDING,
        "on_list": false, "left_over": false, "answer": {
            "finding_id": FINDING, "at": Utc::now(), "outcome": outcome, "cause": null,
            "mark": null, "already_landed": false, "commit": null, "repo": null, "pr": null,
            "plan": null, "reason": null, "dossier": null, "landed": null, "landed_at": null,
            "in_build": null, "under_way": null, "planned_at": null}}])
}

#[tokio::test]
async fn the_button_reports_what_is_held_back_or_left_undone() {
    // seen on one day only: not due
    let coord = Setup::new(&["failed: HTTP 401"]).await;
    let held_back = sig("failed: HTTP 401");
    coord.send_due().await.unwrap();
    assert!(coord.posted().is_empty());
    let sent = ask_with(&coord.errand, held_back.clone(), &|| Ok(()))
        .await
        .unwrap();
    assert_eq!(sent.finding_id.to_string(), FINDING);
    assert!(sent.not_starting.is_some());
    assert_eq!(coord.posted().len(), 1);
    let again = ask_with(&coord.errand, held_back, &|| Ok(())).await;
    assert_eq!(again.unwrap_err(), Declined::AlreadyOpen);

    for (outcome, may) in [
        ("unknown", true),
        ("dossier", true),
        ("noted", false),
        ("owned", false),
        ("fix_proposed", false),
    ] {
        let coord = Setup::new(&["it broke"]).await;
        coord.coord.lock().unwrap().errors = Some(answered(outcome));
        let sent = ask_with(&coord.errand, sig("it broke"), &|| Ok(())).await;
        assert_eq!(sent.is_ok(), may, "{outcome}: {sent:?}");
        // and once more, although it was not seen since
        coord.list(|list| list.telemetry_is(true, Utc::now()));
        let again = ask_with(&coord.errand, sig("it broke"), &|| Ok(())).await;
        assert_eq!(again.is_ok(), may, "{outcome}: {again:?}");
    }
}

/// Somebody works on the dossier's plan.
#[tokio::test]
async fn the_button_leaves_a_dossier_under_way_alone() {
    let coord = Setup::new(&["it broke"]).await;
    let mut errors = answered("dossier");
    errors[0]["answer"]["under_way"] = json!(true);
    coord.coord.lock().unwrap().errors = Some(errors);
    let sent = ask_with(&coord.errand, sig("it broke"), &|| Ok(())).await;
    assert_eq!(sent.unwrap_err(), Declined::Answered);
    assert!(coord.posted().is_empty());
}

#[tokio::test]
async fn the_button_keeps_to_the_limit() {
    let words = [
        "it broke", "it fell", "it bent", "it hung", "it stuck", "it sank",
    ];
    let coord = Setup::new(&words).await;
    coord.send_due().await.unwrap();
    let posted = coord.posted();
    assert_eq!(posted.len(), 5);
    let left = words.iter().find(|w| !posted.contains(&key(w))).unwrap();
    let sixth = ask_with(&coord.errand, sig(left), &|| Ok(())).await;
    assert!(matches!(sixth, Err(Declined::LimitUntil(_))), "{sixth:?}");
    assert_eq!(coord.posted().len(), 5);
}

#[tokio::test]
async fn the_button_says_why_not() {
    let coord = Setup::new(&["it broke"]).await;
    let ask = |sig: String| ask_with(&coord.errand, sig, &|| Ok(()));
    let nowhere = ask("0123456789abcdef".into()).await;
    assert_eq!(nowhere.unwrap_err(), Declined::NotInTheList);

    coord.list(|list| {
        let relayed = Sighting {
            about: Some(About::Child),
            ..seen("a child")
        };
        list.see(relayed, Utc::now());
        let unsendable = Sighting {
            sendable: Sendable::Never,
            ..seen("uncommitted")
        };
        list.see(unsendable, Utc::now());
    });
    for text in ["a child", "uncommitted"] {
        let nothing = ask(sig(text)).await;
        assert_eq!(nothing.unwrap_err(), Declined::NothingToSend, "{text}");
    }

    coord.coord.lock().unwrap().status_code = 500;
    let unread = ask(sig("it broke")).await;
    assert_eq!(unread.unwrap_err(), Declined::Held(Hold::StatusUnread));
    assert!(coord.posted().is_empty());
}

// ------------------------------------------------------------- who may

#[test]
fn only_a_computer_of_the_owner_reads() {
    let owner = Uuid::from_u128(1);
    let resolved = CwdTenant::Resolved {
        tenant_id: owner,
        repo: RUNNER_REPO.into(),
        source: "coord".into(),
        observed_at: String::new(),
    };
    let hold = |tenant: &CwdTenant| may_read(tenant, &|_| true).unwrap_err().hold;
    let (id, scope) = may_read(&resolved, &|t| *t == owner).unwrap();
    assert_eq!((id, scope.declared_tenant()), (owner, Some(owner)));
    let out = may_read(&resolved, &|_| false).unwrap_err();
    assert_eq!(out.hold, Hold::SignedOut);

    let repo = || RUNNER_REPO.to_owned();
    let unregistered = CwdTenant::RepoUnregistered { repo: repo() };
    assert_eq!(hold(&unregistered), Hold::NotOurs);
    let several = CwdTenant::Several {
        repo: repo(),
        tenant_ids: vec![owner],
    };
    assert_eq!(hold(&several), Hold::OwnerUnknown);
    let unknown = CwdTenant::Unknown {
        reason: "no answer".into(),
        transient: true,
    };
    let no = may_read(&unknown, &|_| true).unwrap_err();
    assert_eq!(no.hold, Hold::OwnerUnknown);
    assert_eq!(no.detail.as_deref(), Some("no answer"));
}

#[test]
fn both_halves_of_the_switch_have_to_be_on_and_read() {
    let verdict = |allowed, source| EgressVerdict { allowed, source };
    let on = verdict(true, LevelSource::ProductDefault);
    let off = verdict(false, LevelSource::Profile);
    let unread = verdict(false, LevelSource::Unknown);
    assert_eq!(may_send(true, on, on), Ok(()));
    assert_eq!(may_send(false, on, on), Err(Hold::NotPrimary));
    assert_eq!(may_send(true, off, on), Err(Hold::TelemetryOff));
    assert_eq!(may_send(true, on, off), Err(Hold::TelemetryOffThere));
    assert_eq!(may_send(true, unread, on), Err(Hold::TelemetryUnread));
    assert_eq!(may_send(true, on, unread), Err(Hold::TelemetryUnread));
}

#[test]
fn a_rule_is_named_before_a_failure_that_passes() {
    let failed = || Err(unread("coord answered 502".into()));
    let hold = |may, result| why_not(may, result).map_err(|no| no.hold);
    assert_eq!(hold(Err(Hold::NotPrimary), failed()), Err(Hold::NotPrimary));
    assert_eq!(
        hold(Err(Hold::TelemetryOff), Ok(())),
        Err(Hold::TelemetryOff)
    );
    assert_eq!(hold(Ok(()), failed()), Err(Hold::StatusUnread));
    assert_eq!(hold(Ok(()), Ok(())), Ok(()));
}

/// Telemetry goes off while the button waits for coord.
#[tokio::test]
async fn the_button_asks_the_switch_again_before_it_sends() {
    let coord = Setup::new(&["it broke"]).await;
    let off = || Err(Hold::TelemetryOff);
    let sent = ask_with(&coord.errand, sig("it broke"), &off).await;
    assert_eq!(sent.unwrap_err(), Declined::Held(Hold::TelemetryOff));
    assert!(coord.posted().is_empty());
}
