//! Stopping a run: when it reads the request, how it still closes its last edge,
//! what it then reports, and the door that asks. Driven through [`explore`] on a
//! paused clock, and through the real handler on a router.
//!
//! The start navigation is at 0 s and its look at [`ACTION_SETTLE`], so a first
//! click is at 1 s.

use super::*;
use axum::body::Body;
use axum::http::Request;
use axum::routing::post;
use axum::Router;
use tower::ServiceExt;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// `home`, showing `elements`, and `A`, a dead end. The run's elapsed time is the
/// paused clock's.
fn on_home(elements: Vec<Value>) -> SimApp {
    let mut app = SimApp::empty();
    app.page("home", page_node("home"), elements);
    app.page("A", page_node("A"), vec![]);
    app.urls.insert("/home".into(), "home".into());
    app.tick = Duration::ZERO;
    app.on_tokio_clock();
    app
}

/// [`on_home`] with two links to `A`, so one is always left when a run stops
/// after the other.
fn two_links() -> SimApp {
    let mut app = on_home(vec![link("x"), link("y")]);
    app.go("home", "x", "A");
    app.go("home", "y", "A");
    app
}

/// One run asked to stop at `at`: its outcome, and when it ended.
async fn stopped_at(
    app: &mut SimApp,
    req: &ExploreRequest,
    at: Duration,
) -> (Result<LoopOutcome, NoRow>, Duration) {
    let stop = CancellationToken::new();
    let began = tokio::time::Instant::now();
    let run = async {
        let outcome = explore(app, req, &stop).await;
        (outcome, began.elapsed())
    };
    let ask = async {
        tokio::time::sleep(at).await;
        stop.cancel();
    };
    tokio::join!(run, ask).0
}

/// How the run's only click closed, and on which node.
fn click_closed(app: &SimApp) -> (EdgeOutcome, String) {
    let clicks: Vec<_> = app
        .edges
        .iter()
        .filter(|e| e.trigger.action_type == "click")
        .collect();
    assert_eq!(clicks.len(), 1);
    let to = clicks[0].to_node.as_ref().expect("an observed destination");
    (clicks[0].outcome, to.key())
}

/// The run ended because it was asked to, and its closing look completed.
fn ended_on_request(o: &LoopOutcome, app: &SimApp) {
    assert_eq!(o.stopped_because, StopReason::FrontierUnsettled);
    assert!(o.unsettled.stopped_on_request, "{:?}", o.unsettled);
    assert_eq!(o.unsettled.closing_look_failed, Some(false));
    assert!(
        o.stop_explanation.contains("asked to stop"),
        "{}",
        o.stop_explanation
    );
    nothing_vanishes(o, app);
}

// ---------------------------------------------------------------------------
// When the run reads the request
// ---------------------------------------------------------------------------

