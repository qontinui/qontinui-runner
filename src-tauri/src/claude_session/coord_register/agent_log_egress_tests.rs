//! What may leave on the agent-log lane ([`AgentLogEmitter`]).
//!
//! Every test drives one session's emitter through the calls its production
//! callers make, absorbs and flushes with the service's own functions, and
//! reads what arrived at a coord double. [`Lane`] does the service's part on
//! the test's own thread because the egress pins are per thread. That the
//! callers give the emitter its session is pinned as source text, in `egress`'s
//! tests. All texts and secrets here are made up.

use serde_json::Value;

use super::*;
use crate::egress::test_support::pin_for;
use crate::egress::{Flow, Level};
use crate::terminal::transcript::{parse_line_for_agent_log, AgentLogObs};
use crate::test_coord::{coord_fixture, CoordFixture, ScriptedCoord};

/// The device's default tenant.
const HOME: Uuid = Uuid::from_u128(0xA);
/// A second tenant the device is paired to.
const GUEST: Uuid = Uuid::from_u128(0xB);
const DEVICE: Uuid = Uuid::from_u128(0xD);

/// Every agent-log row is posted under this path.
const ROUTE: &str = "/agents/";

/// A paired device: the registrar its sessions are recorded in, and the coord
/// its rows are posted to.
struct Device {
    reg: AiCoordRegistrar,
    coord: ScriptedCoord,
    _stop_coord: tokio::sync::oneshot::Sender<()>,
    _outbox: tempfile::TempDir,
    // Last: it holds the env lock.
    fixture: CoordFixture,
}

/// A device whose default tenant is [`HOME`], and whose coord answers each POST
/// with the next of `answers` (the last one repeats).
fn device(answers: &[u16]) -> Device {
    let fixture = coord_fixture();
    // Named, because the env-lock guard cannot see into `coord_fixture()`. It
    // holds the lock, and restores what is removed here.
    let _ambient: &crate::test_env::IsolatedAmbient = &fixture.ambient;
    std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
    let outbox = tempfile::tempdir().expect("tempdir");
    let writer = OutboxWriter::open(outbox.path().join("outbox.jsonl")).expect("open an outbox");
    let (coord, stop_coord) = coord_double(answers);
    let device = Device {
        reg: AiCoordRegistrar::with_tenant_resolver(Arc::new(writer), DEVICE, || None),
        coord,
        _stop_coord: stop_coord,
        _outbox: outbox,
        fixture,
    };
    device.pair_by_default_to(Some(HOME));
    device
}

/// A coord double on a runtime of its own: the lane's client blocks the test's
/// thread, so the double cannot run there.
fn coord_double(answers: &[u16]) -> (ScriptedCoord, tokio::sync::oneshot::Sender<()>) {
    let answers = answers
        .iter()
        .map(|status| (*status, "{}".to_string()))
        .collect();
    let (started, coord) = std::sync::mpsc::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime for the coord double")
            .block_on(async move {
                let _ = started.send(ScriptedCoord::start(vec![(ROUTE, answers)]).await);
                let _ = stopped.await;
            });
    });
    (coord.recv().expect("the coord double starts"), stop)
}

impl Device {
    /// Make `tenant` the one the device is paired to by default. `None` unpairs
    /// the device.
    fn pair_by_default_to(&self, tenant: Option<Uuid>) {
        let file = self.fixture.ambient.dir().join("paired_user.json");
        let user = Uuid::from_u128(1);
        let written = match tenant {
            Some(default) => {
                let binding = |t: Uuid| json!({ "tenant_id": t, "user_id": user });
                let pairing = json!({
                    "user_id": user,
                    "tenant_id": default,
                    "default_tenant_id": default,
                    "bindings": [binding(HOME), binding(GUEST)],
                });
                std::fs::write(file, pairing.to_string())
            }
            None => std::fs::remove_file(file),
        };
        written.expect("write the fixture's pairing");
        assert_eq!(crate::fleet::resolve_tenant_id(), tenant, "fixture");
    }

    /// Record `tenant` as the one of the session `key`.
    fn record(&self, key: &str, tenant: Uuid) {
        let overrides = RegisterOverrides {
            decided_tenant: Some(NewSessionTenant::Stated(tenant)),
            ..RegisterOverrides::default()
        };
        self.reg
            .register_inner(key, Some(key), "a made-up session", None, overrides)
            .expect("the session registers");
        assert_eq!(self.reg.recorded_tenant(key), Some(tenant), "fixture");
    }

