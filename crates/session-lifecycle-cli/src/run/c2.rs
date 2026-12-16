//! C2: `GET /coord/overlord/session-obligations/:claude_code_session_id`
//! (qontinui-coord `crates/coord/src/api/overlord_proof.rs`
//! `get_session_obligations`), folded into the kernel's `WorkItemView`s.
//!
//! What coord serves today is a per-artifact WATCH VERDICT
//! (`landed | watched | retired | not_watched | unknown`) per PR and gate, a
//! list of worktrees, work units and findings, and per-source `coverage`.
//! It does not serve the typed item the kernel reads (`ItemKind`, `ItemState`
//! with its owner and deadline): that is Phase 35's. So every field Phase 35
//! has not served reads UNKNOWN:
//!
//! - a PR or gate whose verdict is `landed` is `Done` (the one verdict that
//!   needs no Phase 35 field to read as terminal);
//! - every other PR or gate verdict is `ItemState::Unknown`, naming the
//!   verdict;
//! - a non-empty worktrees / work-units / findings source is one `Unknown`
//!   item each (coord serves no owed state for them);
//! - a source that is not `coverage: read`, or is truncated, and a body whose
//!   `all_tracked_sources_read` is not `true`, is an `Unknown` item: an
//!   incomplete list is never evidence that nothing is owed;
//! - an unread C2 (no join, no proven tenant, a door failure) is one
//!   `Unknown` item.
//!
//! An empty list therefore means exactly "coord read every tracked source and
//! attributed nothing to this session".

use serde::Serialize;
use serde_json::{json, Value};
use session_lifecycle::{ItemKind, ItemState, Unk, WorkItemView};

use crate::coord::credential::{is_uuid, Bearer};
use crate::coord::http::{CoordHttp, Method};

/// The C2 route's prefix; the Claude Code session id follows.
pub const C2_PATH: &str = "/coord/overlord/session-obligations/";

/// The plan phase that serves the typed work item C2 does not carry yet.
pub const ITEM_TYPE_PHASE: u32 = 35;

/// One C2 read.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum C2Read {
    Read { body: Value },
    Unknown { reason: String },
}

/// Read C2 for `claude_session_id` under `tenant`'s staged bearer. GET only.
pub fn read_obligations(
    http: &dyn CoordHttp,
    bearers: &[Bearer],
    claude_session_id: &str,
    tenant: &str,
) -> C2Read {
    let unknown = |reason: String| C2Read::Unknown { reason };
    if !is_uuid(claude_session_id) {
        return unknown(format!(
            "claude session id {claude_session_id:?} is not a uuid: C2 not read"
        ));
    }
    let Some(b) = bearers.iter().find(|b| b.tenant() == tenant) else {
        return unknown(format!("no staged bearer for the owning tenant {tenant}"));
    };
    let path = format!("{C2_PATH}{claude_session_id}");
    match http.call(Method::Get, &path, b, None) {
        Err(e) => unknown(format!("GET {path}: {e}")),
        Ok(a) if a.ok() => match a.body {
            Some(body) if body.is_object() => C2Read::Read { body },
            _ => unknown(format!(
                "GET {path} answered {} with no JSON object",
                a.status
            )),
        },
        Ok(a) if matches!(a.status, 404 | 405) && a.body.is_none() => {
            unknown(format!("door_absent: GET {path} answered {}", a.status))
        }
        Ok(a) => unknown(format!(
            "GET {path} answered HTTP {}{}",
            a.status,
            a.code().map(|c| format!(" ({c})")).unwrap_or_default()
        )),
    }
}

/// The folded C2: the items `decide` reads, the UNKNOWN reasons, and a
/// journal summary (counts and verdicts, never the bodies' prose).
#[derive(Debug, Clone)]
pub struct Folded {
    pub items: Vec<WorkItemView>,
    pub unknowns: Vec<String>,
    pub summary: Value,
}

fn unknown_item(id: String, kind: ItemKind, reason: String) -> WorkItemView {
    WorkItemView {
        id,
        kind,
        state: ItemState::Unknown(Unk::new("c2", reason.clone())),
        inside_first_verdict_hold: false,
        fact: reason,
    }
}

