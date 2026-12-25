//! The five conjuncts of lane L-c's admission predicate (architecture §4.4),
//! a port of `ept1.py`'s pure evaluators. Every input that cannot be read is
//! UNKNOWN and fails its conjunct closed: UNKNOWN is never a pass.

use std::fs;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use super::countdown::{events_of, p_axis};
use super::iso::iso_ms;
use crate::witness::State;

pub const CONJUNCTS: [&str; 5] = [
    "registry",
    "composer",
    "countdown",
    "queued_notice",
    "activity",
];

/// One conjunct's answer: whether it holds, and why (the first words of `why`
/// are a stable tag: `unknown:` for an input that could not be read).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conj {
    pub ok: bool,
    pub why: String,
}

impl Conj {
    fn new(ok: bool, why: impl Into<String>) -> Conj {
        Conj {
            ok,
            why: why.into(),
        }
    }
    fn unknown(why: impl Into<String>) -> Conj {
        Conj::new(false, format!("unknown:{}", why.into()))
    }
}

/// The instrument's selftest-only rule mutations: each removes ONE rule from
/// the evaluators, and each must turn a cell red (a test must be able to
/// fail). Never set outside tests; the CLI constructs [`Mutations::NONE`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mutations {
    pub registry_any: bool,
    pub composer_any: bool,
    pub countdown_ignores_armed: bool,
    pub queue_counts_pre_start: bool,
    pub queue_ignores_unknown_op: bool,
    pub activity_ignores_bg: bool,
    pub activity_ignores_stale_stop: bool,
    pub unknown_passes: bool,
}

impl Mutations {
    pub const NONE: Mutations = Mutations {
        registry_any: false,
        composer_any: false,
        countdown_ignores_armed: false,
        queue_counts_pre_start: false,
        queue_ignores_unknown_op: false,
        activity_ignores_bg: false,
        activity_ignores_stale_stop: false,
        unknown_passes: false,
    };

    /// The eight mutants of `ept1.py`'s `MUTANTS`, by name.
    pub fn mutants() -> Vec<(&'static str, Mutations)> {
        let n = Mutations::NONE;
        vec![
            (
                "registry_any",
                Mutations {
                    registry_any: true,
                    ..n
                },
            ),
            (
                "composer_any",
                Mutations {
                    composer_any: true,
                    ..n
                },
            ),
            (
                "countdown_ignores_armed",
                Mutations {
                    countdown_ignores_armed: true,
                    ..n
                },
            ),
            (
                "queue_counts_pre_start",
                Mutations {
                    queue_counts_pre_start: true,
                    ..n
                },
            ),
            (
                "queue_ignores_unknown_op",
                Mutations {
                    queue_ignores_unknown_op: true,
                    ..n
                },
            ),
            (
                "activity_ignores_bg",
                Mutations {
                    activity_ignores_bg: true,
                    ..n
                },
            ),
            (
                "activity_ignores_stale_stop",
                Mutations {
                    activity_ignores_stale_stop: true,
                    ..n
                },
            ),
            (
                "unknown_passes",
                Mutations {
                    unknown_passes: true,
                    ..n
                },
            ),
        ]
    }
}

/// What the registry read gave for the pane's `claude` process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryRow {
    /// The record's `procStart` disagrees with the process's start time (a
    /// dead process whose pid was reused).
    pub record_stale: bool,
    pub status: Option<String>,
    pub waiting_for: Option<String>,
}

pub fn c_registry(row: Option<&RegistryRow>, m: Mutations) -> Conj {
    let Some(row) = row else {
        return Conj::new(m.unknown_passes, "unknown:no_claude_process");
    };
    if row.record_stale {
        return Conj::unknown("record_stale_procstart_mismatch");
    }
    let Some(st) = row.status.as_deref() else {
        return Conj::unknown("no_registry_status");
    };
    let why = match &row.waiting_for {
        Some(w) => format!("status={st} waitingFor={w}"),
        None => format!("status={st}"),
    };
    Conj::new(st == "idle" || m.registry_any, why)
}

