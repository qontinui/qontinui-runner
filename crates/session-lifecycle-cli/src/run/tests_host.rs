//! The production reads' freshness (I1 re-read and credentials re-staged per
//! tick) and the C2 client's fold and paging. The runner is a loopback fake
//! HTTP server on an ephemeral port; coord is the scripted fake.

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use session_lifecycle::ItemState;

use super::c2::{fold, read_obligations, C2Read, C2_PATH, GATES_PAGE_BOUND};
use super::host::HostRunReads;
use super::tests::{clean_c2, NOW_MS, SESS, T1};
use super::{RunReads, CREDENTIAL_REFRESH_MS, TICK_INTERVAL_MS};
use crate::adapters::proc::Proc;
use crate::coord::credential::{Bearer, Staged};
use crate::coord::http::fake;
use crate::runner::{OpenSession, Runner};
use crate::verdict::drain::DRAIN_PATH;
use crate::verdict::host::HostReads;

const TERM: &str = "4ee3883d-161f-4124-ac80-6486b7b9edfd";

/// A loopback runner answering `/health` from `health` and
/// `/settings/device-info` as linux; anything else 404. One request per
/// connection.
fn fake_runner(health: Arc<Mutex<Value>>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in l.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(chunk.get(..n).unwrap_or_default()),
                }
            }
            let req = String::from_utf8_lossy(&buf);
            let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
            let (status, body) = match path.as_str() {
                "/health" => ("200 OK", health.lock().unwrap().clone()),
                "/settings/device-info" => (
                    "200 OK",
                    json!({"success": true, "data": {"platform": "linux", "deviceId": "dev-1"}}),
                ),
                _ => ("404 Not Found", json!({"error": "not found"})),
            };
            let body = body.to_string();
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    port
}

/// A `/health` whose provenance is `sha` (the allow-list's seed build is
/// `7764c4cd079b`).
fn health(sha: &str) -> Value {
    json!({"provenance": {
        "gitSha": sha,
        "treeHash": "8e6296e0692b6a15a90b8401fe905f82d73c0d71",
        "unstamped": false,
        "gitDirty": false,
        "halvesAgree": true,
        "buildId": "x",
    }})
}

fn one_bearer() -> Result<Staged, String> {
    Ok(Staged {
        bearers: vec![Bearer::new(T1, "secret-token")],
        unstaged: vec![],
        tenants_from: "bindings".into(),
        bindings_count: Some(1),
        bindings_multi: Some(false),
    })
}

fn build_listed(reads: &HostRunReads<'_>) -> bool {
    let r = reads.session(&OpenSession {
        claude_session_id: SESS.into(),
        terminal_id: TERM.into(),
    });
    r.host_caps.expect("I1 read").build_allowlisted
}

#[test]
fn a_runner_rebuilt_onto_an_unlisted_build_reads_unlisted_at_the_next_tick() {
    let state = Arc::new(Mutex::new(health("7764c4cd079b")));
    let runner = Runner::new(fake_runner(state.clone()));
    let proc = Proc::linux();
    let coord = fake::Coord::default();
    let no_staged: Result<Staged, String> = Err("unused".into());
    let host = HostReads::new(
        &runner,
        &proc,
        &coord,
        &no_staged,
        Err("not this host".into()),
        None,
    );
    let stage = one_bearer;
    let reads = HostRunReads::new(&runner, &host, &coord, &stage);

    reads.begin_tick(NOW_MS);
    assert!(build_listed(&reads), "the seed build is listed");

    // The runner is rebuilt onto a build no entry names.
    *state.lock().unwrap() = health("aaaaaaaaaaaa");
    // Inside the same tick the reading is the one this tick took...
    assert!(build_listed(&reads));
    // ...and the next tick re-reads it: no stale True.
    reads.begin_tick(NOW_MS + TICK_INTERVAL_MS);
    assert!(
        !build_listed(&reads),
        "a stale build match survived the tick"
    );
}

#[test]
fn credentials_are_restaged_after_a_401_and_after_the_refresh_interval() {
    let runner = Runner::new(1);
    let proc = Proc::linux();
    let coord = fake::Coord::default();
    coord.on(&format!("GET {DRAIN_PATH}"), 401, None);
    let no_staged: Result<Staged, String> = Err("unused".into());
    let host = HostReads::new(&runner, &proc, &coord, &no_staged, Err("x".into()), None);
    let staged = Cell::new(0);
    let stage = || {
        staged.set(staged.get() + 1);
        one_bearer()
    };
    let reads = HostRunReads::new(&runner, &host, &coord, &stage);

    let t0 = NOW_MS;
    let note = reads.begin_tick(t0).expect("the first tick stages");
    assert!(
        note.contains("first tick") && note.contains("1 tenant"),
        "{note}"
    );
    assert!(!note.contains("secret-token"), "a bearer was reported");
    assert_eq!(staged.get(), 1);

    // Due neither by age nor by a 401: no re-stage.
    assert_eq!(reads.begin_tick(t0 + TICK_INTERVAL_MS), None);
    assert_eq!(staged.get(), 1);

    // A coord read answers 401: the next tick re-stages.
    reads.drain();
    let note = reads.begin_tick(t0 + 2 * TICK_INTERVAL_MS).unwrap();
    assert!(note.contains("401"), "{note}");
    assert_eq!(staged.get(), 2);

    // The interval: not before 30 min, then yes.
    let t1 = t0 + 2 * TICK_INTERVAL_MS;
    assert_eq!(reads.begin_tick(t1 + CREDENTIAL_REFRESH_MS - 1), None);
    let note = reads.begin_tick(t1 + CREDENTIAL_REFRESH_MS).unwrap();
    assert!(note.contains("refresh interval"), "{note}");
    assert_eq!(staged.get(), 3);
}

