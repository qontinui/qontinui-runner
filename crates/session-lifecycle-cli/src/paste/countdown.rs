//! The usage-limit countdown rule: a port of the P axis of E-LM1's
//! `elm1_replay.py` (`events_of`, `p_axis`), the instrument E-PT1 copied
//! unchanged for its `countdown` conjunct. Content-free: prose fields are
//! matched against a fixed notice vocabulary and never kept.

use serde_json::Value;

use super::iso::iso_ms;

const LIMIT_ERRORS: &[&str] = &["rate_limit"];
const AUTH_ERRORS: &[&str] = &[
    "authentication_failed",
    "oauth_org_not_allowed",
    "account_on_hold",
    "verification_required",
    "billing_error",
];

const FIFTEEN_MIN_MS: i64 = 15 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ev {
    Instance(i64),
    Reply(i64),
    Prompt(i64),
    Armed(i64),
    Fired(i64),
    Cancelled(i64),
    Error {
        t: i64,
        error: String,
        resets_at_ms: Option<i64>,
        notice_only: bool,
    },
}

impl Ev {
    fn t(&self) -> i64 {
        match self {
            Ev::Instance(t)
            | Ev::Reply(t)
            | Ev::Prompt(t)
            | Ev::Armed(t)
            | Ev::Fired(t)
            | Ev::Cancelled(t) => *t,
            Ev::Error { t, .. } => *t,
        }
    }
}

/// `ARMED_RE.search`: the optional prefix cannot change whether the rest is
/// present, so the search reduces to the two literal tails.
fn is_armed_notice(c: &str) -> bool {
    ["Continuing automatically ", "continuing automatically "]
        .iter()
        .any(|p| {
            c.match_indices(p).any(|(i, _)| {
                let tail = c.get(i + p.len()..).unwrap_or("");
                tail.starts_with("at ") || tail.starts_with("in ")
            })
        })
}