/// Asked to stop while it waits for its click to settle, the run takes one more
/// snapshot, and only after the rest of that wait: the edge closes where, and
/// when, it would have without the request.
#[tokio::test(start_paused = true)]
async fn a_stop_during_the_wait_after_an_action_still_closes_its_edge_on_time() {
    for (what, lands_after, asked_at, ended_at, closed) in [
        (
            "settling",
            Some(ms(1500)),
            ms(1300),
            ms(3000),
            (EdgeOutcome::Changed, "A"),
        ),
        (
            "between two peeks",
            Some(ms(2500)),
            ms(2200),
            ms(4200),
            (EdgeOutcome::Changed, "A"),
        ),
        (
            "waiting for a change that never comes",
            None,
            ms(2200),
            ms(5000),
            (EdgeOutcome::NoChange, "home"),
        ),
    ] {
        let mut app = two_links();
        for id in ["x", "y"] {
            let changes = lands_after.map(|after| (after, Change::Current("A".into())));
            app.after_click
                .insert(id.into(), changes.into_iter().collect());
        }
        let (o, ended) = stopped_at(&mut app, &request(home(), 60, 5, 60), asked_at).await;
        let o = o.expect("a row");
        ended_on_request(&o, &app);
        assert_eq!(ended, ended_at, "{what}");
        assert_eq!(app.snapshots, 2, "{what}: the first look and the closing");
        assert_eq!(app.activations.len(), 1, "{what}: no further action");
        let (outcome, page) = closed;
        assert_eq!(
            click_closed(&app),
            (outcome, page_node(page).key()),
            "{what}"
        );
        assert_eq!(by_reason(&o)["not_yet_activated"], 1, "{what}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_action_in_flight_finishes_before_the_run_stops() {
    let mut app = two_links();
    app.activate_delay = ms(500);
    let (o, ended) = stopped_at(&mut app, &request(home(), 60, 5, 60), ms(1200)).await;
    ended_on_request(&o.expect("a row"), &app);
    assert_eq!(app.activations.len(), 1);
    assert_eq!(
        click_closed(&app),
        (EdgeOutcome::Changed, page_node("A").key())
    );
    // The click ends at 1.5 s, settles until 2.5 s, and is peeked at twice.
    assert_eq!(ended, ms(3000));
}

/// The whole settle is still owed when the run stops at 4.5 s, and the app takes
/// another 4.5 s over the snapshot's barrier and the ledger read: waiting does not
/// eat into the time for those.
#[tokio::test(start_paused = true)]
async fn a_closing_look_on_a_slow_app_has_its_own_time_after_its_waits() {
    let mut app = two_links();
    for id in ["x", "y"] {
        app.after_click.insert(id.into(), vec![]);
    }
    // The first look takes two barriers, so the click starts at 4 s.
    app.barrier_delay = ms(1500);
    app.ledger_delays.insert(1, ms(3000));
    app.activate_delay = ms(500);
    let (o, ended) = stopped_at(&mut app, &request(home(), 60, 5, 60), ms(4200)).await;
    ended_on_request(&o.expect("a row"), &app);
    assert_eq!(app.activations.len(), 1);
    assert_eq!(
        click_closed(&app),
        (EdgeOutcome::NoChange, page_node("home").key())
    );
    assert_eq!(ended, ms(4500) + ACTION_SETTLE + CHANGE_WAIT + ms(4500));
}

/// The peek that licenses a click runs from 1.2 s to 1.4 s.
#[tokio::test(start_paused = true)]
async fn a_stop_during_the_last_check_before_a_click_keeps_it_from_being_fired() {
    let mut app = two_links();
    app.peek_delay = ms(200);
    let (o, ended) = stopped_at(&mut app, &request(home(), 60, 5, 60), ms(1300)).await;
    let o = o.expect("a row");
    ended_on_request(&o, &app);
    assert!(app.activations.is_empty(), "{:?}", app.activations);
    assert_eq!(o.spent_actions, 1, "the start navigation");
    assert_eq!(o.unsettled.attempts_failed, 0, "{:?}", o.unsettled);
    assert_eq!(ended, ms(1400));
}

#[tokio::test(start_paused = true)]
async fn a_stop_before_the_way_back_to_the_start_url_spends_no_navigation() {
    let mut app = two_links();
    let stop = CancellationToken::new();
    // At `A`, from where the other link is reached through the start URL only.
    app.after_snapshot.insert(2, Change::Stop(stop.clone()));
    let o = explore(&mut app, &request(home(), 60, 5, 60), &stop)
        .await
        .expect("a row");
    ended_on_request(&o, &app);
    assert_eq!(app.navigations, 1);
    assert_eq!(o.spent_actions, 2);
}

/// An entry with nothing to fire costs no action and no wait, so only the check
/// at the top of an iteration is left to read the request.
#[tokio::test(start_paused = true)]
async fn a_stop_is_read_between_two_entries_that_cost_no_action() {
    let mut app = on_home(vec![json!({
        "id": "linkless", "type": "link", "role": "link", "label": "Go",
        "customActions": [{ "id": "go" }]
    })]);
    // A start node is checked with the first snapshot, so the second is the look
    // the entry is chosen at.
    app.current = Some("home".into());
    let at_home = ExploreStart::Node(page_node("home").key());
    let stop = CancellationToken::new();
    app.after_snapshot.insert(2, Change::Stop(stop.clone()));
    let o = explore(&mut app, &request(at_home, 60, 5, 60), &stop)
        .await
        .expect("a row");
    assert_eq!(o.unsettled.undrivable, 1, "{:?}", o.unsettled);
    ended_on_request(&o, &app);
}

// ---------------------------------------------------------------------------
// What it reports
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_run_that_had_already_ended_keeps_its_reason_and_its_closing_look() {
    // The start and one click spend the action budget, which the selection finds
    // right after the look at `A`, the second snapshot. The request comes in
    // between.
    let mut app = two_links();
    let stop = CancellationToken::new();
    app.after_snapshot.insert(2, Change::Stop(stop.clone()));
    let o = explore(&mut app, &request(home(), 2, 5, 60), &stop)
        .await
        .expect("a row");
    assert_eq!(o.stopped_because, StopReason::BudgetActions);
    assert!(!o.unsettled.stopped_on_request, "{:?}", o.unsettled);

    // The time budget ends at 2 s, while the click settles; the request comes
    // while the closing look waits for the page behind it, which lands at 3.5 s.
    let mut app = on_home(vec![link("x")]);
    app.after_click
        .insert("x".into(), vec![(ms(2500), Change::Current("A".into()))]);
    let (o, ended) = stopped_at(&mut app, &request(home(), 60, 5, 2), ms(2300)).await;
    let o = o.expect("a row");
    assert_eq!(o.stopped_because, StopReason::BudgetTime);
    assert!(!o.unsettled.stopped_on_request, "{:?}", o.unsettled);
    assert_eq!(o.unsettled.closing_look_failed, Some(false));
    assert_eq!(
        click_closed(&app),
        (EdgeOutcome::Changed, page_node("A").key())
    );
    assert_eq!(ended, ms(4000));
}

#[tokio::test(start_paused = true)]
async fn a_run_stopped_before_it_stood_on_a_node_has_no_row() {
    // While the start navigation settles.
    let mut app = two_links();
    let (o, ended) = stopped_at(&mut app, &request(home(), 60, 5, 60), ms(500)).await;
    let no_row = o.expect_err("nothing was explored");
    assert_eq!(no_row.kind, NoRowKind::Stopped);
    assert_eq!((no_row.spent_actions, app.snapshots), (1, 0));
    assert_eq!(ended, ms(500));

    // Before it did anything.
    let stop = CancellationToken::new();
    stop.cancel();
    let mut app = two_links();
    let no_row = explore(&mut app, &request(home(), 60, 5, 60), &stop)
        .await
        .expect_err("nothing was explored");
    assert_eq!(no_row.kind, NoRowKind::Stopped);
    assert_eq!((no_row.spent_actions, app.navigations), (0, 0));

    // A node start whose check passed: that look was not the run's.
    let mut app = two_links();
    app.current = Some("home".into());
    let at_home = ExploreStart::Node(page_node("home").key());
    let no_row = explore(&mut app, &request(at_home, 60, 5, 60), &stop)
        .await
        .expect_err("nothing was explored");
    assert_eq!(no_row.kind, NoRowKind::Stopped);
    assert!(app.activations.is_empty(), "{:?}", app.activations);
}

// ---------------------------------------------------------------------------
// The door
// ---------------------------------------------------------------------------

async fn json_of(answer: Response) -> (StatusCode, Value) {
    let status = answer.status();
    let bytes = axum::body::to_bytes(answer.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).expect("a JSON body"))
}

/// POST `body` to the real stop handler at its real path.
async fn post_stop(app_id: &str, body: &str) -> (StatusCode, Value) {
    let router: Router = Router::new().route(
        "/apps/{app_id}/journey/explore/stop",
        post(post_explore_stop),
    );
    let request = Request::post(format!("/apps/{app_id}/journey/explore/stop"))
        .body(Body::from(body.to_string()))
        .unwrap();
    json_of(router.oneshot(request).await.unwrap()).await
}

/// Start a run of `app` as the explore route does: claimed, detached, and
/// answering as it does. Its row goes to the receiver instead of the database.
fn start(
    app_id: &str,
    run_id: &str,
    mut app: SimApp,
) -> (
    impl std::future::Future<Output = Response>,
    tokio::sync::oneshot::Receiver<ExplorationResult>,
) {
    let guard = RunGuard::claim(app_id, run_id).expect("nothing holds this app");
    let stop = guard.stop_token();
    let (row, written) = tokio::sync::oneshot::channel();
    let (app_id, id) = (app_id.to_string(), run_id.to_string());
    let run = async move {
        let req = request(home(), 60, 5, 600);
        match explore(&mut app, &req, &stop).await {
            Ok(o) => {
                let r = assemble(id, app_id, &req, chrono::Utc::now(), app.elapsed(), o);
                let answer = Json(&r).into_response();
                row.send(r).expect("the test waits for the row");
                answer
            }
            Err(no_row) => no_row_answer(&id, &app_id, &no_row),
        }
    };
    (run_detached(guard, run_id.to_string(), run), written)
}

#[tokio::test(start_paused = true)]
async fn a_detached_run_is_stopped_through_the_door_after_its_client_is_gone() {
    let app_id = "explore-stop-detached";
    // Every click costs 4 s and leads nowhere: three minutes of work.
    let links = (0..50).map(|i| link(&format!("l{i}"))).collect();
    let (answer, row) = start(app_id, "run-1", on_home(links));
    let mut answer = Box::pin(answer);
    assert!(tokio::time::timeout(ms(6500), &mut answer).await.is_err());
    drop(answer);

    let (status, body) = post_stop(app_id, "").await;
    assert_eq!(
        (status, body),
        (StatusCode::ACCEPTED, json!({ "runId": "run-1" }))
    );
    let row = row.await.expect("the run wrote its row");
    check_record(&row).expect("a row the database takes");
    assert_eq!(row.stopped_because, StopReason::FrontierUnsettled);
    let detail = stop_detail_column(&row).expect("a stop_detail");
    assert_eq!(detail["stoppedOnRequest"], true, "{detail}");
    // The start and two clicks, the second at 5 s, each with its edge.
    assert_eq!((row.spent.actions, row.edges_added), (3, 3));
    assert_eq!(row.spent.wall_clock_ms, 9000);

    // The app is free again, and the next run is not the one that was stopped.
    for _ in 0..100 {
        if RunGuard::claim(app_id, "probe").is_ok() {
            break;
        }
        tokio::time::sleep(ms(1)).await;
    }
    let (answer, _row) = start(app_id, "run-2", on_home(vec![link("x")]));
    let (status, body) = json_of(answer.await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["runId"], "run-2");
    assert_eq!(body["unsettled"]["stoppedOnRequest"], false, "{body}");
}

#[tokio::test(start_paused = true)]
async fn a_run_stopped_before_its_first_node_answers_a_409_that_says_so() {
    let app_id = "explore-stop-before-a-node";
    let (answer, row) = start(app_id, "run-1", two_links());
    let mut answer = Box::pin(answer);
    assert!(tokio::time::timeout(ms(500), &mut answer).await.is_err());
    assert_eq!(post_stop(app_id, "").await.0, StatusCode::ACCEPTED);
    let (status, body) = json_of(answer.await).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["stoppedOnRequest"], true, "{body}");
    assert_eq!(body["persisted"], false, "{body}");
    assert_eq!(body["runId"], "run-1", "{body}");
    assert!(row.await.is_err(), "no row");

    let failed = NoRow {
        kind: NoRowKind::Internal,
        detail: "the producer is gone".into(),
        spent_actions: 0,
        edge_events: EdgeEvents::default(),
    };
    let (_, body) = json_of(no_row_answer("run", "app", &failed)).await;
    assert_eq!(body["stoppedOnRequest"], false, "{body}");
}