    /// A new session recorded under `tenant`; its key.
    fn session(&self, tenant: Uuid) -> String {
        let key = Uuid::new_v4().to_string();
        self.record(&key, tenant);
        key
    }

    /// Every row coord received, in order.
    fn received(&self) -> Vec<Value> {
        self.coord
            .bodies(ROUTE)
            .into_iter()
            .flat_map(|body| match body {
                Value::Array(rows) => rows,
                other => vec![other],
            })
            .collect()
    }
}

/// One session's lane.
struct Lane {
    service: EmitterService,
    rx: std::sync::mpsc::Receiver<EmitMsg>,
    emitter: AgentLogEmitter,
    queues: AgentQueues,
    client: Option<reqwest::blocking::Client>,
    agent_id: Uuid,
}

impl Lane {
    /// The lane the transcript watcher opens, for the transcript `key` names.
    fn of_transcript(device: &Device, key: &str) -> Self {
        let id = Uuid::parse_str(key).expect("a transcript is named by its session's id");
        Self::open(device, key, id)
    }

    /// The lane of a session the runner manages: its id is the coord row the
    /// registrar made for `key`.
    fn of_managed(device: &Device, key: &str) -> Self {
        let id = device.reg.session_id_for(key).expect("registered first");
        Self::open(device, key, id)
    }

    fn open(device: &Device, key: &str, agent_id: Uuid) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let service = EmitterService { tx };
        Self {
            emitter: handle(&service, device, key, agent_id),
            service,
            rx,
            queues: AgentQueues::new(),
            client: None,
            agent_id,
        }
    }

    /// What the transcript watcher does with an appended batch.
    fn transcript(&self, appended: &str) {
        for line in appended.split_inclusive('\n') {
            for obs in parse_line_for_agent_log(line) {
                match obs {
                    AgentLogObs::Assistant { text } => {
                        let payload = json!({ "text": text });
                        self.emitter.emit("info", "assistant", Some(payload));
                    }
                    AgentLogObs::ToolUse { tool, input } => {
                        let mut payload = json!({ "tool": tool });
                        if let Some(input) = input {
                            payload["input"] = json!(input);
                        }
                        self.emitter.emit("info", "tool_use", Some(payload));
                    }
                }
            }
        }
    }

    /// Absorb what the emitter sent, as the service does. A closed session's
    /// detached queue is put back, so one flush covers both.
    fn absorb_all(&mut self) {
        let (mut full, mut closed) = (Vec::new(), Vec::new());
        while let Ok(msg) = self.rx.try_recv() {
            absorb(&mut self.queues, msg, &mut full, &mut closed);
        }
        for (agent_id, queue) in closed {
            self.queues.entry(agent_id).or_default().extend(queue);
        }
    }

    /// Every payload waiting in memory, as text.
    fn held(&mut self) -> String {
        self.absorb_all();
        let rows = self.queues.values().flatten();
        let payloads = rows.filter_map(|row| row.payload.as_ref());
        payloads
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn flush(&mut self, device: &Device) -> Flush {
        self.absorb_all();
        flush_batch(
            &mut self.client,
            Some(&device.coord.base),
            self.agent_id,
            self.queues.entry(self.agent_id).or_default(),
        )
    }
}

/// The handle `AgentLogEmitter::start` makes for the session `key`.
fn handle(service: &EmitterService, device: &Device, key: &str, agent_id: Uuid) -> AgentLogEmitter {
    AgentLogEmitter::with_service(
        service,
        agent_id,
        Some(DEVICE),
        crate::fleet::resolve_tenant_id(),
        LogSession {
            registrar: Some(device.reg.clone()),
            key: key.to_string(),
        },
    )
}

/// One `assistant` transcript line with these content blocks.
fn assistant_line(blocks: Value) -> String {
    let record = json!({
        "type": "assistant",
        "message": { "role": "assistant", "content": blocks },
    });
    format!("{record}\n")
}

/// One transcript line holding a reply.
fn reply(text: &str) -> String {
    assistant_line(json!([{ "type": "text", "text": text }]))
}

fn as_text(rows: &[Value]) -> String {
    Value::Array(rows.to_vec()).to_string()
}

/// Each row's event and payload.
fn payloads(rows: &[Value]) -> Vec<(&str, Value)> {
    rows.iter()
        .map(|row| {
            let payload = row.get("payload").cloned().unwrap_or(Value::Null);
            (row["event"].as_str().unwrap_or_default(), payload)
        })
        .collect()
}