/// The ordered event list of one transcript, as of `cutoff_ms`.
pub fn events_of(text: &str, cutoff_ms: i64) -> Vec<Ev> {
    let mut ev = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(r) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let t = r.get("timestamp").and_then(Value::as_str).and_then(iso_ms);
        if let Some(t) = t {
            if t > cutoff_ms {
                continue;
            }
        }
        let typ = r.get("type").and_then(Value::as_str);
        if typ == Some("cost-state") {
            if let Some(st) = r.get("startTime").and_then(Value::as_f64) {
                ev.push(Ev::Instance(st as i64));
                continue;
            }
        }
        if typ == Some("attachment") {
            if let Some(t) = t {
                let a = r.get("attachment");
                let hook_event = a.and_then(|a| a.get("hookEvent")).and_then(Value::as_str);
                let hn = a
                    .and_then(|a| a.get("hookName"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let tail = hn.rsplit(':').next().unwrap_or("");
                if hook_event == Some("SessionStart") && (tail == "resume" || tail == "startup") {
                    let dup = matches!(ev.last(), Some(Ev::Instance(p)) if (p - t).abs() <= 60_000);
                    if !dup {
                        ev.push(Ev::Instance(t));
                    }
                }
            }
            continue;
        }
        if r.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        // A record with no readable time keeps its place in the order and is
        // stamped with the as-of time, so an armed notice nobody could date
        // still reads armed (the instrument kept such a record with a null
        // time; dropping it here would be the permissive reading).
        let t = t.unwrap_or(cutoff_ms);
        match typ {
            Some("assistant") => {
                if r.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true) {
                    let q = r.get("quotaLimits");
                    let resets_at_ms = q
                        .and_then(|q| q.get("resetsAt"))
                        .and_then(Value::as_f64)
                        .map(|s| s as i64 * 1000);
                    ev.push(Ev::Error {
                        t,
                        error: r
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_string(),
                        resets_at_ms,
                        notice_only: false,
                    });
                } else {
                    ev.push(Ev::Reply(t));
                }
            }
            Some("user") => {
                if r.get("isMeta").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let c = r.get("message").and_then(|m| m.get("content"));
                let tool_result = c.and_then(Value::as_array).is_some_and(|a| {
                    !a.is_empty()
                        && a.iter()
                            .all(|x| x.get("type").and_then(Value::as_str) == Some("tool_result"))
                });
                if !tool_result {
                    ev.push(Ev::Prompt(t));
                }
            }
            Some("system") => {
                let sub = r.get("subtype").and_then(Value::as_str);
                if sub == Some("informational") {
                    let c = r.get("content").and_then(Value::as_str).unwrap_or("");
                    if c.contains("Usage limit reset · continuing automatically") {
                        ev.push(Ev::Fired(t));
                    } else if c.contains("Automatic continue cancelled") {
                        ev.push(Ev::Cancelled(t));
                    } else if is_armed_notice(c) {
                        ev.push(Ev::Armed(t));
                    }
                } else if sub == Some("scheduled_task_fire") {
                    ev.push(Ev::Prompt(t));
                }
            }
            _ => {}
        }
    }
    ev
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoContinue {
    Armed,
    Withdrawn(&'static str),
    NoneOffered,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PState {
    /// Not parked.
    None,
    Auth(String),
    Error(String),
    Limit {
        auto_continue: AutoContinue,
        notice_only: bool,
    },
}

impl PState {
    /// The word the instrument printed (`P=None`, `P=Limit{armed}`).
    pub fn word(&self) -> String {
        match self {
            PState::None => "P=None".into(),
            PState::Auth(_) => "P=Auth".into(),
            PState::Error(_) => "P=Error".into(),
            PState::Limit { auto_continue, .. } => format!(
                "P=Limit{{{}}}",
                match auto_continue {
                    AutoContinue::Armed => "armed",
                    AutoContinue::Withdrawn(_) => "withdrawn",
                    AutoContinue::NoneOffered => "none",
                }
            ),
        }
    }

    pub fn is_armed(&self) -> bool {
        matches!(
            self,
            PState::Limit {
                auto_continue: AutoContinue::Armed,
                ..
            }
        )
    }
}

/// The P evaluator over an ordered event list, at `now_ms`.
pub fn p_axis(events: &[Ev], now_ms: i64) -> PState {
    let mut ev: Vec<Ev> = events.to_vec();
    let mut last_i = None;
    for (i, e) in ev.iter().enumerate() {
        if matches!(e, Ev::Reply(_) | Ev::Error { .. }) {
            last_i = Some(i);
        }
    }
    if let Some(li) = last_i {
        if matches!(ev[li], Ev::Reply(_)) && ev[li + 1..].iter().any(|e| matches!(e, Ev::Armed(_)))
        {
            // A countdown notice after the last reply with no main-chain
            // error: the limit was hit off the main chain (finding adae09b3);
            // the notice alone is the park's evidence.
            let t = ev[li].t();
            ev.insert(
                li + 1,
                Ev::Error {
                    t,
                    error: "rate_limit".into(),
                    resets_at_ms: None,
                    notice_only: true,
                },
            );
            last_i = Some(li + 1);
        }
    }
    let Some(li) = last_i else {
        return PState::None;
    };
    let Ev::Error {
        error,
        resets_at_ms,
        notice_only,
        ..
    } = ev[li].clone()
    else {
        return PState::None;
    };
    let tail = &ev[li + 1..];
    if AUTH_ERRORS.contains(&error.as_str()) {
        return PState::Auth(error);
    }
    if !LIMIT_ERRORS.contains(&error.as_str()) {
        return PState::Error(error);
    }
    let limit = |auto_continue| PState::Limit {
        auto_continue,
        notice_only,
    };
    let mut arm_t = None;
    for e in tail {
        match e {
            Ev::Armed(t) => arm_t = Some(*t),
            Ev::Cancelled(_) if arm_t.is_some() => {
                return limit(AutoContinue::Withdrawn("cancelled"));
            }
            Ev::Fired(_) if arm_t.is_some() => {
                return limit(AutoContinue::Withdrawn("fired"));
            }
            _ => {}
        }
    }
    let Some(arm_t) = arm_t else {
        return limit(AutoContinue::NoneOffered);
    };
    if tail
        .iter()
        .any(|e| matches!(e, Ev::Instance(t) if *t > arm_t))
    {
        return limit(AutoContinue::Withdrawn("instance_replaced"));
    }
    if let Some(r) = resets_at_ms {
        if now_ms > r + FIFTEEN_MIN_MS {
            return limit(AutoContinue::Withdrawn("reset_passed_unfired"));
        }
    }
    limit(AutoContinue::Armed)
}
