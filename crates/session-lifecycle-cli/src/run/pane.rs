//! One pane in one tick: join, read, assemble, C2, `decide`, and the journal
//! detail. Reads only; the one coord write is the C3 event ([`post_c3`]),
//! which today sends nothing.

use serde_json::{json, Value};
use session_lifecycle::{decide, Decision, Timestamp, Tri};

use super::c2::{fold, C2Read};
use super::{RunConfig, RunReads, Tenancy, ACT_SUPPRESSED, SHADOW_ONLY};
use crate::act::doors::Posters;
use crate::coord::joins::claude_session_in;
use crate::runner::{OpenSession, SessionRow};
use crate::verdict::{assemble, ComposerRead, DrainRead, Narrowings, SessionReads};
use crate::witness::State;

/// What one pane's evaluation produced.
#[derive(Debug, Clone)]
pub struct PaneOutcome {
    /// `None`: the terminal -> Claude join was not made.
    pub claude_session_id: Option<String>,
    /// `coord.sessions.id`, the C3 address; `None` when not joined.
    pub coord_session_id: Option<String>,
    /// The owning tenant, when one staged bearer proved it.
    pub tenant: Option<String>,
    /// Why C3 has no address (the join or tenant proof not made).
    pub c3_skip: Option<String>,
    pub decision: Decision,
    /// The decision moves the world (anything but Observe / Report).
    pub would_act: bool,
    pub unknowns: Vec<String>,
    /// The journal record's `detail`.
    pub detail: Value,
}

/// Every per-session read UNKNOWN with `reason`: a pane whose session is not
/// joined is still decided, on nothing.
pub fn unread_reads(reason: &str) -> SessionReads {
    SessionReads {
        transcript: Err(reason.to_string()),
        composer: ComposerRead {
            state: State::Unknown,
            reason: reason.to_string(),
            input: None,
            input_absent: Some(reason.to_string()),
        },
        proc: Err(reason.to_string()),
        custody: Err(reason.to_string()),
        host_caps: Err(reason.to_string()),
        extra: crate::verdict::ExtraAxes::default(),
        narrowings: Narrowings::default(),
    }
}

fn tri_str(t: &Tri) -> String {
    match t {
        Tri::True => "true".into(),
        Tri::False => "false".into(),
        Tri::Unknown(u) => format!("unknown ({}: {})", u.probe, u.reason),
    }
}

fn result_json<T: serde::Serialize>(r: &Result<T, String>) -> Value {
    match r {
        Ok(v) => json!({"state": "read", "value": v}),
        Err(e) => json!({"state": "unknown", "reason": e}),
    }
}

/// The decision as journaled (the kernel types carry no serde: their Debug
/// renderings, field by field).
pub fn decision_json(d: &Decision) -> Value {
    json!({
        "action": format!("{:?}", d.action),
        "acts": d.action.acts(),
        "rule": format!("{:?}", d.rule),
        "consumer": format!("{:?}", d.consumer),
        "reasons": d.reasons.iter().map(|r| json!({"axis": r.axis, "value": r.value})).collect::<Vec<_>>(),
        "guards": d.guards.iter().map(|g| json!({
            "id": format!("{:?}", g.id),
            "value": tri_str(&g.value),
            "note": g.note,
        })).collect::<Vec<_>>(),
        "caps": d.caps.iter().map(|c| format!("{c:?}")).collect::<Vec<_>>(),
        "notices": d.notices.iter().map(|n| format!("{n:?}")).collect::<Vec<_>>(),
        "inputs_digest": format!("{:?}", d.inputs_digest),
        "fn_version": format!("{:?}", d.fn_version),
    })
}