#[test]
fn a_failed_staging_is_retried_at_the_next_tick_and_reads_unknown_meanwhile() {
    let runner = Runner::new(1);
    let proc = Proc::linux();
    let coord = fake::Coord::default();
    let no_staged: Result<Staged, String> = Err("unused".into());
    let host = HostReads::new(&runner, &proc, &coord, &no_staged, Err("x".into()), None);
    let calls = Cell::new(0);
    let stage = || -> Result<Staged, String> {
        calls.set(calls.get() + 1);
        Err("ctc: no bindings".into())
    };
    let reads = HostRunReads::new(&runner, &host, &coord, &stage);
    let note = reads.begin_tick(NOW_MS).unwrap();
    assert!(note.contains("staging failed"), "{note}");
    assert!(matches!(
        reads.drain(),
        crate::verdict::DrainRead::Unknown { .. }
    ));
    assert_eq!(coord.calls.borrow().len(), 0, "no credential, no call");
    reads.begin_tick(NOW_MS + TICK_INTERVAL_MS);
    assert_eq!(calls.get(), 2);
}

// --- C2: sources the fold does not know ---------------------------------------

#[test]
fn an_unrecognised_or_not_tracked_c2_source_is_an_unknown_item() {
    let mut b = clean_c2();
    b["spawned_followup"] = json!({"coverage": "not_tracked", "items": []});
    let f = fold(&C2Read::Read { body: b });
    assert_eq!(f.items.len(), 1, "{:?}", f.items);
    assert_eq!(f.items[0].id, "c2:spawned_followup");
    assert!(matches!(f.items[0].state, ItemState::Unknown(_)));
    assert!(f.unknowns[0].contains("not_tracked"));

    // A source coord adds tomorrow, read and empty, is still not folded.
    let mut b = clean_c2();
    b["sibling_continuations"] = json!({"coverage": "read", "items": [], "truncated": false});
    let f = fold(&C2Read::Read { body: b });
    assert_eq!(f.items.len(), 1);
    assert!(f.unknowns[0].contains("not one this host folds"));

    // A top-level value with no `coverage` (a scalar, a note) is not a source.
    let mut b = clean_c2();
    b["note"] = json!("prose");
    b["session_windows"] = json!([]);
    assert!(fold(&C2Read::Read { body: b }).items.is_empty());

    // A known source that is not_tracked is UNKNOWN as well.
    let mut b = clean_c2();
    b["findings"]["coverage"] = json!("not_tracked");
    assert_eq!(fold(&C2Read::Read { body: b }).items.len(), 1);
}

// --- C2: the gates walk -------------------------------------------------------

fn gates_page(items: Value, cursor: Option<&str>) -> Value {
    json!({"gates": {
        "coverage": "read", "items": items,
        "truncated": cursor.is_some(), "next_cursor": cursor,
    }})
}

/// A first page carrying gate `g1`, `cursor`, and `gates.totals` counting
/// `total` gates (all proven).
fn first_page(cursor: &str, total: i64) -> Value {
    let mut b = clean_c2();
    b["all_tracked_sources_read"] = json!(false);
    b["sources_scope"] = json!("all");
    b["other_sources_read"] = json!(true);
    b["gates"] = gates_page(
        json!([{"item": {"gate_id": "g1"}, "verdict": "landed"}]),
        Some(cursor),
    )["gates"]
        .clone();
    b["gates"]["totals"] = json!({"proven": total, "uncertain": 0});
    b
}

fn gate(id: &str) -> Value {
    json!({"item": {"gate_id": id}, "verdict": "landed"})
}

fn page_key(base: &str, cursor: &str) -> String {
    format!("{base}?sources=gates&gates_cursor={cursor}")
}

fn walk(first: Value, pages: &[(&str, Value)]) -> (C2Read, usize) {
    let bearers = vec![Bearer::new(T1, "tok")];
    let base = format!("GET {C2_PATH}{SESS}");
    let coord = fake::Coord::default();
    coord.on(&base, 200, Some(first));
    for (cursor, page) in pages {
        coord.on(&page_key(&base, cursor), 200, Some(page.clone()));
    }
    let r = read_obligations(&coord, &bearers, SESS, T1);
    let calls = coord.called("GET ");
    (r, calls)
}