#[tokio::test]
async fn the_stop_door_says_what_it_did() {
    let app_id = "explore-stop-answers";
    let not_running = |(status, body): (StatusCode, Value)| {
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "EXPLORATION_NOT_RUNNING", "{body}");
    };
    not_running(post_stop(app_id, "").await);
    not_running(post_stop(app_id, r#"{"runId":"run-1"}"#).await);

    let guard = RunGuard::claim(app_id, "run-1").expect("nothing holds this app");
    let stop = guard.stop_token();
    for body in ["not json", r#"{"runId":"#, " "] {
        let (status, answer) = post_stop(app_id, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}: {answer}");
    }
    for body in [
        r#"{"run_id":"run-1"}"#,
        r#"{"runId":"run-1","force":true}"#,
        r#"["run-1"]"#,
        r#""run-1""#,
        "null",
        r#"{"runId":""}"#,
        r#"{"runId":" "}"#,
        r#"{"runId":null}"#,
        r#"{"runId":1}"#,
    ] {
        let (status, answer) = post_stop(app_id, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {answer}");
    }
    let (status, answer) = post_stop(app_id, r#"{"runId":"run-0"}"#).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["code"], "RUN_ID_MISMATCH", "{answer}");
    assert_eq!(answer["runId"], "run-1", "{answer}");
    assert!(!stop.is_cancelled(), "no refusal stops the run");

    // It may be named or not, and asked again.
    for body in [r#"{"runId":"run-1"}"#, "", "{}"] {
        let (status, answer) = post_stop(app_id, body).await;
        assert_eq!(
            (status, answer),
            (StatusCode::ACCEPTED, json!({ "runId": "run-1" })),
            "{body}"
        );
        assert!(stop.is_cancelled(), "{body}");
    }
    drop(guard);
    not_running(post_stop(app_id, "").await);
}

/// A caller that lost its run's answer learns from the refusal of a second run
/// which one to stop.
#[tokio::test]
async fn a_second_run_is_refused_with_the_id_of_the_one_to_stop() {
    let app_id = "explore-stop-second-run";
    let _guard = RunGuard::claim(app_id, "run-1").expect("nothing holds this app");
    let held_by = RunGuard::claim(app_id, "run-2").expect_err("the app is claimed");
    let (status, body) = json_of(already_running(app_id, &held_by)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let named = json!({ "runId": body["runId"] }).to_string();
    let (status, answer) = post_stop(app_id, &named).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(answer["runId"], "run-1", "{answer}");
}
