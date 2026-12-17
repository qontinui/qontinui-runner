use serde_json::json;

use super::*;
use crate::coord::http::fake::Coord;
use crate::runner::OpenSession;

const T1: &str = "11111111-1111-1111-1111-111111111111";
const T2: &str = "22222222-2222-2222-2222-222222222222";
const C1: &str = "aaaaaaaa-0000-0000-0000-000000000001";
const C2: &str = "aaaaaaaa-0000-0000-0000-000000000002";
const A1: &str = "bbbbbbbb-0000-0000-0000-000000000001";
const A1_NEXT_BOOT: &str = "bbbbbbbb-0000-0000-0000-0000000000f1";
const LEASES: &str = "POST /coord/session-messages/leases";

struct Index(Vec<OpenSession>);
impl SessionIndex for Index {
    fn open_sessions(&self) -> Result<Vec<OpenSession>, String> {
        Ok(self.0.clone())
    }
}

fn index() -> Index {
    Index(vec![
        OpenSession {
            claude_session_id: C1.into(),
            terminal_id: "pane-1".into(),
        },
        OpenSession {
            claude_session_id: C2.into(),
            terminal_id: "pane-2".into(),
        },
    ])
}

fn staged() -> Staged {
    Staged {
        bearers: vec![Bearer::new(T1, "a"), Bearer::new(T2, "b")],
        unstaged: Vec::new(),
        tenants_from: "--tenant".into(),
        ..Staged::default()
    }
}

fn resolve(c: &str) -> String {
    format!("GET /coord/session-handles/resolve?claude_session_id={c}")
}

/// C1 is owned by T1 with agent session `agent`.
fn owned(coord: &Coord, agent: &str) {
    coord.on(
        &format!("{}@{T1}", resolve(C1)),
        200,
        Some(json!({"current_agent_session_id": agent})),
    );
}

fn held(id: &str, renewed: bool) -> Option<serde_json::Value> {
    Some(
        json!({"lease_id": id, "scope": "session", "holder": "device:x:op", "expires_at": "2026-12-15T12:00:00Z", "renewed": renewed}),
    )
}

fn clock() -> i64 {
    1_000
}

#[test]
fn a_200_grants_for_the_pane_until_a_margin_before_coords_expiry() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 200, held("L1", false));
    let idx = index();
    let lease = CoordLease::new(&coord, &idx, || Ok(staged())).with_clock(clock);
    let g = lease.acquire("pane-1", "exit-1-2").unwrap();
    assert_eq!(g.lease_id(), "L1");
    assert_eq!(g.terminal_id(), "pane-1");
    assert_eq!(g.expires_at_unix(), 1_000 + 600 - 5);
    let calls = coord.calls.borrow();
    let (_, tenant, body) = calls.iter().find(|(k, _, _)| k == LEASES).unwrap();
    assert_eq!(tenant, T1, "the lease is taken under the owning tenant");
    assert_eq!(
        body.as_ref().unwrap(),
        &json!({"scope": "session", "session_id": A1, "label": "exit-1-2", "ttl_secs": 600})
    );
}

#[test]
fn a_renewal_re_resolves_the_agent_session_id_and_a_new_row_is_a_gap() {
    let coord = Coord::default();
    // The runner restarted between the two calls: a new agent session id.
    let key = format!("{}@{T1}", resolve(C1));
    coord.on(&key, 200, Some(json!({"current_agent_session_id": A1})));
    coord.on(
        &key,
        200,
        Some(json!({"current_agent_session_id": A1_NEXT_BOOT})),
    );
    // A new agent session holds no row under the label: coord makes one.
    coord.on(LEASES, 200, held("L1", false));
    coord.on(LEASES, 200, held("L2", false));
    let idx = Index(vec![OpenSession {
        claude_session_id: C1.into(),
        terminal_id: "pane-1".into(),
    }]);
    let s = staged();
    let first = restart_lease(LeaseOp::Take, "p1", &coord, &idx, Ok(&s), 0);
    let second = restart_lease(LeaseOp::Renew, "p1", &coord, &idx, Ok(&s), 0);
    assert_eq!(first.exit_code, 0);
    assert_eq!(second.exit_code, 5, "a renew that made a new row is a gap");
    let ids: Vec<String> = coord
        .calls
        .borrow()
        .iter()
        .filter(|(k, _, _)| k == LEASES)
        .map(|(_, _, b)| {
            b.as_ref().unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(ids, vec![A1.to_string(), A1_NEXT_BOOT.to_string()]);
    assert!(matches!(
        &second.sessions[0].outcome,
        SessionOutcome::NotHeld { lease_id, .. } if lease_id == "L2"
    ));
}

#[test]
fn a_renew_coord_answers_renewed_is_leased_and_exits_0() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 200, held("L1", true));
    let idx = Index(vec![OpenSession {
        claude_session_id: C1.into(),
        terminal_id: "pane-1".into(),
    }]);
    let s = staged();
    let r = restart_lease(LeaseOp::Renew, "p1", &coord, &idx, Ok(&s), 1_000);
    assert_eq!(r.exit_code, 0, "{r:?}");
    assert_eq!(
        r.sessions[0].outcome,
        SessionOutcome::Leased {
            lease_id: "L1".into(),
            renewed: true,
            covers_until_unix: 1_000 + 600 - 5,
        }
    );
}