fn unknown_with(r: &C2Read, needle: &str) {
    match r {
        C2Read::Unknown { reason } => assert!(reason.contains(needle), "{reason}"),
        o => panic!("expected UNKNOWN ({needle}), got {o:?}"),
    }
}

#[test]
fn the_gates_cursor_is_followed_deduped_and_merged() {
    let (read, calls) = walk(
        first_page("c/1+", 3),
        &[
            // Page 2 repeats g1 (deduped) and adds g2.
            (
                "c%2F1%2B",
                gates_page(json!([gate("g1"), gate("g2")]), Some("c2")),
            ),
            ("c2", gates_page(json!([gate("g3")]), None)),
        ],
    );
    let C2Read::Read { body } = &read else {
        panic!("{read:?}")
    };
    assert_eq!(body["gates_pages"], json!(3));
    assert_eq!(body["gates"]["truncated"], json!(false));
    assert_eq!(body["all_tracked_sources_read"], json!(true));
    assert_eq!(calls, 3);
    let f = fold(&read);
    let ids: Vec<&str> = f.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["gate:g1", "gate:g2", "gate:g3"]);
    assert!(f.items.iter().all(|i| matches!(i.state, ItemState::Done)));
}

#[test]
fn a_page_that_omits_a_gate_totals_counts_is_unknown() {
    // totals counts 3 gates; the walk delivers g1 and g2 only.
    let (read, _) = walk(
        first_page("c1", 3),
        &[("c1", gates_page(json!([gate("g2")]), None))],
    );
    unknown_with(&read, "gates.totals counts 3");
    // ...so the pane's C2 is an Unknown item.
    assert!(matches!(fold(&read).items[0].state, ItemState::Unknown(_)));
}

#[test]
fn missing_totals_or_a_partial_scope_is_unknown() {
    let mut first = first_page("c1", 2);
    first["gates"].as_object_mut().unwrap().remove("totals");
    let (read, _) = walk(first, &[("c1", gates_page(json!([gate("g2")]), None))]);
    unknown_with(&read, "totals");

    let mut first = first_page("c1", 2);
    first["sources_scope"] = json!("partial");
    let (read, calls) = walk(first, &[("c1", gates_page(json!([gate("g2")]), None))]);
    unknown_with(&read, "sources_scope");
    assert_eq!(calls, 1, "a partial first page is not walked");
}

#[test]
fn a_page_adding_no_new_gate_or_a_repeated_cursor_stops_the_walk_unknown() {
    let (read, calls) = walk(
        first_page("c1", 9),
        &[("c1", gates_page(json!([gate("g1")]), Some("c2")))],
    );
    unknown_with(&read, "added no new gate");
    assert_eq!(calls, 2);

    let (read, _) = walk(
        first_page("c1", 9),
        &[
            ("c1", gates_page(json!([gate("g2")]), Some("c2"))),
            ("c2", gates_page(json!([gate("g3")]), Some("c1"))),
        ],
    );
    unknown_with(&read, "cursor repeated");
}

#[test]
fn a_degraded_later_gates_page_makes_the_gates_source_unknown() {
    let mut p2 = gates_page(json!([gate("g2")]), None);
    p2["gates"]["coverage"] = json!("degraded");
    let (read, _) = walk(first_page("c1", 2), &[("c1", p2)]);
    let f = fold(&read);
    assert!(f.items.iter().any(|i| i.id == "c2:gates"), "{:?}", f.items);
    assert!(
        f.items.iter().any(|i| i.id == "c2:coverage"),
        "all_tracked_sources_read must not read true"
    );
}

#[test]
fn a_gates_walk_past_the_bound_is_unknown() {
    // Every page adds a new gate and a new cursor: only the bound stops it.
    let cursors: Vec<String> = (1..=GATES_PAGE_BOUND + 2)
        .map(|i| format!("c{i}"))
        .collect();
    let pages: Vec<(&str, Value)> = cursors
        .iter()
        .zip(cursors.iter().skip(1))
        .map(|(c, next)| {
            (
                c.as_str(),
                gates_page(json!([gate(&format!("g-{c}"))]), Some(next)),
            )
        })
        .collect();
    let (read, calls) = walk(first_page("c1", 999), &pages);
    unknown_with(&read, "bound");
    assert_eq!(calls, GATES_PAGE_BOUND);
}

#[test]
fn a_failed_gates_page_makes_the_whole_read_unknown() {
    let bearers = vec![Bearer::new(T1, "tok")];
    let base = format!("GET {C2_PATH}{SESS}");
    let coord = fake::Coord::default();
    coord.on(&base, 200, Some(first_page("c1", 2)));
    coord.on(&format!("{base}?sources=gates&gates_cursor=c1"), 400, None);
    assert!(matches!(
        read_obligations(&coord, &bearers, SESS, T1),
        C2Read::Unknown { .. }
    ));
}
