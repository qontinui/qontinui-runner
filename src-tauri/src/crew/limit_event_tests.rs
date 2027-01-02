//! The limit event through its real post, against a fake coord.
#![cfg(test)]

use super::*;

use crate::commands::ai_settings::AccountUsageInfo;
use crate::session::failure::FailureSignal;
use crate::session::failure_recovery::{report_then, RecoveryTarget, StructuredRestart};
use crate::terminal::limit_hint::{run_hint, HintEnd, HintEnv, HintFlow, HintSwitches};
use crate::terminal::limit_reset::{ParkReason, SkipReason};
use crate::terminal::limit_stop::LimitStopRead;

const ACCOUNT_UUID: &str = "3d1f0a52-0000-4000-8000-00000000cafe";
const STOP_UUID: &str = "7d3c2a51-0000-4000-8000-00000000beef";

/// A coord whose limit-event door answers `status` and `body`, recording every
/// event it is sent.
struct FakeCoord {
    base: String,
    received: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl FakeCoord {
    async fn start(status: u16, body: serde_json::Value) -> Self {
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink = received.clone();
        let app = axum::Router::new().route(
            "/coord/accounts/limit-events",
            axum::routing::post(move |axum::Json(event): axum::Json<serde_json::Value>| {
                sink.lock().unwrap().push(event);
                let answer = axum::Json(body.clone());
                async move { (axum::http::StatusCode::from_u16(status).unwrap(), answer) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        // `isolated_ambient` captured the variable and restores it.
        std::env::set_var("COORD_HTTP_URL", &base);
        Self { base, received }
    }

    async fn holding(lease: serde_json::Value) -> Self {
        Self::start(
            200,
            serde_json::json!({"holds_crew_lease": lease, "released_leases": []}),
        )
        .await
    }

    fn events(&self) -> Vec<serde_json::Value> {
        self.received.lock().unwrap().clone()
    }
}

/// An account dir logged in as [`ACCOUNT_UUID`].
fn account_dir() -> (tempfile::TempDir, String) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join(".claude-limited");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(".claude.json"),
        serde_json::json!({"oauthAccount": {"accountUuid": ACCOUNT_UUID}}).to_string(),
    )
    .unwrap();
    let dir = dir.to_string_lossy().into_owned();
    (root, dir)
}

/// The hint path for one pane of an exhausted account with somewhere to move
/// to, its limit event being the real one.
struct Pane {
    record: TerminalSessionRecord,
    config_dir: String,
    stop: LimitStop,
    /// How many events coord had when each step ran.
    coord: Arc<Mutex<Vec<serde_json::Value>>>,
    steps: Mutex<Vec<(&'static str, usize)>>,
    parks: Mutex<Vec<ParkReason>>,
}

impl Pane {
    fn new(config_dir: &str, coord: &FakeCoord) -> Self {
        let record = serde_json::from_value(serde_json::json!({
            "claudeSessionId": uuid::Uuid::new_v4().to_string(),
            "configDir": config_dir,
            "workingDir": "/work/tree",
            "pageId": "page-1",
            "zoneIndex": 0,
            "terminalId": "term-1",
            "openedAt": 1,
            "lastSeenAt": 1,
            "state": "open",
        }))
        .expect("a minimal lifecycle record");
        let now = chrono::Utc::now().timestamp_millis();
        Self {
            record,
            config_dir: config_dir.to_string(),
            stop: LimitStop {
                entry_uuid: STOP_UUID.to_string(),
                resets_at_ms: Some(now + 3_600_000),
                rate_limit_type: Some("seven_day".to_string()),
                stopped_at_ms: Some(now - 1_000),
            },
            coord: coord.received.clone(),
            steps: Mutex::default(),
            parks: Mutex::default(),
        }
    }

    fn step(&self, name: &'static str) {
        let events = self.coord.lock().unwrap().len();
        self.steps.lock().unwrap().push((name, events));
    }

    async fn hint(&self) -> HintFlow {
        run_hint(self, &self.config_dir).await
    }
}

impl HintEnv for Pane {
    fn switches(&self) -> HintSwitches {
        HintSwitches {
            auto_migrate: true,
            auto_continue: true,
            continue_after_migration: true,
        }
    }
    fn finished(&self) -> bool {
        self.step("decide");
        false
    }
    fn config_dir_count(&self) -> usize {
        2
    }
    async fn read_stop(&self) -> LimitStopRead {
        self.step("read_stop");
        LimitStopRead::Stopped(self.stop.clone())
    }
    async fn report_limit(&self, stop: &LimitStop) -> CrewLease {
        report_pane_stop(&self.record, &self.config_dir, stop).await
    }
    fn known_crew_lease(&self) -> CrewLease {
        known_lease(&self.record.claude_session_id)
    }
    async fn roster_probe(&self) -> Vec<AccountUsageInfo> {
        vec![self.own_probe().await]
    }
    async fn own_probe(&self) -> AccountUsageInfo {
        AccountUsageInfo {
            config_dir: self.config_dir.clone(),
            utilization: 1.0,
            ..Default::default()
        }
    }
    fn known_exhausted(&self) -> bool {
        true
    }
    fn row_exhausted(&self, _row: &AccountUsageInfo) -> bool {
        true
    }
    fn migrated_at(&self) -> Option<i64> {
        None
    }
    fn note_unknown_park(&self, _entry_uuid: &str) -> u32 {
        1
    }
    fn clear_unknown_parks(&self, _entry_uuid: &str) {}
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
    fn skip(&self, _why: SkipReason, _read: &LimitStopRead) {}
    fn park(&self, _due_at_ms: i64, reason: ParkReason) {
        self.parks.lock().unwrap().push(reason);
    }
    fn forget_park(&self) {}
    async fn continue_stop(&self, _stop: LimitStop) -> HintEnd {
        HintEnd::Continued
    }
}

/// The event reaches coord after the stop is read and before anything is
/// decided about it, under the pane's harness session id, with the account's
/// label and identity and the stop's own facts.
#[tokio::test(flavor = "multi_thread")]
async fn limit_event_posted_first_with_pane_session() {
    let _amb = crate::test_env::isolated_ambient();
    let coord = FakeCoord::holding(serde_json::json!(false)).await;
    let (_root, dir) = account_dir();
    let pane = Pane::new(&dir, &coord);
    let transcript = crate::terminal::transcript::session_transcript_path(
        Path::new(&dir),
        "/work/tree",
        &pane.record.claude_session_id,
    );
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(
        &transcript,
        format!(
            "{}\n{}\n",
            serde_json::json!({"type": "assistant", "message": {"model": "claude-opus-5-5"}}),
            serde_json::json!({"type": "assistant", "uuid": STOP_UUID,
                "message": {"model": "<synthetic>"}}),
        ),
    )
    .unwrap();

    let flow = pane.hint().await;

    // `false` changes nothing: the exhausted account still migrates.
    assert!(matches!(flow, HintFlow::Migrate { .. }), "{flow:?}");
    assert_eq!(
        *pane.steps.lock().unwrap(),
        vec![("read_stop", 0), ("decide", 1)],
        "the event is with coord before the decision, and only after the stop is read"
    );
    let events = coord.events();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event["pane_session_id"], pane.record.claude_session_id);
    assert_eq!(event["account_label"], ".claude-limited");
    assert_eq!(
        event["account_hash"].as_str(),
        crate::commands::ai_settings::account_hash_for(&dir, None).as_deref()
    );
    assert!(event["account_hash"].is_string());
    assert_eq!(event["rate_limit_type"], "seven_day");
    assert_eq!(event["model_family"], "opus");
    assert_eq!(event["crew_limit_action"], "yield");
    assert_eq!(
        event["reset_at"].as_str(),
        pane.stop.resets_at_ms.and_then(rfc3339).as_deref()
    );
    assert_eq!(
        event["classified_at"].as_str(),
        pane.stop.stopped_at_ms.and_then(rfc3339).as_deref(),
        "the stop's own time, not the time of posting"
    );
}

/// A coord without the door answers 404: it holds no leases, so the stop
/// migrates as it did before the event existed.
#[tokio::test(flavor = "multi_thread")]
async fn not_found_from_old_coord_proceeds_as_today() {
    let _amb = crate::test_env::isolated_ambient();
    let coord = FakeCoord::start(404, serde_json::json!({"holds_crew_lease": true})).await;
    let (_root, dir) = account_dir();
    let pane = Pane::new(&dir, &coord);
    let flow = pane.hint().await;
    assert!(matches!(flow, HintFlow::Migrate { .. }), "{flow:?}");
    assert_eq!(coord.events().len(), 1, "the door was asked");
    assert_eq!(
        PostOutcome::NoDoor.lease(true),
        CrewLease::NotHeld,
        "a coord that predates the door holds no lease, crew or not"
    );
}

/// An outage changes nothing for a session whose record carries no crew
/// identity, on both of its shapes: a 5xx and a connection that is refused. A
/// session that does carry it waits.
#[tokio::test(flavor = "multi_thread")]
async fn transport_failure_without_crew_record_proceeds_as_today() {
    let _amb = crate::test_env::isolated_ambient();
    let (_root, dir) = account_dir();

    let coord = FakeCoord::start(503, serde_json::json!({"holds_crew_lease": true})).await;
    let pane = Pane::new(&dir, &coord);
    let flow = pane.hint().await;
    assert!(matches!(flow, HintFlow::Migrate { .. }), "{flow:?}");
    assert_eq!(coord.events().len(), 1);

    let unused = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gone = format!("http://{}", unused.local_addr().unwrap());
    drop(unused);
    std::env::set_var("COORD_HTTP_URL", &gone);
    let pane = Pane::new(&dir, &coord);
    let flow = pane.hint().await;
    assert!(matches!(flow, HintFlow::Migrate { .. }), "{flow:?}");
    assert_eq!(coord.events().len(), 1, "the second event reached nobody");

    let failed = PostOutcome::Failed("connection refused".to_string());
    assert_eq!(failed.lease(false), CrewLease::NotHeld);
    assert_eq!(failed.lease(true), CrewLease::Held);
    // A refused credential does not say the lease is free either.
    assert_eq!(PostOutcome::Refused(401).lease(false), CrewLease::NotHeld);
    assert_eq!(PostOutcome::Refused(401).lease(true), CrewLease::Held);
}

/// A parked stop comes back to the hint path; it is one stop, so coord hears of
/// it once, and the answer it got still decides. Another stop of the same
/// session is another event.
#[tokio::test(flavor = "multi_thread")]
async fn parked_stop_reentry_posts_one_event() {
    let _amb = crate::test_env::isolated_ambient();
    let coord = FakeCoord::holding(serde_json::json!(true)).await;
    let (_root, dir) = account_dir();
    let mut pane = Pane::new(&dir, &coord);
    for _ in 0..3 {
        let flow = pane.hint().await;
        assert!(
            matches!(flow, HintFlow::Done(HintEnd::Parked)),
            "a held lease is never migrated, on any pass: {flow:?}"
        );
    }
    assert_eq!(coord.events().len(), 1, "one stop, one event");
    assert_eq!(*pane.parks.lock().unwrap(), vec![ParkReason::CrewLease; 3]);
    assert_eq!(
        known_lease(&pane.record.claude_session_id),
        CrewLease::Held,
        "the answer outlives a read that fails"
    );
    assert_eq!(known_lease("another-session"), CrewLease::NotHeld);

    pane.stop.entry_uuid = uuid::Uuid::new_v4().to_string();
    pane.hint().await;
    assert_eq!(coord.events().len(), 2, "a new stop is a new event");
}

/// Coord heard nothing, so the stop is still owed: it is posted when it comes
/// back, and then not again.
#[tokio::test(flavor = "multi_thread")]
async fn an_undelivered_event_is_posted_on_reentry() {
    let _amb = crate::test_env::isolated_ambient();
    let (_root, dir) = account_dir();
    let down = FakeCoord::start(503, serde_json::json!({})).await;
    let pane = Pane::new(&dir, &down);
    pane.hint().await;
    let up = FakeCoord::holding(serde_json::json!(false)).await;
    pane.hint().await;
    pane.hint().await;
    assert_ne!(down.base, up.base);
    assert_eq!((down.events().len(), up.events().len()), (1, 1));
}

/// A stop can be read with no memory of a move since. The transcripts say where it was hit: a moved session leaves its old file.
#[test]
fn a_stop_is_this_accounts_unless_another_account_hit_it() {
    let root = tempfile::tempdir().unwrap();
    let account = |name: &str| root.path().join(name);
    let write = |name: &str, text: &str| {
        let project = account(name).join("projects").join("-work-tree");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("s1.jsonl"), text).unwrap();
    };
    let dirs = [account(".claude-here"), account(".claude-other")];
    let here = dirs[0].to_string_lossy().into_owned();
    let carried = || carried_here("s1", &here, STOP_UUID, &dirs);
    let stop_line = format!("{{\"uuid\":\"{STOP_UUID}\"}}\n");

    assert!(!carried(), "no copy anywhere else: never moved");
    write(".claude-here", &stop_line);
    assert!(!carried(), "never moved, so the stop is this account's");
    write(".claude-other", &stop_line);
    assert!(carried(), "the old account has the stop too: hit there");
    write(".claude-other", "{\"uuid\":\"earlier\"}\n");
    assert!(!carried(), "moved before the stop, which was hit here");
    write(".claude-here", "{\"uuid\":\"earlier\"}\n");
    assert!(carried(), "a stop neither file has cannot be placed");
    // A background subagent's stop is only in that subagent's own file.
    let subagents = dirs[0].join("projects/-work-tree/s1/subagents");
    std::fs::create_dir_all(&subagents).unwrap();
    std::fs::write(subagents.join("agent-1.jsonl"), &stop_line).unwrap();
    assert!(!carried(), "a subagent's stop here is this account's");
    // The other copy cannot be read as a file, so it settles nothing.
    let other = dirs[1].join("projects/-work-tree/s1/subagents/agent-1.jsonl");
    std::fs::create_dir_all(&other).unwrap();
    assert!(carried());
}

/// A migration that is rolled back leaves the stop in the other account's copy.
/// The stop was placed here before that, so an event coord never got is still
/// posted when the stop comes back.
#[tokio::test(flavor = "multi_thread")]
async fn a_rolled_back_migration_does_not_hide_an_undelivered_event() {
    let _amb = crate::test_env::isolated_ambient();
    let (root, dir) = account_dir();
    let down = FakeCoord::start(503, serde_json::json!({})).await;
    let pane = Pane::new(&dir, &down);
    let other = root.path().join(".claude-other");
    let ask = |config_dir: String| {
        let dirs = vec![PathBuf::from(&dir), other.clone()];
        let (record, stop) = (pane.record.clone(), pane.stop.clone());
        async move { report_stop(&record, &config_dir, &stop, move |_| dirs).await }
    };
    ask(dir.clone()).await;
    assert_eq!(down.events().len(), 1);

    for account in [PathBuf::from(&dir), other.clone()] {
        let project = account.join("projects").join("-work-tree");
        std::fs::create_dir_all(&project).unwrap();
        let file = format!("{}.jsonl", pane.record.claude_session_id);
        std::fs::write(
            project.join(file),
            format!("{{\"uuid\":\"{STOP_UUID}\"}}\n"),
        )
        .unwrap();
    }
    let up = FakeCoord::holding(serde_json::json!(false)).await;
    ask(other.to_string_lossy().into_owned()).await;
    assert!(
        up.events().is_empty(),
        "on the other account it was carried"
    );
    ask(dir.clone()).await;
    assert_eq!(up.events().len(), 1, "back where it was hit, it is posted");
}

/// A respawn moves a session to another account and remembers nothing of it, in
/// this same process: a fresh stop the old account's transcript has too is not
/// posted against the new one, and one hit after the move is.
#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_stop_carried_by_a_respawn_is_not_posted() {
    let _amb = crate::test_env::isolated_ambient();
    let coord = FakeCoord::holding(serde_json::json!(false)).await;
    let (root, dir) = account_dir();
    let pane = Pane::new(&dir, &coord);
    let old = root.path().join(".claude-old");
    let write = |account: &Path, uuids: &[&str]| {
        let project = account.join("projects").join("-work-tree");
        std::fs::create_dir_all(&project).unwrap();
        let text: String = uuids
            .iter()
            .map(|uuid| format!("{{\"uuid\":\"{uuid}\"}}\n"))
            .collect();
        let file = format!("{}.jsonl", pane.record.claude_session_id);
        std::fs::write(project.join(file), text).unwrap();
    };
    write(&old, &[STOP_UUID]);
    write(Path::new(&dir), &[STOP_UUID, "after-the-move"]);
    let ask = |uuid: &str| {
        let mut stop = pane.stop.clone();
        stop.entry_uuid = uuid.to_string();
        let dirs = vec![PathBuf::from(&dir), old.clone()];
        let (record, dir) = (pane.record.clone(), dir.clone());
        async move { report_stop(&record, &dir, &stop, move |_| dirs).await }
    };

    assert_eq!(ask(STOP_UUID).await, CrewLease::NotHeld);
    assert!(coord.events().is_empty(), "it was hit on the old account");
    assert_eq!(ask("after-the-move").await, CrewLease::NotHeld);
    assert_eq!(coord.events().len(), 1);
}

#[test]
fn only_an_explicit_false_reads_as_no_lease() {
    assert_eq!(
        lease_from_body(br#"{"holds_crew_lease": false}"#),
        CrewLease::NotHeld
    );
    for body in [
        &br#"{"holds_crew_lease": true}"#[..],
        br#"{"holds_crew_lease": "unknown"}"#,
        br#"{"observation_id": 1}"#,
        b"not json",
        b"",
    ] {
        assert_eq!(lease_from_body(body), CrewLease::Held, "{body:?}");
    }
}

/// A stream-json session that records its restarts, and what coord had heard
/// when each ran.
struct Child {
    subject: LaneSubject,
    coord: Arc<Mutex<Vec<serde_json::Value>>>,
    restarts: Mutex<Vec<(bool, usize)>>,
}

impl StructuredRestart for Child {
    fn still_wanted(&self) -> Result<(), String> {
        Ok(())
    }
    fn restart(&self, rotate: bool) -> Result<(), String> {
        let heard = self.coord.lock().unwrap().len();
        self.restarts.lock().unwrap().push((rotate, heard));
        Err("not in a test".into())
    }
    fn limit_subject(&self) -> Option<LaneSubject> {
        Some(self.subject.clone())
    }
}

fn exhaust(child: &Arc<Child>) {
    fail_with(child, "Claude usage limit reached");
}

fn fail_with(child: &Arc<Child>, stderr: &str) {
    report_then(
        RecoveryTarget::Structured {
            session_id: uuid::Uuid::new_v4().to_string(),
            restart: child.clone(),
        },
        qontinui_runner_lib::cli_profile::claude::ID,
        None,
        FailureSignal::Stderr(stderr.into()),
        |_| {},
    );
}

/// Coord's answer for a stop outlives the files it was placed by, and its
/// latest answer decides for a stop that is not this account's to report.
#[tokio::test(flavor = "multi_thread")]
async fn an_answered_stop_is_not_placed_again() {
    let _amb = crate::test_env::isolated_ambient();
    let coord = FakeCoord::holding(serde_json::json!(true)).await;
    let (root, dir) = account_dir();
    let pane = Pane::new(&dir, &coord);
    let own = PathBuf::from(&dir);
    let other = root.path().join(".claude-other");
    let ask = |stop: LimitStop, dirs: Vec<PathBuf>| {
        let (record, dir) = (pane.record.clone(), dir.clone());
        async move { report_stop(&record, &dir, &stop, move |_| dirs).await }
    };

    assert_eq!(
        ask(pane.stop.clone(), vec![own.clone()]).await,
        CrewLease::Held
    );
    assert_eq!(coord.events().len(), 1);

    let project = other.join("projects").join("-work-tree");
    std::fs::create_dir_all(&project).unwrap();
    let copy = project.join(format!("{}.jsonl", pane.record.claude_session_id));
    std::fs::write(&copy, format!("{{\"uuid\":\"{STOP_UUID}\"}}\n")).unwrap();
    let dirs = vec![own, other];
    assert_eq!(
        ask(pane.stop.clone(), dirs.clone()).await,
        CrewLease::Held,
        "answered already, so the other account's copy is not asked"
    );
    let mut carried = pane.stop.clone();
    carried.entry_uuid = "another-stop".to_string();
    assert_eq!(ask(carried, dirs).await, CrewLease::Held);
    assert_eq!(coord.events().len(), 1, "a carried stop is not posted");
}

/// The structured lane posts before the restart that rotates the account, and
/// does not rotate a session coord says held a lease.
#[tokio::test(flavor = "multi_thread")]
async fn a_rotating_restart_posts_first_and_a_held_lease_refuses_it() {
    let _amb = crate::test_env::isolated_ambient();
    let (_root, dir) = account_dir();
    let child = |coord: &FakeCoord| {
        Arc::new(Child {
            subject: LaneSubject {
                pane_session_id: "harness-session".to_string(),
                config_dir: dir.clone(),
                working_dir: "/work/tree".to_string(),
            },
            coord: coord.received.clone(),
            restarts: Mutex::default(),
        })
    };

    // The stop's facts come from the session's transcript.
    let transcript = session_transcript_path(Path::new(&dir), "/work/tree", "harness-session");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let stopped_at = chrono::Utc::now();
    let resets_at = stopped_at.timestamp() + 3_600;
    std::fs::write(
        &transcript,
        format!(
            "{}\n{}\n",
            serde_json::json!({"type": "assistant", "uuid": "a1",
                "timestamp": stopped_at.to_rfc3339(),
                "message": {"role": "assistant", "model": "claude-opus-5-5",
                    "content": [{"type": "text", "text": "working"}]}}),
            serde_json::json!({"type": "assistant", "uuid": STOP_UUID,
                "timestamp": stopped_at.to_rfc3339(),
                "isApiErrorMessage": true, "apiError": "usage_limit_reached",
                "quotaLimits": {"rateLimitType": "seven_day_opus", "resetsAt": resets_at},
                "message": {"role": "assistant", "model": "<synthetic>",
                    "content": [{"type": "text", "text": "You've hit your weekly limit"}]}}),
        ),
    )
    .unwrap();

    let free = FakeCoord::holding(serde_json::json!(false)).await;
    let moved = child(&free);
    exhaust(&moved);
    assert_eq!(*moved.restarts.lock().unwrap(), vec![(true, 1)]);
    assert_eq!(free.events()[0]["rate_limit_type"], "seven_day_opus");
    assert_eq!(free.events()[0]["model_family"], "opus");
    assert_eq!(
        free.events()[0]["reset_at"].as_str(),
        rfc3339(resets_at * 1_000).as_deref()
    );
    let now_ms = stopped_at.timestamp_millis();
    assert!(lane_stop(&transcript, now_ms).is_some());
    assert!(
        lane_stop(&transcript, now_ms + LANE_STOP_MAX_AGE_MS + 1_000).is_none(),
        "an old stop is not what this restart is about"
    );
    assert_eq!(free.events()[0]["pane_session_id"], "harness-session");
    assert_eq!(free.events()[0]["account_label"], ".claude-limited");

    let held = FakeCoord::holding(serde_json::json!("unknown")).await;
    let kept = child(&held);
    exhaust(&kept);
    assert_eq!(held.events().len(), 1);
    assert!(kept.restarts.lock().unwrap().is_empty());
    assert_eq!(known_lease("harness-session"), CrewLease::Held);

    // A spent billing budget rotates too, but it is no usage limit.
    let broke = child(&held);
    fail_with(&broke, "Credit balance is too low");
    assert_eq!(held.events().len(), 1, "no limit event for a billing stop");
    assert_eq!(*broke.restarts.lock().unwrap(), vec![(true, 1)]);
}