#[test]
fn a_release_that_finds_no_row_deletes_its_probe_and_exits_5() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 200, held("L7", false));
    coord.on(
        "DELETE /coord/session-messages/leases/L7",
        200,
        Some(json!({"released": true})),
    );
    let idx = Index(vec![OpenSession {
        claude_session_id: C1.into(),
        terminal_id: "pane-1".into(),
    }]);
    let s = staged();
    let r = restart_lease(LeaseOp::Release, "p", &coord, &idx, Ok(&s), 0);
    assert_eq!(r.exit_code, 5, "{r:?}");
    assert!(matches!(
        &r.sessions[0].outcome,
        SessionOutcome::NotHeld { .. }
    ));
    assert_eq!(coord.called("DELETE /coord/session-messages/leases/L7"), 1);
}

#[test]
fn coords_served_expiry_caps_the_grant() {
    let coord = Coord::default();
    owned(&coord, A1);
    // 2026-12-15T12:00:00Z is 1_797_336_000.
    coord.on(LEASES, 200, held("L1", false));
    let idx = index();
    let lease = CoordLease::new(&coord, &idx, || Ok(staged())).with_clock(|| 1_797_335_900);
    let g = lease.acquire("pane-1", "op").unwrap();
    assert_eq!(g.expires_at_unix(), 1_797_336_000 - 5);
}

#[test]
fn an_unreadable_expiry_or_a_dot_lease_id_is_no_grant() {
    for body in [
        json!({"lease_id": "L1", "expires_at": "tomorrow", "renewed": false}),
        json!({"lease_id": "..", "expires_at": "2026-12-15T12:00:00Z", "renewed": false}),
    ] {
        let coord = Coord::default();
        owned(&coord, A1);
        coord.on(LEASES, 200, Some(body));
        let idx = index();
        let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
        let r = lease.acquire("pane-1", "op").unwrap_err();
        assert!(r.reason.starts_with("lease_unknown"), "{}", r.reason);
    }
    let coord = Coord::default();
    assert!(release_session_lease(&coord, &Bearer::new(T1, "a"), "..").is_err());
    assert!(coord.calls.borrow().is_empty());
}

#[test]
fn rfc3339_reads_utc_offsets_and_fractions_and_refuses_the_rest() {
    assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        parse_rfc3339_unix("2026-12-15T12:00:00Z"),
        Some(1_797_336_000)
    );
    assert_eq!(
        parse_rfc3339_unix("2026-12-15T12:00:00.123456Z"),
        Some(1_797_336_000)
    );
    assert_eq!(
        parse_rfc3339_unix("2026-12-15T13:00:00+01:00"),
        Some(1_797_336_000)
    );
    assert_eq!(
        parse_rfc3339_unix("2000-02-29T00:00:00Z"),
        Some(951_782_400)
    );
    for bad in [
        "",
        "2026-12-15",
        "2026-12-15T12:00:00",
        "2026-13-15T12:00:00Z",
        "2026-12-15T12:00:00.Z",
        "2026-12-15T12:00:00+0100",
        "2026-12-15T12:00:00Zjunk",
    ] {
        assert_eq!(parse_rfc3339_unix(bad), None, "{bad}");
    }
}

#[test]
fn a_claude_keyed_lease_joins_without_an_open_pane_record() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 200, held("L1", false));
    // Revive's session is not live: the runner has no open record for it.
    let idx = Index(Vec::new());
    let lease = CoordLease::new(&coord, &idx, || Ok(staged())).keyed_by_claude_session();
    let g = lease.acquire(C1, "revive-1").unwrap();
    assert_eq!(g.terminal_id(), C1);
    // The pane-keyed default refuses the same call: no record names it.
    let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
    assert!(lease.acquire(C1, "revive-1").is_err());
}

