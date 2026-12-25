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
//! - any other top-level source that carries a `coverage` (today
//!   `spawned_followup`, always `not_tracked`) is an `Unknown` item: this
//!   fold does not read it, so its emptiness proves nothing;
//! - an unread C2 (no join, no proven tenant, a door failure, a gates walk
//!   past [`GATES_PAGE_BOUND`] pages) is one `Unknown` item.
//!
//! An empty list therefore means exactly "coord read every source this fold
//! knows, served no other, and attributed nothing to this session". Today's
//! coord always serves `spawned_followup: not_tracked`, so every real read
//! carries at least that `Unknown` item, and the guard clears no session,
//! until coord tracks follow-ups.

use std::collections::BTreeSet;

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

/// The most C2 pages one read takes: the first page plus the `gates`
/// continuation pages. Past it the whole read is UNKNOWN.
pub const GATES_PAGE_BOUND: usize = 10;

/// The sources [`fold`] knows how to read; any other top-level block that
/// carries a `coverage` is an UNKNOWN item.
pub const KNOWN_SOURCES: [&str; 5] = ["prs", "gates", "work_units", "findings", "worktrees"];

/// Percent-encode a query value (RFC 3986 unreserved bytes kept).
fn encode_query(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// One GET of a C2 page: the JSON object, or why not.
fn get_page(http: &dyn CoordHttp, b: &Bearer, path: &str) -> Result<Value, String> {
    match http.call(Method::Get, path, b, None) {
        Err(e) => Err(format!("GET {path}: {e}")),
        Ok(a) if a.ok() => match a.body {
            Some(body) if body.is_object() => Ok(body),
            _ => Err(format!(
                "GET {path} answered {} with no JSON object",
                a.status
            )),
        },
        Ok(a) if matches!(a.status, 404 | 405) && a.body.is_none() => {
            Err(format!("door_absent: GET {path} answered {}", a.status))
        }
        Ok(a) => Err(format!(
            "GET {path} answered HTTP {}{}",
            a.status,
            a.code().map(|c| format!(" ({c})")).unwrap_or_default()
        )),
    }
}

fn next_cursor(body: &Value) -> Option<String> {
    body.get("gates")
        .and_then(|g| g.get("next_cursor"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Read C2 for `claude_session_id` under `tenant`'s staged bearer, following
/// the `gates` source's `next_cursor` for at most [`GATES_PAGE_BOUND`] pages.
/// GET only.
///
/// A completed walk ([`walk_gates`]) is merged into the first page: every
/// distinct gate row in `gates.items`, `truncated: false`, `coverage` `read`
/// only when every page read it, and `all_tracked_sources_read` recomputed as
/// "every page's gates read AND the first page's `other_sources_read`" (the
/// first page reports `false` there only because it was truncated). A walk
/// that cannot finish or does not count out is UNKNOWN.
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
    let mut body = match get_page(http, b, &path) {
        Ok(v) => v,
        Err(e) => return unknown(e),
    };
    let Some(cursor) = next_cursor(&body) else {
        return C2Read::Read { body };
    };
    match walk_gates(http, b, &path, &mut body, cursor) {
        Ok(()) => C2Read::Read { body },
        Err(e) => unknown(format!("C2 gates walk incomplete: {e}")),
    }
}

/// The gate's id, the dedup key across pages.
fn gate_id(row: &Value) -> Option<&str> {
    row.get("item")
        .and_then(|i| i.get("gate_id"))
        .and_then(Value::as_str)
}

/// The walk's count check, as coord's own `gates_walk_count_mismatch`
/// (`overlord_proof.rs`): the distinct gates delivered must equal the first
/// page's `gates.totals` `proven + uncertain`. Unlike coord, totals that are
/// absent or unreadable are an error here (coord degrades them elsewhere).
fn count_mismatch(delivered: usize, totals: Option<&Value>) -> Option<String> {
    let Some(proven) = totals.and_then(|t| t.get("proven")).and_then(Value::as_i64) else {
        return Some("the first page serves no readable gates.totals.proven".into());
    };
    let uncertain = totals
        .and_then(|t| t.get("uncertain"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let expected = proven + uncertain;
    (i64::try_from(delivered).ok() != Some(expected)).then(|| {
        format!("the walk delivered {delivered} distinct gates but gates.totals counts {expected}")
    })
}

/// Follow the gates cursor from the first page `body`, in line with coord's
/// in-process walker (`session_obligations_complete`): rows deduped by
/// `gate_id`, stopped at [`GATES_PAGE_BOUND`] pages, on a repeated cursor, or
/// on a page that adds no new gate while a cursor remains; a finished walk's
/// distinct count must equal `gates.totals`, and the first page must be
/// `sources_scope: "all"`. Any of those failing, or a page failing, is `Err`
/// (the whole read is UNKNOWN). A page whose gates coverage is not `read`
/// leaves the merged gates `degraded`.
fn walk_gates(
    http: &dyn CoordHttp,
    b: &Bearer,
    path: &str,
    body: &mut Value,
    first_cursor: String,
) -> Result<(), String> {
    if body.get("sources_scope").and_then(Value::as_str) != Some("all") {
        return Err("the first page is not sources_scope: all".into());
    }
    let other_read = body.get("other_sources_read").and_then(Value::as_bool) == Some(true);
    let first_gates = body.get("gates").cloned().unwrap_or(Value::Null);
    let mut gates_read = first_gates.get("coverage").and_then(Value::as_str) == Some("read");
    let mut rows: Vec<Value> = items_of(&first_gates).to_vec();
    let mut seen: BTreeSet<String> = rows
        .iter()
        .filter_map(gate_id)
        .map(str::to_string)
        .collect();
    let mut cursors: BTreeSet<String> = BTreeSet::new();
    let mut cursor = first_cursor;
    let mut pages = 1usize;
    loop {
        if pages >= GATES_PAGE_BOUND {
            return Err(format!(
                "hit its bound of {GATES_PAGE_BOUND} pages with more to read"
            ));
        }
        if !cursors.insert(cursor.clone()) {
            return Err("a cursor repeated".into());
        }
        let page_path = format!(
            "{path}?sources=gates&gates_cursor={}",
            encode_query(&cursor)
        );
        let page = get_page(http, b, &page_path).map_err(|e| format!("page {}: {e}", pages + 1))?;
        pages += 1;
        let g = page.get("gates").unwrap_or(&Value::Null);
        gates_read &= g.get("coverage").and_then(Value::as_str) == Some("read");
        let before = rows.len();
        for row in items_of(g) {
            let Some(id) = gate_id(row) else {
                return Err(format!("page {pages} serves a gate row with no gate_id"));
            };
            if seen.insert(id.to_string()) {
                rows.push(row.clone());
            }
        }
        match next_cursor(&page) {
            Some(_) if rows.len() == before => {
                return Err(format!(
                    "page {pages} added no new gate while a cursor remained"
                ));
            }
            Some(c) => cursor = c,
            None => break,
        }
    }
    if let Some(e) = count_mismatch(seen.len(), first_gates.get("totals")) {
        return Err(e);
    }
    if let Some(g) = body.get_mut("gates").and_then(Value::as_object_mut) {
        g.insert("count".into(), json!(rows.len()));
        g.insert("items".into(), Value::Array(rows));
        g.insert("truncated".into(), json!(false));
        g.insert("next_cursor".into(), Value::Null);
        g.insert(
            "coverage".into(),
            json!(if gates_read { "read" } else { "degraded" }),
        );
    }
    body["all_tracked_sources_read"] = json!(gates_read && other_read);
    body["gates_pages"] = json!(pages);
    Ok(())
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
    // Any other source coord serves (today `spawned_followup`, which is
    // `not_tracked`) is not folded, so it cannot be evidence of absence.
    if let Some(obj) = body.as_object() {
        for (name, block) in obj {
            let Some(cov) = block.get("coverage") else {
                continue;
            };
            if KNOWN_SOURCES.contains(&name.as_str()) {
                continue;
            }
            let cov = cov.as_str().unwrap_or("<not a string>");
            let why = if cov == "not_tracked" {
                format!("C2 source {name} is not_tracked: coord holds no such store, so its emptiness is not evidence of absence")
            } else {
                format!("C2 source {name} (coverage {cov}) is not one this host folds")
            };
            items.push(unknown_item(
                format!("c2:{name}"),
                ItemKind::WorkUnitScope,
                why.clone(),
            ));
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
