//! The gates of a session that nobody watches. Coord takes no finish of a session
//! that has one, so the session is told while it can still act on it.

use std::time::Duration;

use serde_json::Value;

use crate::auth::TenantScope;

/// A gate of the session, and why coord says that nobody watches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unwatched {
    pub gate: String,
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Gates {
    pub unwatched: Vec<Unwatched>,
    /// Coord did not say everything: there may be more.
    pub partly: bool,
}

pub(super) type Reading = Result<Gates, String>;

pub(super) async fn read(claude_session_id: &str, tenant: TenantScope, limit: Duration) -> Reading {
    let list = format!(
        "/coord/overlord/session-obligations/{claude_session_id}?sources=gates&gates_limit=100"
    );
    gates(&super::coord::get(&list, tenant, limit).await?)
}

fn gates(answer: &Value) -> Reading {
    if answer["session_proven_in_tenant"] != true {
        return Err("coord does not know this session under this credential".into());
    }
    let list = &answer["gates"];
    let items = list["items"].as_array();
    let items = items.ok_or("coord could not read the gates of this session")?;
    Ok(Gates {
        unwatched: items.iter().filter_map(unwatched).collect(),
        partly: list["coverage"] != "read" || list["truncated"] != false,
    })
}

/// `None` also for a gate that only may be this session's.
fn unwatched(item: &Value) -> Option<Unwatched> {
    let owed = &item["owed"];
    if item["attribution"] != "proven" || owed["state"] != "unwatched" {
        return None;
    }
    let reasons = owed["reasons"].as_array().into_iter().flatten();
    let reasons: Vec<&str> = reasons.filter_map(Value::as_str).collect();
    Some(Unwatched {
        gate: item["item"]["gate_id"].as_str()?.to_string(),
        why: reasons.join("; "),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn answer(items: Value) -> Value {
        json!({
            "session_proven_in_tenant": true,
            "gates": { "coverage": "read", "truncated": false, "items": items },
        })
    }

    fn gate(id: &str, attribution: &str, state: &str) -> Value {
        json!({
            "item": { "gate_id": id }, "attribution": attribution,
            "owed": { "state": state, "reasons": ["it is muted", "nobody hears of it"] },
        })
    }

    #[test]
    fn only_a_gate_of_its_own_that_nobody_watches_counts() {
        let read = gates(&answer(json!([
            gate("g1", "proven", "watched"),
            gate("g2", "proven", "unwatched"),
            gate("g3", "uncertain", "unwatched"),
            gate("g4", "proven", "unknown"),
        ])));
        let one = Unwatched {
            gate: "g2".into(),
            why: "it is muted; nobody hears of it".into(),
        };
        let all = Gates {
            unwatched: vec![one],
            partly: false,
        };
        assert_eq!(read, Ok(all));
    }

    #[test]
    fn what_coord_did_not_read_is_not_nothing() {
        for (key, value) in [("coverage", json!("degraded")), ("truncated", json!(true))] {
            let mut partly = answer(json!([gate("g", "proven", "unwatched")]));
            partly["gates"][key] = value;
            let read = gates(&partly).unwrap();
            assert!(read.partly && read.unwatched.len() == 1);
        }
        let mut foreign = answer(json!([]));
        foreign["session_proven_in_tenant"] = json!(false);
        assert!(gates(&foreign).is_err());
        assert!(gates(&json!({ "session_proven_in_tenant": true })).is_err());
    }
}