#[test]
fn a_404_with_coords_body_is_not_leasable_and_without_one_is_door_absent() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 404, Some(json!({"error": "session not found"})));
    let idx = index();
    let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
    let r = lease.acquire("pane-1", "op").unwrap_err();
    assert!(!r.door_absent);
    assert!(r.reason.starts_with("lease_not_leasable"), "{}", r.reason);

    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 404, None);
    let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
    let r = lease.acquire("pane-1", "op").unwrap_err();
    assert!(r.door_absent, "{}", r.reason);
    assert_eq!(r.built_by_phase, Some(26));

    // A JSON 404 that is not coord's "not found" (a gateway's) is neither.
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 404, Some(json!({"message": "no route"})));
    let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
    let r = lease.acquire("pane-1", "op").unwrap_err();
    assert!(!r.door_absent);
    assert!(r.reason.starts_with("lease_unknown"), "{}", r.reason);

    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(
        LEASES,
        503,
        Some(json!({"code": "lease_store_unprovisioned"})),
    );
    let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
    assert!(lease.acquire("pane-1", "op").unwrap_err().door_absent);
}

#[test]
fn a_403_anonymous_refuses_and_is_not_door_absent() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(
        LEASES,
        403,
        Some(json!({"code": "bootstrap_credential_scope", "error": "anonymous"})),
    );
    let idx = index();
    let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
    let r = lease.acquire("pane-1", "op").unwrap_err();
    assert!(!r.door_absent);
    assert!(r.reason.contains("anonymous"), "{}", r.reason);
    assert_eq!(
        read_acquire(&Answer {
            status: 403,
            body: Some(json!({"code": "bootstrap_credential_scope"}))
        }),
        LeaseAnswer::Anonymous
    );
}

#[test]
fn a_200_without_a_lease_id_is_no_grant() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 200, Some(json!({"renewed": false})));
    let idx = index();
    let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
    assert!(lease.acquire("pane-1", "op").is_err());
}

#[test]
fn no_join_or_no_credential_refuses_before_any_lease_post() {
    let coord = Coord::default();
    let idx = index();
    let lease = CoordLease::new(&coord, &idx, || Err("bindings UNKNOWN".into()));
    let r = lease.acquire("pane-1", "op").unwrap_err();
    assert!(r.reason.contains("credentials"), "{}", r.reason);
    // A pane no open record names.
    let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
    assert!(lease
        .acquire("pane-9", "op")
        .unwrap_err()
        .reason
        .contains("join"));
    // An owner no tenant proves.
    coord.on(&resolve(C1), 404, None);
    assert!(lease
        .acquire("pane-1", "op")
        .unwrap_err()
        .reason
        .contains("no staged tenant"));
    assert_eq!(coord.called(LEASES), 0);
}

#[test]
fn the_stager_runs_once_and_only_when_a_lease_is_asked_for() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 200, held("L1", false));
    let idx = index();
    coord.on(
        "DELETE /coord/session-messages/leases/L1",
        200,
        Some(json!({"released": true})),
    );
    let runs = std::cell::Cell::new(0);
    let lease = CoordLease::new(&coord, &idx, || {
        runs.set(runs.get() + 1);
        Ok(staged())
    });
    assert_eq!(runs.get(), 0);
    let g1 = lease.acquire("pane-1", "a").unwrap();
    let g2 = lease.acquire("pane-1", "b").unwrap();
    assert_eq!(runs.get(), 1);
    lease.release(g1);
    lease.release(g2);
}

#[test]
fn release_deletes_under_the_tenant_that_took_it_and_reports_a_failure() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 200, held("L1", false));
    coord.on(
        "DELETE /coord/session-messages/leases/L1",
        200,
        Some(json!({"released": true})),
    );
    let idx = index();
    let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
    let g = lease.acquire("pane-1", "op").unwrap();
    lease.release(g);
    assert!(lease.release_failures.borrow().is_empty());
    let calls = coord.calls.borrow();
    let del = calls
        .iter()
        .find(|(k, _, _)| k.starts_with("DELETE"))
        .unwrap();
    assert_eq!(del.1, T1);
    drop(calls);

    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(LEASES, 200, held("L2", false));
    coord.on(
        "DELETE /coord/session-messages/leases/L2",
        404,
        Some(json!({"error": "lease not found"})),
    );
    let lease = CoordLease::new(&coord, &idx, || Ok(staged()));
    let g = lease.acquire("pane-1", "op").unwrap();
    lease.release(g);
    assert_eq!(lease.release_failures.borrow().len(), 1);
}