/// Each row's tenant stamp.
fn stamps(rows: &[Value]) -> Vec<Option<Uuid>> {
    rows.iter()
        .map(|row| Uuid::parse_str(row.get("tenant_id")?.as_str()?).ok())
        .collect()
}

/// What goes in the place of a payload that may not leave.
fn withheld(payload: Value) -> Value {
    json!({ "withheld_bytes": payload.to_string().len() })
}

// ── The switch, for each kind of line ────────────────────────────────────────

#[test]
fn a_closed_switch_keeps_a_transcripts_reply_and_tool_input_on_the_machine() {
    let device = device(&[200]);
    let _off = pin_for(Flow::TranscriptSync, HOME, Level::Off);
    let key = device.session(HOME);
    let mut lane = Lane::of_transcript(&device, &key);

    lane.transcript(&assistant_line(json!([
        { "type": "text", "text": "the reply words" },
        { "type": "tool_use", "id": "t", "name": "Bash", "input": { "command": "the input words" } },
    ])));
    assert_eq!(lane.flush(&device), Flush::Answered);

    let rows = device.received();
    assert!(!as_text(&rows).contains("words"), "text left: {rows:?}");
    let input = r#"{"command":"the input words"}"#;
    assert_eq!(
        payloads(&rows),
        vec![
            ("assistant", withheld(json!({ "text": "the reply words" }))),
            (
                "tool_use",
                withheld(json!({ "tool": "Bash", "input": input }))
            ),
        ],
        "the rows still go, with their size"
    );
}

#[test]
fn a_closed_switch_keeps_stdout_and_the_session_title_on_the_machine() {
    let device = device(&[200]);
    let _off = pin_for(Flow::TranscriptSync, HOME, Level::Off);
    let key = device.session(HOME);
    let mut lane = Lane::of_managed(&device, &key);

    let line = r#"{"type":"result","result":"the stdout words"}"#;
    lane.emitter.started("the title words");
    lane.emitter.stream_line(line);
    lane.emitter.close();
    assert_eq!(lane.flush(&device), Flush::Answered);

    let rows = device.received();
    assert!(!as_text(&rows).contains("words"), "text left: {rows:?}");
    assert_eq!(
        payloads(&rows),
        vec![
            (
                "session_started",
                withheld(json!({ "purpose": "the title words" }))
            ),
            ("stdout", withheld(json!({ "text": line }))),
            ("session_closed", Value::Null),
        ],
        "the rows still go, with their size"
    );
}

#[test]
fn the_users_own_toggle_closes_the_lane_too() {
    let device = device(&[200]);
    let _on = pin_for(Flow::TranscriptSync, HOME, Level::On);
    crate::settings::save_coord_sync_enabled(false).expect("save the user's toggle");
    let key = device.session(HOME);
    let mut lane = Lane::of_managed(&device, &key);

    lane.transcript(&reply("the reply words"));
    lane.emitter.stream_line("the stdout words");
    lane.emitter.started("the title words");
    assert_eq!(lane.flush(&device), Flush::Answered);

    let rows = device.received();
    assert!(!as_text(&rows).contains("words"), "text left: {rows:?}");
    assert_eq!(rows.len(), 3, "the rows still go, without their text");
}

/// No answer is not a yes.
#[test]
fn a_switch_without_an_answer_is_closed() {
    let device = device(&[200]);
    let key = device.session(HOME);
    let mut lane = Lane::of_transcript(&device, &key);

    lane.transcript(&reply("the reply words"));
    assert_eq!(lane.flush(&device), Flush::Answered);

    let rows = device.received();
    assert!(!as_text(&rows).contains("words"), "text left: {rows:?}");
    assert_eq!(rows.len(), 1, "the row still goes, without its text");
}

/// Only a size is taken for a size: a payload that merely names one is held
/// back like any other.
#[test]
fn a_payload_cannot_pass_for_one_that_was_held_back() {
    let device = device(&[200]);
    let _off = pin_for(Flow::TranscriptSync, HOME, Level::Off);
    let key = device.session(HOME);
    let mut lane = Lane::of_managed(&device, &key);

    let posing = [
        json!({ "withheld_bytes": 1, "text": "the hidden words" }),
        json!({ "withheld_bytes": "the hidden words" }),
        json!(["the hidden words"]),
    ];
    for payload in &posing {
        lane.emitter
            .emit("info", "assistant", Some(payload.clone()));
    }
    assert_eq!(lane.flush(&device), Flush::Answered);

    let rows = device.received();
    assert!(!as_text(&rows).contains("words"), "text left: {rows:?}");
    let sizes = posing.map(|payload| ("assistant", withheld(payload)));
    assert_eq!(payloads(&rows), sizes);
}

