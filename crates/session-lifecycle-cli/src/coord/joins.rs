//! The id joins (plan Phase 40, Vet 2026-12-14 item 3).
//!
//! Per pane: terminal id → Claude session id (runner
//! `GET /control/sessions/info`) → two coord ids:
//!
//! - **`coord.sessions.id`**, for C3 and the at-stop verdict: runner
//!   `GET /sessions/{claude id}` `coord.observed.coordSessionId`
//!   ([`crate::runner::Runner::coord_session_id`]);
//! - **the CURRENT agent-session id**, for the lease: coord
//!   `GET /coord/session-handles/resolve?claude_session_id=`
//!   `current_agent_session_id` ([`resolve_owner`]). It is re-minted on every
//!   runner boot, so it is re-resolved on EVERY lease call (acquire and each
//!   renewal) and never cached.
//!
//! A join not made is UNKNOWN: no lease, no C3, the action refuses. The
//! session's OWNING tenant is the one whose bearer gets a 2xx from the resolve
//! door; a session no staged bearer proves is named and skipped, never leased
//! under a guess.

use serde::Serialize;

use super::credential::Bearer;
use super::http::{CoordHttp, Method};
use crate::runner::{OpenSession, Runner};

/// The runner reads the joins need, as a seam for the cells.
pub trait SessionIndex {
    /// The runner's open session records.
    fn open_sessions(&self) -> Result<Vec<OpenSession>, String>;

    /// The Claude session id the pane `terminal_id` hosts: exactly one open
    /// record must name it.
    fn claude_session_of(&self, terminal_id: &str) -> Result<String, String> {
        claude_session_in(&self.open_sessions()?, terminal_id)
    }
}

/// The Claude session id the pane `terminal_id` hosts, in an already-read
/// list of open session records: exactly one must name it.
pub fn claude_session_in(rows: &[OpenSession], terminal_id: &str) -> Result<String, String> {
    let mut hits = rows.iter().filter(|r| r.terminal_id == terminal_id);
    match (hits.next(), hits.next()) {
        (Some(r), None) => Ok(r.claude_session_id.clone()),
        (None, _) => Err(format!("no open session record names pane {terminal_id}")),
        (Some(_), Some(_)) => Err(format!(
            "more than one open session record names pane {terminal_id}"
        )),
    }
}

impl SessionIndex for Runner {
    fn open_sessions(&self) -> Result<Vec<OpenSession>, String> {
        Runner::open_sessions(self).map_err(|e| format!("GET /control/sessions/info: {e}"))
    }
}

/// Which tenant owns a Claude session, and its current agent-session id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Owner {
    Proven {
        tenant: String,
        agent_session_id: String,
    },
    /// Every staged bearer's resolve answered 404: no staged tenant owns it.
    Unproven { tenants_tried: Vec<String> },
    /// A door failed, or an owning tenant's handle names no current agent
    /// session: UNKNOWN, and nothing may be leased for it.
    Unknown { reason: String },
}