pub fn c_composer(state: Option<State>, reason: &str, m: Mutations) -> Conj {
    let Some(state) = state else {
        return Conj::unknown("no_reading");
    };
    Conj::new(
        state == State::Clear || m.composer_any,
        format!("{state:?}:{reason}"),
    )
}

fn read_text(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

pub fn c_countdown(transcript: Option<&Path>, now_ms: i64, m: Mutations) -> Conj {
    let Some(path) = transcript.filter(|p| p.is_file()) else {
        return Conj::unknown("no_transcript");
    };
    let Some(text) = read_text(path) else {
        return Conj::unknown("unreadable_transcript");
    };
    let st = p_axis(&events_of(&text, now_ms), now_ms);
    let armed = st.is_armed() && !m.countdown_ignores_armed;
    Conj::new(!armed, st.word())
}

/// Enqueue / dequeue / remove counts newer than `start_ms`, as of `now_ms`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct QueueCounts {
    pub enqueue: i64,
    pub dequeue: i64,
    pub remove: i64,
}

/// `enqueues - (dequeues + removes)` newer than `start_ms`; `None` when the
/// transcript cannot be read (an operation this instrument does not know, or an
/// input taken that nothing queued, is UNKNOWN, never ignored).
pub fn queue_balance(
    text: &str,
    start_ms: i64,
    now_ms: i64,
    m: Mutations,
) -> (Option<i64>, QueueCounts, Option<String>) {
    let mut c = QueueCounts::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"queue-operation\"") {
            continue;
        }
        let Ok(r) = serde_json::from_str::<Value>(line) else {
            // A line that names a queue operation and does not parse (a torn
            // tail write) is an operation nobody could read: UNKNOWN.
            return (None, c, Some("unparseable_queue_line".into()));
        };
        if r.get("type").and_then(Value::as_str) != Some("queue-operation") {
            continue;
        }
        let Some(t) = r.get("timestamp").and_then(Value::as_str).and_then(iso_ms) else {
            return (None, c, Some("timestamp".into()));
        };
        if (t < start_ms && !m.queue_counts_pre_start) || t > now_ms {
            continue;
        }
        match r.get("operation").and_then(Value::as_str) {
            Some("enqueue") => c.enqueue += 1,
            Some("dequeue") => c.dequeue += 1,
            Some("remove") => c.remove += 1,
            other => {
                if m.queue_ignores_unknown_op {
                    continue;
                }
                return (None, c, Some(format!("{other:?}")));
            }
        }
        // At every record, as the runner reads it: an input taken whose enqueue
        // was not seen, then a new enqueue, would net to "nothing queued".
        if c.enqueue < c.dequeue + c.remove {
            return (None, c, Some("taken_but_never_enqueued".into()));
        }
    }
    (Some(c.enqueue - c.dequeue - c.remove), c, None)
}

pub fn c_queued(
    transcript: Option<&Path>,
    start_ms: Option<i64>,
    now_ms: i64,
    m: Mutations,
) -> Conj {
    let Some(path) = transcript.filter(|p| p.is_file()) else {
        return Conj::unknown("no_transcript");
    };
    let Some(start_ms) = start_ms else {
        return Conj::unknown("no_process_start");
    };
    let Some(text) = read_text(path) else {
        return Conj::unknown("unreadable_transcript");
    };
    match queue_balance(&text, start_ms, now_ms, m) {
        (Some(bal), c, _) => Conj::new(bal == 0, format!("unbalanced={bal} {c:?}")),
        (None, c, why) => Conj::unknown(format!("unreadable {c:?} {}", why.unwrap_or_default())),
    }
}