/// With the switch open, the rows of a session recorded for the device's default
/// tenant go as they always did, field for field, secrets aside.
#[test]
fn an_open_switch_sends_the_same_rows_as_before() {
    let device = device(&[200]);
    let _on = pin_for(Flow::TranscriptSync, HOME, Level::On);
    let key = device.session(HOME);
    let mut lane = Lane::of_managed(&device, &key);

    lane.emitter.started("the title");
    lane.emitter.stream_line(r#"{"type":"result"}"#);
    lane.emitter.stream_line("   ");
    lane.transcript(&format!(
        "{}{}",
        assistant_line(json!([
            { "type": "thinking", "thinking": "never sent" },
            { "type": "text", "text": "the reply" },
            { "type": "tool_use", "id": "a", "name": "Bash", "input": { "command": "ls" } },
            { "type": "tool_use", "id": "b", "name": "TodoWrite" },
        ])),
        reply(&"x".repeat(8 * 1024 + 100)),
    ));
    lane.emitter.close();
    assert_eq!(lane.flush(&device), Flush::Answered);

    let row = |event: &str, payload: Option<Value>| {
        let mut row = json!({
            "level": "info",
            "event": event,
            "agent_session_id": lane.agent_id,
            "device_id": DEVICE,
            "tenant_id": HOME,
        });
        if let Some(payload) = payload {
            row["payload"] = payload;
        }
        row
    };
    let input = r#"{"command":"ls"}"#;
    let cut = format!("{}…[truncated]", "x".repeat(8 * 1024));
    assert_eq!(
        device.received(),
        vec![
            row("session_started", Some(json!({ "purpose": "the title" }))),
            row("stdout", Some(json!({ "text": r#"{"type":"result"}"# }))),
            row("assistant", Some(json!({ "text": "the reply" }))),
            row("tool_use", Some(json!({ "tool": "Bash", "input": input }))),
            row("tool_use", Some(json!({ "tool": "TodoWrite" }))),
            row("assistant", Some(json!({ "text": cut }))),
            row("session_closed", None),
        ]
    );
    let path = format!("/agents/{}/log", lane.agent_id);
    assert_eq!(device.coord.paths(ROUTE), vec![path]);
}

// ── Lines already queued ─────────────────────────────────────────────────────

/// A line that was queued while the switch was open does not leave once it is
/// closed, whether or not it was offered to coord before.
#[test]
fn a_switch_closed_after_a_line_was_queued_holds_that_line_back() {
    for offered_before in [false, true] {
        let device = device(if offered_before { &[503, 200] } else { &[200] });
        let _on = pin_for(Flow::TranscriptSync, HOME, Level::On);
        let key = device.session(HOME);
        let mut lane = Lane::of_managed(&device, &key);

        lane.transcript(&reply("the reply words"));
        lane.emitter.stream_line("the stdout words");
        if offered_before {
            assert_eq!(lane.flush(&device), Flush::Answered, "the 503");
        }
        let offered = device.received().len();
        lane.absorb_all();
        let _off = pin_for(Flow::TranscriptSync, HOME, Level::Off);
        assert_eq!(lane.flush(&device), Flush::Answered, "the 200");

        let rows = device.received().split_off(offered);
        assert!(!as_text(&rows).contains("words"), "text left: {rows:?}");
        assert_eq!(rows.len(), 2, "the rows still go, without their text");
    }
}

/// Text held back once does not leave when the switch opens again, whether it
/// was held back as it was queued or as it was to be sent.
#[test]
fn a_line_held_back_once_stays_held_back() {
    let device = device(&[503, 200]);
    let _on = pin_for(Flow::TranscriptSync, HOME, Level::On);
    let key = device.session(HOME);
    let mut lane = Lane::of_transcript(&device, &key);

    lane.transcript(&reply("the first words"));
    lane.absorb_all();
    {
        let _off = pin_for(Flow::TranscriptSync, HOME, Level::Off);
        lane.transcript(&reply("the next words"));
        assert_eq!(lane.flush(&device), Flush::Answered, "the 503");
    }
    assert!(!lane.held().contains("words"), "held: {}", lane.held());
    assert_eq!(lane.flush(&device), Flush::Answered, "the 200");

    let rows = device.received();
    assert!(!as_text(&rows).contains("words"), "text left: {rows:?}");
    let first = withheld(json!({ "text": "the first words" }));
    let next = withheld(json!({ "text": "the next words" }));
    let both = [("assistant", first), ("assistant", next)];
    assert_eq!(
        payloads(&rows),
        [both.clone(), both].concat(),
        "both rows, offered twice, with the same size each time"
    );
}

// ── Whose session it is ──────────────────────────────────────────────────────

/// Every row goes under the device's default tenant. A session of another one
/// has no row there, and a session of any has none while the device has no
/// default tenant, whatever the switches say.
#[test]
fn a_session_of_another_tenant_sends_nothing() {
    for (default, of_session) in [(Some(HOME), GUEST), (None, HOME)] {
        let device = device(&[200]);
        device.pair_by_default_to(default);
        let _home = pin_for(Flow::TranscriptSync, HOME, Level::On);
        let _guest = pin_for(Flow::TranscriptSync, GUEST, Level::On);
        let key = device.session(of_session);
        let mut lane = Lane::of_managed(&device, &key);

        lane.emitter.started("the title words");
        lane.emitter.stream_line("the stdout words");
        lane.transcript(&reply("the reply words"));
        lane.emitter.close();
        assert_eq!(lane.flush(&device), Flush::Skipped);
        assert_eq!(device.coord.hits(ROUTE), 0, "a request was made");
    }
}

#[test]
fn a_session_recorded_for_another_tenant_since_sends_nothing() {
    let device = device(&[200]);
    let _home = pin_for(Flow::TranscriptSync, HOME, Level::On);
    let _guest = pin_for(Flow::TranscriptSync, GUEST, Level::On);
    let key = device.session(HOME);
    let mut lane = Lane::of_transcript(&device, &key);

    lane.transcript(&reply("the home words"));
    lane.absorb_all();
    device.reg.close_session(&key);
    device.record(&key, GUEST);
    assert_eq!(lane.flush(&device), Flush::Skipped);
    assert!(lane.held().is_empty(), "held: {}", lane.held());
    assert_eq!(device.coord.hits(ROUTE), 0, "a request was made");
}

/// A transcript's lane opens before its session is recorded. What was queued
/// until then stays held back; what comes after goes.
#[test]
fn a_session_sends_no_text_until_its_tenant_is_recorded() {
    let device = device(&[200]);
    let _home = pin_for(Flow::TranscriptSync, HOME, Level::On);
    let key = Uuid::new_v4().to_string();
    let mut lane = Lane::of_transcript(&device, &key);

    lane.transcript(&reply("the reply words"));
    lane.absorb_all();
    device.record(&key, HOME);
    assert_eq!(lane.flush(&device), Flush::Answered);

    lane.transcript(&reply("the next reply"));
    assert_eq!(lane.flush(&device), Flush::Answered);

    let next = json!({ "text": "the next reply" });
    assert_eq!(
        payloads(&device.received()),
        [
            ("assistant", withheld(json!({ "text": "the reply words" }))),
            ("assistant", next),
        ]
    );
}

/// Nothing recorded and no default tenant are not a match.
#[test]
fn an_unrecorded_session_on_an_unpaired_device_sends_no_text() {
    let device = device(&[200]);
    device.pair_by_default_to(None);
    let _home = pin_for(Flow::TranscriptSync, HOME, Level::On);
    let key = Uuid::new_v4().to_string();
    let mut lane = Lane::of_transcript(&device, &key);

    lane.transcript(&reply("the reply words"));
    assert_eq!(lane.flush(&device), Flush::Answered);

    let words = json!({ "text": "the reply words" });
    assert_eq!(
        payloads(&device.received()),
        [("assistant", withheld(words))]
    );
}

/// A session can lose its tenant while it runs: its pane gets a new row, and
/// that row's tenant is not known. What was queued before does not go as text.
#[test]
fn a_session_held_for_no_tenant_since_sends_no_text() {
    let device = device(&[200]);
    let _home = pin_for(Flow::TranscriptSync, HOME, Level::On);
    let key = device.session(HOME);
    let mut lane = Lane::of_transcript(&device, &key);

    lane.transcript(&reply("the reply words"));
    lane.absorb_all();
    device
        .reg
        .on_terminal_coord_bind(&key, "a pane", Uuid::new_v4());
    assert!(device.reg.session_id_for(&key).is_some(), "fixture");
    assert_eq!(device.reg.recorded_tenant(&key), None, "fixture");
    assert_eq!(lane.flush(&device), Flush::Answered);

    let words = json!({ "text": "the reply words" });
    assert_eq!(
        payloads(&device.received()),
        [("assistant", withheld(words))]
    );
}

/// The registrar forgets a session as it ends, often before its last lines are
/// sent. They go, if its tenant's switch is still open.
#[test]
fn the_last_lines_of_an_ended_session_follow_its_tenants_switch() {
    for level in [Level::On, Level::Off] {
        let device = device(&[200]);
        let _on = pin_for(Flow::TranscriptSync, HOME, Level::On);
        let key = device.session(HOME);
        let mut lane = Lane::of_transcript(&device, &key);

        lane.transcript(&reply("the last words"));
        lane.absorb_all();
        device.reg.close_session(&key);
        assert_eq!(device.reg.recorded_tenant(&key), None, "fixture");
        let _now = pin_for(Flow::TranscriptSync, HOME, level);
        assert_eq!(lane.flush(&device), Flush::Answered);

        let whole = json!({ "text": "the last words" });
        let expected = match level {
            Level::On => whole,
            Level::Off => withheld(whole),
        };
        assert_eq!(payloads(&device.received()), [("assistant", expected)]);
    }
}

/// The device's default tenant can change between two handles of one session.
/// Rows of two tenants never share a request.
#[test]
fn rows_under_two_tenants_go_in_two_requests() {
    let device = device(&[200]);
    let key = Uuid::new_v4().to_string();
    let mut lane = Lane::of_transcript(&device, &key);

    lane.transcript(&reply("the first words"));
    device.pair_by_default_to(Some(GUEST));
    lane.emitter = handle(&lane.service, &device, &key, lane.agent_id);
    lane.transcript(&reply("the next words"));

    assert_eq!(lane.flush(&device), Flush::Answered);
    assert_eq!(stamps(&device.received()), vec![Some(HOME)]);
    assert_eq!(lane.flush(&device), Flush::Answered);
    assert_eq!(stamps(&device.received()), vec![Some(HOME), Some(GUEST)]);
}

// ── Secrets ──────────────────────────────────────────────────────────────────

/// The first segment of [`fake_jwt`].
fn fake_jwt_head() -> String {
    format!("eyJ{}", "h".repeat(20))
}

/// A made-up token in a JWT's shape, assembled so no scanner reads one here.
fn fake_jwt() -> String {
    format!("{}.{}.{}", fake_jwt_head(), "p".repeat(60), "s".repeat(43))
}

#[test]
fn a_planted_secret_never_reaches_the_queue() {
    let device = device(&[200]);
    let _on = pin_for(Flow::TranscriptSync, HOME, Level::On);
    let key = device.session(HOME);
    let mut lane = Lane::of_managed(&device, &key);

    let jwt = fake_jwt();
    let password = format!("made-{}", "up-password");
    let line = json!({ "type": "result", "result": format!("Authorization: Bearer {jwt}") });
    lane.emitter.started(&format!("the title token={password}"));
    lane.emitter.stream_line(&line.to_string());
    lane.transcript(&assistant_line(json!([
        { "type": "text", "text": format!("the reply holds {jwt} in prose") },
        { "type": "tool_use", "id": "t", "name": "Bash",
          "input": { "command": "login", "password": password } },
    ])));

    let held = lane.held();
    assert!(!held.contains(&jwt), "queued: {held}");
    assert!(!held.contains(&password), "queued: {held}");
    for kept in ["the title", "the reply holds", "in prose", "login"] {
        assert!(held.contains(kept), "{kept:?} should still go: {held}");
    }
}

/// A secret that straddles the cut is masked whole, before the cut: cut first,
/// its remainder would no longer look like a secret.
#[test]
fn a_secret_across_the_cut_is_masked_before_it() {
    let device = device(&[200]);
    let _on = pin_for(Flow::TranscriptSync, HOME, Level::On);
    let key = device.session(HOME);
    let mut lane = Lane::of_transcript(&device, &key);

    // The cut falls in the token's second segment.
    let before = "word ".repeat((8 * 1024 - 60) / 5);
    let text = format!("{before}{} {}", fake_jwt(), "after ".repeat(100));
    lane.transcript(&reply(&text));

    let held = lane.held();
    assert!(
        !held.contains(&fake_jwt_head()),
        "the token's head was queued"
    );
    assert!(held.contains("…[truncated]"), "the text is still cut");
}