/// A Claude session id is a uuid (or a uuid-like `[A-Za-z0-9-]` word); refuse
/// anything that would change the query.
fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Resolve `claude_session_id`'s owner over each staged bearer in turn.
pub fn resolve_owner(http: &dyn CoordHttp, bearers: &[Bearer], claude_session_id: &str) -> Owner {
    if !plain_id(claude_session_id) {
        return Owner::Unknown {
            reason: format!("claude session id {claude_session_id:?} is not a plain id"),
        };
    }
    if bearers.is_empty() {
        return Owner::Unknown {
            reason: "no tenant credential is staged".into(),
        };
    }
    let path = format!("/coord/session-handles/resolve?claude_session_id={claude_session_id}");
    let mut tried = Vec::new();
    // One tenant's failure does not stop another tenant proving the session;
    // it only stops a miss from reading as "no tenant owns it".
    let mut failures = Vec::new();
    for b in bearers {
        let a = match http.call(Method::Get, &path, b, None) {
            Ok(a) => a,
            Err(e) => {
                failures.push(format!("under {}: {e}", b.tenant()));
                continue;
            }
        };
        if a.status == 404 {
            tried.push(b.tenant().to_string());
            continue;
        }
        if !a.ok() {
            let hint = if a.status == 401 && b.source().starts_with("runner") {
                " -- a runner-sourced token the library says to drop \
                 (ctc_drop_runner_token) and re-stage"
            } else {
                ""
            };
            failures.push(format!(
                "under {} answered HTTP {}{}{hint}",
                b.tenant(),
                a.status,
                a.code().map(|c| format!(" ({c})")).unwrap_or_default()
            ));
            continue;
        }
        let agent = a
            .body
            .as_ref()
            .and_then(|v| v.get("current_agent_session_id"))
            .and_then(|v| v.as_str())
            .filter(|s| plain_id(s));
        return match agent {
            Some(id) => Owner::Proven {
                tenant: b.tenant().to_string(),
                agent_session_id: id.to_string(),
            },
            None => Owner::Unknown {
                reason: format!(
                    "tenant {} owns the session's handle but it names no current agent session",
                    b.tenant()
                ),
            },
        };
    }
    if !failures.is_empty() {
        return Owner::Unknown {
            reason: format!("session-handles/resolve {}", failures.join("; ")),
        };
    }
    Owner::Unproven {
        tenants_tried: tried,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::coord::http::fake::Coord;
    use crate::runner::DoorError;

    const T1: &str = "11111111-1111-1111-1111-111111111111";
    const T2: &str = "22222222-2222-2222-2222-222222222222";
    const CS: &str = "aaaaaaaa-0000-0000-0000-000000000001";

    fn path() -> String {
        format!("GET /coord/session-handles/resolve?claude_session_id={CS}")
    }

    fn bearers() -> Vec<Bearer> {
        vec![Bearer::new(T1, "a"), Bearer::new(T2, "b")]
    }

    #[test]
    fn the_tenant_whose_bearer_gets_a_2xx_owns_the_session() {
        let c = Coord::default();
        c.on(
            &format!("{}@{T1}", path()),
            404,
            Some(json!({"error": "session handle not found"})),
        );
        c.on(
            &format!("{}@{T2}", path()),
            200,
            Some(json!({"current_agent_session_id": "bbbbbbbb-0000-0000-0000-000000000002"})),
        );
        assert_eq!(
            resolve_owner(&c, &bearers(), CS),
            Owner::Proven {
                tenant: T2.into(),
                agent_session_id: "bbbbbbbb-0000-0000-0000-000000000002".into()
            }
        );
    }

    #[test]
    fn no_bearer_proving_it_is_unproven_and_named() {
        let c = Coord::default();
        c.on(&path(), 404, None);
        assert_eq!(
            resolve_owner(&c, &bearers(), CS),
            Owner::Unproven {
                tenants_tried: vec![T1.into(), T2.into()]
            }
        );
    }

    #[test]
    fn a_failed_door_or_a_handle_without_an_agent_session_is_unknown() {
        let c = Coord::default();
        c.fail(&path(), DoorError::Transport("reset".into()));
        assert!(matches!(
            resolve_owner(&c, &bearers(), CS),
            Owner::Unknown { .. }
        ));
        let c = Coord::default();
        c.on(&path(), 503, None);
        assert!(matches!(
            resolve_owner(&c, &bearers(), CS),
            Owner::Unknown { .. }
        ));
        let c = Coord::default();
        c.on(
            &path(),
            200,
            Some(json!({"current_agent_session_id": null})),
        );
        assert!(matches!(
            resolve_owner(&c, &bearers(), CS),
            Owner::Unknown { .. }
        ));
        // No credential at all is UNKNOWN, never "unproven".
        assert!(matches!(resolve_owner(&c, &[], CS), Owner::Unknown { .. }));
    }

    #[test]
    fn one_tenants_failure_does_not_stop_another_proving_the_session() {
        let runner_b = vec![
            Bearer::new(T1, "a").with_source("runner"),
            Bearer::new(T2, "b").with_source("file"),
        ];
        let c = Coord::default();
        c.on(&format!("{}@{T1}", path()), 401, None);
        c.on(
            &format!("{}@{T2}", path()),
            200,
            Some(json!({"current_agent_session_id": "agent-2"})),
        );
        assert_eq!(
            resolve_owner(&c, &runner_b, CS),
            Owner::Proven {
                tenant: T2.into(),
                agent_session_id: "agent-2".into()
            }
        );
        // With no tenant proving it, the failure makes the miss UNKNOWN, and a
        // runner-sourced 401 names the library's re-stage.
        let c = Coord::default();
        c.on(&format!("{}@{T1}", path()), 401, None);
        c.on(&format!("{}@{T2}", path()), 404, None);
        match resolve_owner(&c, &runner_b, CS) {
            Owner::Unknown { reason } => {
                assert!(reason.contains("ctc_drop_runner_token"), "{reason}");
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn a_session_id_cannot_change_the_query() {
        let c = Coord::default();
        let o = resolve_owner(&c, &bearers(), "x&agent_session_id=y");
        assert!(matches!(o, Owner::Unknown { .. }));
        assert_eq!(c.called("GET"), 0);
    }

    struct Index(Vec<OpenSession>);
    impl SessionIndex for Index {
        fn open_sessions(&self) -> Result<Vec<OpenSession>, String> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn a_pane_joins_to_exactly_one_open_session() {
        let row = |c: &str, t: &str| OpenSession {
            claude_session_id: c.into(),
            terminal_id: t.into(),
        };
        let i = Index(vec![row("c1", "p1"), row("c2", "p2"), row("c3", "p2")]);
        assert_eq!(i.claude_session_of("p1").unwrap(), "c1");
        assert!(i.claude_session_of("p9").is_err());
        assert!(
            i.claude_session_of("p2").is_err(),
            "an ambiguous join is not made"
        );
    }
}