#[test]
fn restart_lease_exits_0_when_every_session_is_leased() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(
        &format!("{}@{T2}", resolve(C2)),
        200,
        Some(json!({"current_agent_session_id": A1})),
    );
    coord.on(&resolve(C2), 404, None);
    coord.on(&format!("{}@{T1}", resolve(C2)), 404, None);
    coord.on(LEASES, 200, held("L", false));
    let s = staged();
    let r = restart_lease(LeaseOp::Take, "prep-1", &coord, &index(), Ok(&s), 10);
    assert_eq!(r.exit_code, 0, "{r:?}");
    assert_eq!(r.label, "restart-prep-1");
    assert_eq!(r.sessions.len(), 2);
    let tenants: Vec<&str> = coord
        .calls
        .borrow()
        .iter()
        .filter(|(k, _, _)| k == LEASES)
        .map(|(_, t, _)| if t == T1 { "t1" } else { "t2" })
        .collect();
    assert_eq!(
        tenants,
        vec!["t1", "t2"],
        "each under its own owning tenant"
    );
}

#[test]
fn restart_lease_lists_an_unproven_session_and_exits_3() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(&format!("{}@{T1}", resolve(C2)), 404, None);
    coord.on(&format!("{}@{T2}", resolve(C2)), 404, None);
    coord.on(LEASES, 200, held("L", false));
    let s = staged();
    let r = restart_lease(LeaseOp::Take, "p", &coord, &index(), Ok(&s), 0);
    assert_eq!(r.exit_code, 3);
    assert_eq!(r.sessions[1].outcome, SessionOutcome::Unproven);
    assert_eq!(
        coord.called(LEASES),
        1,
        "the unproven session is not leased"
    );
}

#[test]
fn restart_lease_exits_5_on_a_door_failure_and_it_outranks_unproven() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(&resolve(C2), 404, None);
    coord.on(LEASES, 500, None);
    let s = staged();
    let r = restart_lease(LeaseOp::Take, "p", &coord, &index(), Ok(&s), 0);
    assert_eq!(r.exit_code, 5);
    // Unreadable credentials or session list is a door failure, not "no sessions".
    let r = restart_lease(
        LeaseOp::Take,
        "p",
        &coord,
        &index(),
        Err("bindings UNKNOWN".into()),
        0,
    );
    assert_eq!(r.exit_code, 5);
    assert!(r.sessions.is_empty());
    struct Broken;
    impl SessionIndex for Broken {
        fn open_sessions(&self) -> Result<Vec<OpenSession>, String> {
            Err("sessions/info: http 503".into())
        }
    }
    let r = restart_lease(LeaseOp::Take, "p", &coord, &Broken, Ok(&s), 0);
    assert_eq!(r.exit_code, 5);
}

#[test]
fn restart_release_takes_the_row_for_a_second_then_deletes_it() {
    let coord = Coord::default();
    owned(&coord, A1);
    coord.on(&resolve(C2), 404, None);
    coord.on(LEASES, 200, held("L9", true));
    coord.on(
        "DELETE /coord/session-messages/leases/L9",
        200,
        Some(json!({"released": true})),
    );
    let s = staged();
    let idx = Index(vec![OpenSession {
        claude_session_id: C1.into(),
        terminal_id: "pane-1".into(),
    }]);
    let r = restart_lease(LeaseOp::Release, "p", &coord, &idx, Ok(&s), 0);
    assert_eq!(r.exit_code, 0, "{r:?}");
    assert_eq!(
        r.sessions[0].outcome,
        SessionOutcome::Released {
            lease_id: "L9".into()
        }
    );
    let calls = coord.calls.borrow();
    let post = calls.iter().find(|(k, _, _)| k == LEASES).unwrap();
    assert_eq!(post.2.as_ref().unwrap()["ttl_secs"], 1);
}

#[test]
fn a_prepare_id_that_is_not_a_label_is_refused_before_any_call() {
    let coord = Coord::default();
    let s = staged();
    for bad in ["", "a:b", "x y", &"p".repeat(57)] {
        let r = restart_lease(LeaseOp::Take, bad, &coord, &index(), Ok(&s), 0);
        assert_eq!(r.exit_code, 5, "{bad}");
    }
    assert!(coord.calls.borrow().is_empty());
    assert!(restart_label(&"p".repeat(56)).is_ok());
}