/// A source block is complete: `coverage: read` and not truncated.
fn complete(block: &Value) -> bool {
    block.get("coverage").and_then(Value::as_str) == Some("read")
        && block.get("truncated").and_then(Value::as_bool) != Some(true)
}

fn items_of(block: &Value) -> &[Value] {
    block
        .get("items")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The identity of a PR or gate item, for the item id.
fn item_ref(source: &str, item: &Value) -> String {
    let i = item.get("item").unwrap_or(item);
    if let Some(g) = i.get("gate_id").and_then(Value::as_str) {
        return format!("gate:{g}");
    }
    let repo = i.get("repo").and_then(Value::as_str).unwrap_or("?");
    match i.get("pr_number").and_then(Value::as_i64) {
        Some(n) => format!("pr:{repo}#{n}"),
        None => format!(
            "{source}:{repo}@{}",
            i.get("branch").and_then(Value::as_str).unwrap_or("?")
        ),
    }
}

/// Fold one C2 read into items.
pub fn fold(read: &C2Read) -> Folded {
    let body = match read {
        C2Read::Read { body } => body,
        C2Read::Unknown { reason } => {
            let why = format!("C2 not read: {reason}");
            return Folded {
                items: vec![unknown_item(
                    "c2".into(),
                    ItemKind::WorkUnitScope,
                    why.clone(),
                )],
                unknowns: vec![why],
                summary: json!({"state": "unknown", "reason": reason}),
            };
        }
    };
    let mut items = Vec::new();
    let mut unknowns = Vec::new();
    let mut verdicts = Vec::new();
    if body
        .get("all_tracked_sources_read")
        .and_then(Value::as_bool)
        != Some(true)
    {
        let why = "C2 all_tracked_sources_read is not true: the lists are not evidence of \
                   absence"
            .to_string();
        items.push(unknown_item(
            "c2:coverage".into(),
            ItemKind::WorkUnitScope,
            why.clone(),
        ));
        unknowns.push(why);
    }
    for (source, kind) in [("prs", ItemKind::PrWatch), ("gates", ItemKind::WaitGate)] {
        let block = body.get(source).unwrap_or(&Value::Null);
        if !complete(block) {
            let why = format!("C2 source {source} is not fully read (degraded or truncated)");
            items.push(unknown_item(format!("c2:{source}"), kind, why.clone()));
            unknowns.push(why);
        }
        for it in items_of(block) {
            let id = item_ref(source, it);
            let verdict = it
                .get("verdict")
                .and_then(Value::as_str)
                .unwrap_or("<none>");
            verdicts.push(json!({"id": id, "verdict": verdict}));
            if verdict == "landed" {
                items.push(WorkItemView {
                    id: id.clone(),
                    kind,
                    state: ItemState::Done,
                    inside_first_verdict_hold: false,
                    fact: format!("{id} landed (C2)"),
                });
            } else {
                let why = format!(
                    "{id}: C2 verdict {verdict}; its typed item state is not served \
                     (Phase {ITEM_TYPE_PHASE})"
                );
                items.push(unknown_item(id, kind, why.clone()));
                unknowns.push(why);
            }
        }
    }
    for (source, kind) in [
        ("work_units", ItemKind::WorkUnitScope),
        ("findings", ItemKind::Finding),
        ("worktrees", ItemKind::Custody),
    ] {
        let block = body.get(source).unwrap_or(&Value::Null);
        let n = items_of(block).len();
        if !complete(block) {
            let why = format!("C2 source {source} is not fully read (degraded or truncated)");
            items.push(unknown_item(format!("c2:{source}"), kind, why.clone()));
            unknowns.push(why);
        } else if n > 0 {
            let why = format!(
                "C2 serves {n} {source} item(s) with no owed state (Phase {ITEM_TYPE_PHASE})"
            );
            items.push(unknown_item(format!("c2:{source}"), kind, why.clone()));
            unknowns.push(why);
        }
    }
    Folded {
        summary: json!({
            "state": "read",
            "all_tracked_sources_read": body.get("all_tracked_sources_read").cloned().unwrap_or(Value::Null),
            "verdicts": verdicts,
            "items": items.len(),
        }),
        items,
        unknowns,
    }
}