/// The newest real user prompt at or before `now_ms` (tool results, meta and
/// sidechain records are not prompts).
pub fn last_prompt_ms(text: &str, now_ms: i64) -> Option<i64> {
    let mut last: Option<i64> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"user\"") {
            continue;
        }
        let Ok(r) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if r.get("type").and_then(Value::as_str) != Some("user")
            || r.get("isMeta").and_then(Value::as_bool) == Some(true)
            || r.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let tool_result = r
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .is_some_and(|a| {
                !a.is_empty()
                    && a.iter()
                        .all(|x| x.get("type").and_then(Value::as_str) == Some("tool_result"))
            });
        if tool_result {
            continue;
        }
        if let Some(t) = r.get("timestamp").and_then(Value::as_str).and_then(iso_ms) {
            if t <= now_ms {
                last = Some(last.map_or(t, |l| l.max(t)));
            }
        }
    }
    last
}

/// The last Stop hook payload captured for the session.
#[derive(Debug, Clone, PartialEq)]
pub struct StopCapture {
    pub captured_at_ms: i64,
    pub payload: Value,
}

pub fn c_activity(
    stop: Option<&StopCapture>,
    transcript: Option<&Path>,
    now_ms: i64,
    m: Mutations,
) -> Conj {
    let Some(stop) = stop else {
        return Conj::unknown("no_stop_captured");
    };
    let event = stop.payload.get("hook_event_name").and_then(Value::as_str);
    if event != Some("Stop") {
        return Conj::unknown(format!("last_capture_is_{}", event.unwrap_or("None")));
    }
    let Some(bt) = stop
        .payload
        .get("background_tasks")
        .and_then(Value::as_array)
    else {
        return Conj::unknown("background_tasks_absent");
    };
    // The instrument skipped the staleness check when a transcript path was
    // given but not a file; here that case fails closed like its neighbours.
    let Some(path) = transcript.filter(|p| p.is_file()) else {
        return Conj::unknown("no_transcript");
    };
    let Some(text) = read_text(path) else {
        return Conj::unknown("unreadable_transcript");
    };
    if let Some(lp) = last_prompt_ms(&text, now_ms) {
        if lp > stop.captured_at_ms && !m.activity_ignores_stale_stop {
            return Conj::unknown("stop_older_than_last_prompt");
        }
    }
    let mut why = format!("background_tasks={}", bt.len());
    if !bt.is_empty() {
        let kinds: Vec<String> = bt
            .iter()
            .filter_map(|x| {
                let ty = x.get("type").and_then(Value::as_str)?;
                let st = x.get("status").and_then(Value::as_str).unwrap_or("None");
                Some(format!("{ty}:{st}"))
            })
            .collect();
        why.push(' ');
        why.push_str(&kinds.join(","));
    }
    Conj::new(bt.is_empty() || m.activity_ignores_bg, why)
}

/// The conjunction's verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub admit: bool,
    /// The first failing conjunct, in [`CONJUNCTS`] order.
    pub conjunct: Option<&'static str>,
    pub failing: Vec<&'static str>,
    /// A conjunct removed from the conjunction. Selftest and mutation runs
    /// only: [`crate::act::paste::admit`] refuses a decision that carries one.
    pub dropped: Option<&'static str>,
    pub conjuncts: Vec<(&'static str, Conj)>,
}

/// The conjunction. `results` is in [`CONJUNCTS`] order. A dropped conjunct
/// is still reported, it just no longer decides.
pub fn decide(results: [Conj; 5], drop: Option<&str>) -> Result<Decision, String> {
    let dropped = match drop {
        None => None,
        Some(d) => Some(
            *CONJUNCTS
                .iter()
                .find(|c| **c == d)
                .ok_or_else(|| format!("unknown conjunct {d:?}"))?,
        ),
    };
    let conjuncts: Vec<(&'static str, Conj)> = CONJUNCTS.iter().copied().zip(results).collect();
    let failing: Vec<&'static str> = conjuncts
        .iter()
        .filter(|(n, c)| Some(*n) != dropped && !c.ok)
        .map(|(n, _)| *n)
        .collect();
    Ok(Decision {
        admit: failing.is_empty(),
        conjunct: failing.first().copied(),
        failing,
        dropped,
        conjuncts,
    })
}