/// Evaluate one live pane. Never panics on a failed read: every failure is an
/// UNKNOWN reason in the outcome.
pub fn evaluate_pane(
    cfg: RunConfig,
    tick: u64,
    now_ms: i64,
    terminal_id: &str,
    open: &Result<Vec<OpenSession>, String>,
    drain: &DrainRead,
    reads: &dyn RunReads,
) -> PaneOutcome {
    let now = Timestamp(u64::try_from(now_ms).unwrap_or(0));
    let mut unknowns = Vec::new();

    // Join 1: terminal id -> Claude session id.
    let join = open
        .as_ref()
        .map_err(|e| format!("open session records unreadable: {e}"))
        .and_then(|rows| claude_session_in(rows, terminal_id));
    let claude = match &join {
        Ok(c) => Some(c.clone()),
        Err(e) => {
            unknowns.push(format!("terminal -> Claude session join not made: {e}"));
            None
        }
    };

    // Join 2: Claude session id -> coord.sessions.id (the runner row).
    let row: Option<Result<SessionRow, String>> = claude.as_deref().map(|c| reads.session_row(c));
    let coord_session_id = match &row {
        Some(Ok(r)) => match &r.coord_session_id {
            Some(id) => Some(id.clone()),
            None => {
                unknowns.push(format!(
                    "Claude session -> coord.sessions.id join not made: {}",
                    r.coord_unobserved_reason
                        .clone()
                        .unwrap_or_else(|| "coord.observed.coordSessionId is null".into())
                ));
                None
            }
        },
        Some(Err(e)) => {
            unknowns.push(format!("session row unreadable: {e}"));
            None
        }
        None => None,
    };

    // The owning tenant, and C2 under its bearer.
    let owner = claude.as_deref().map(|c| reads.owner(c));
    let tenant = match &owner {
        Some(Tenancy::Proven { tenant, .. }) => Some(tenant.clone()),
        Some(Tenancy::Unproven { tenants_tried }) => {
            unknowns.push(format!(
                "no staged tenant proves this session (tried {}): named and skipped for C2/C3",
                tenants_tried.join(", ")
            ));
            None
        }
        Some(Tenancy::Unknown { reason }) => {
            unknowns.push(format!("owning tenant UNKNOWN: {reason}"));
            None
        }
        None => None,
    };
    let c2 = match (&claude, &tenant) {
        (Some(c), Some(t)) => reads.obligations(c, t),
        (None, _) => C2Read::Unknown {
            reason: "the terminal -> Claude session join was not made".into(),
        },
        (Some(_), None) => C2Read::Unknown {
            reason: "no tenant is proven to own the session".into(),
        },
    };
    let folded = fold(&c2);
    unknowns.extend(folded.unknowns.iter().cloned());

    // The host reads, and the kernel state assembled from them alone.
    let s_reads = match &claude {
        Some(c) => reads.session(&OpenSession {
            claude_session_id: c.clone(),
            terminal_id: terminal_id.to_string(),
        }),
        None => unread_reads("the terminal -> Claude session join was not made"),
    };
    for (what, r) in [
        ("transcript", s_reads.transcript.as_ref().err()),
        ("(pid, procStart)", s_reads.proc.as_ref().err()),
        ("custody", s_reads.custody.as_ref().err()),
        ("I1 host caps", s_reads.host_caps.as_ref().err()),
    ] {
        if let Some(e) = r {
            unknowns.push(format!("{what} UNKNOWN: {e}"));
        }
    }
    if s_reads.composer.state == State::Unknown {
        unknowns.push(format!("composer UNKNOWN: {}", s_reads.composer.reason));
    }
    for (id, v) in s_reads.narrowings.each() {
        if v.is_none() {
            unknowns.push(format!(
                "{id} UNKNOWN (not evaluated on the interim host; Phases 52/54)"
            ));
        }
    }
    if let DrainRead::Unknown { reason } = drain {
        unknowns.push(format!("drain UNKNOWN: {reason}"));
    }
    let session_id = claude
        .clone()
        .unwrap_or_else(|| format!("unjoined-pane:{terminal_id}"));
    let row_ok = row.as_ref().and_then(|r| r.as_ref().ok());
    let a = assemble(&session_id, now, row_ok, &s_reads, drain);
    let decision = decide(&a.state, &folded.items, &a.dials, a.host, now);
    for g in decision
        .guards
        .iter()
        .filter(|g| matches!(g.value, Tri::Unknown(_)))
    {
        unknowns.push(format!("{:?} {}", g.id, tri_str(&g.value)));
    }

    let would_act = decision.action.acts();
    let suppressed = would_act.then_some(if cfg.act_requested {
        ACT_SUPPRESSED
    } else {
        SHADOW_ONLY
    });
    let c3_skip = match (&coord_session_id, &tenant) {
        (Some(_), Some(_)) => None,
        (None, _) => Some("no coord.sessions.id: the join was not made".to_string()),
        (Some(_), None) => Some("no tenant is proven to own the session".to_string()),
    };
    let detail = json!({
        "tick": tick,
        "act_requested": cfg.act_requested,
        "decision": decision_json(&decision),
        "would_act": would_act,
        "suppressed": suppressed,
        "reads": {
            "claude_session_id": result_json(&join),
            "coord_session_id": coord_session_id,
            "session_row": row.as_ref().map(result_json),
            "owner": owner,
            "c2": folded.summary,
            "transcript": result_json(&s_reads.transcript),
            // The composer's state and reason only: a draft's text is the
            // user's and is never journaled.
            "composer": {"state": s_reads.composer.state, "reason": s_reads.composer.reason},
            "proc": result_json(&s_reads.proc),
            "custody": match &s_reads.custody {
                Ok(c) => json!({"state": "read", "evidence": c.evidence}),
                Err(e) => json!({"state": "unknown", "reason": e}),
            },
            "host_caps": match &s_reads.host_caps {
                Ok(h) => json!({"state": "read", "value": format!("{h:?}")}),
                Err(e) => json!({"state": "unknown", "reason": e}),
            },
            "drain": drain,
        },
        "unknowns": unknowns,
    });
    PaneOutcome {
        claude_session_id: claude,
        coord_session_id,
        tenant,
        c3_skip,
        decision,
        would_act,
        unknowns,
        detail,
    }
}

/// Attempt C3 for one evaluated pane; the outcome is journaled. A pane with
/// no `coord.sessions.id` or no proven tenant posts nothing.
pub fn post_c3(out: &PaneOutcome, op_id: &str, c3: &dyn Posters) -> Value {
    if let Some(why) = &out.c3_skip {
        return json!({"posted": false, "skipped": why});
    }
    match c3.write_c3(op_id) {
        Ok(()) => json!({
            "posted": true,
            "coord_session_id": out.coord_session_id,
            "tenant": out.tenant,
        }),
        Err(r) => json!({
            "posted": false,
            "refusal": r,
            "coord_session_id": out.coord_session_id,
        }),
    }
}
