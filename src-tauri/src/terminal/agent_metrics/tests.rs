use super::*;
use serde_json::json;

const NOW: u64 = 1_900_000_000_000;
const HOUR: u64 = 3_600_000;

fn turn(tokens: u64) -> String {
    json!({"type": "assistant", "timestamp": "2026-12-27T10:00:00Z",
           "message": {"model": "claude-opus-5-6",
                       "usage": {"input_tokens": 1, "cache_read_input_tokens": tokens - 1}}})
    .to_string()
        + "\n"
}

fn boundary() -> String {
    json!({"type": "system", "subtype": "compact_boundary"}).to_string() + "\n"
}

#[test]
fn agent_metrics_context_is_the_last_turn_since_the_last_compaction() {
    let read = |s: String| context_in_batch(&s);
    assert_eq!(read("{\"type\":\"user\"}\n".into()), None, "no news");
    let r = read(turn(50_000) + &turn(300_000)).flatten().unwrap();
    assert_eq!((r.tokens, r.window), (Some(300_000), Some(WINDOW_1M)));
    assert_eq!(r.used_pct, Some(30.0));
    assert_eq!(
        r.observed_at_ms,
        rfc3339_ms("2026-12-27T10:00:00Z").unwrap()
    );
    // Which window a small context sits in is not in the transcript.
    let r = read(turn(50_000)).flatten().unwrap();
    assert_eq!((r.tokens, r.used_pct), (Some(50_000), None));
    // A compaction clears the reading; a turn after it sets a new one.
    assert_eq!(read(turn(300_000) + &boundary()), Some(None));
    let r = read(turn(300_000) + &boundary() + &turn(20_000));
    assert_eq!(r.flatten().unwrap().tokens, Some(20_000));
    // Prose that quotes the word is not a boundary.
    let quoted = json!({"type": "user", "message": "compact_boundary"}).to_string();
    assert_eq!(read(quoted), None);
    assert_eq!(read(turn(MAX_CONTEXT_TOKENS + 1)), None, "out of range");
}

#[test]
fn agent_metrics_a_percentage_beats_a_bare_token_count() {
    let bare = ContextReading::from_turn(50_000, NOW);
    let known = ContextReading::from_turn(400_000, NOW);
    let grid = ContextReading::from_countdown(8, NOW);
    let shown = |transcript, grid| {
        let pane = Pane {
            transcript,
            grid,
            ..Pane::default()
        };
        pane.context().map(|c| (c.source, c.used_pct))
    };
    assert_eq!(
        shown(known, grid),
        Some((ContextSource::Transcript, Some(40.0)))
    );
    assert_eq!(shown(bare, grid), Some((ContextSource::Grid, Some(92.0))));
    assert_eq!(shown(bare, None), Some((ContextSource::Transcript, None)));
    assert_eq!(shown(None, None), None);
    assert_eq!(ContextReading::from_countdown(101, NOW), None);
}

fn cached(fetched_at: u64, five: Value, seven: Value) -> Value {
    json!({"cachedUsageUtilization": {
        "fetchedAtMs": fetched_at,
        "utilization": {"five_hour": five, "seven_day": seven}
    }})
}

fn limit(pct: f64, resets_at_ms: u64) -> Value {
    let at = chrono::DateTime::from_timestamp_millis(resets_at_ms as i64).unwrap();
    json!({"utilization": pct, "resets_at": at.to_rfc3339()})
}

fn read(doc: &Value) -> Option<HeadroomReading> {
    HeadroomReading::from_claude_json(doc)?.current(NOW)
}

#[test]
fn agent_metrics_headroom_that_says_nothing_about_now_is_unknown() {
    let five = limit(42.0, NOW + HOUR);
    let seven = limit(61.0, NOW + 48 * HOUR);
    let good = read(&cached(NOW - HOUR, five.clone(), seven.clone())).unwrap();
    assert_eq!(good.five_hour.unwrap().pct, 42.0);
    assert_eq!(good.seven_day.unwrap().pct, 61.0);
    for (why, doc) in [
        ("no key", json!({})),
        (
            "stale",
            cached(NOW - HEADROOM_MAX_AGE_MS - 1, five.clone(), seven.clone()),
        ),
        (
            "future stamp",
            cached(NOW + FUTURE_SKEW_MS + 1, five.clone(), seven),
        ),
        (
            "reset passed",
            cached(NOW, limit(42.0, NOW), limit(61.0, NOW - 1)),
        ),
        ("no limits", cached(NOW, json!(null), json!(null))),
    ] {
        assert_eq!(read(&doc), None, "{why}");
    }
    // A bad figure drops alone.
    for bad in [
        limit(101.0, NOW + HOUR),
        limit(10.0, NOW + RESETS_AT_MAX_AHEAD_MS + HOUR),
        json!({"utilization": 10.0}),
    ] {
        let r = read(&cached(NOW, five.clone(), bad)).unwrap();
        assert!(r.five_hour.is_some() && r.seven_day.is_none());
    }
    // An unused window has no reset to report.
    let idle = read(&cached(NOW, json!({"utilization": 0.0}), json!(null)));
    assert_eq!(idle.unwrap().five_hour.unwrap().pct, 0.0);
}

#[test]
fn agent_metrics_a_failed_probe_and_an_absent_week_measure_nothing() {
    let info = AccountUsageInfo {
        utilization: 0.0,
        session_utilization: Some(0.5),
        session_resets_at: Some((NOW + HOUR) / 1000),
        ..Default::default()
    };
    let r = HeadroomReading::from_probe(&info, NOW).unwrap();
    assert_eq!(r.five_hour.unwrap().pct, 50.0);
    assert_eq!(r.seven_day, None);
    let failed = AccountUsageInfo {
        error: Some("429".into()),
        ..info
    };
    assert_eq!(HeadroomReading::from_probe(&failed, NOW), None);
}

#[test]
fn agent_metrics_an_unknown_figure_is_null_on_the_wire() {
    let row = serde_json::to_value(SessionMetrics::of(None, None)).unwrap();
    let fields = row.as_object().unwrap();
    assert_eq!(fields.len(), 10);
    assert!(fields.values().all(Value::is_null), "{row}");
}

#[test]
fn agent_metrics_the_cached_file_is_read_and_never_joins_the_probe_history() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let doc = cached(
        now - 1000,
        limit(42.0, now + HOUR),
        limit(61.0, now + 48 * HOUR),
    );
    std::fs::write(dir.path().join(".claude.json"), doc.to_string()).unwrap();
    let account = dir.path().to_str().unwrap();
    let seen = account_headroom(account, now).unwrap();
    assert_eq!(seen.source, HeadroomSource::CachedUsage);
    assert_eq!(five_hour_history(account).len(), 1);
    assert_eq!(probe_five_hour_history(account), vec![]);
    // A later probe wins.
    record_probe_results(&[AccountUsageInfo {
        config_dir: account.to_string(),
        session_utilization: Some(0.5),
        session_resets_at: Some((now + HOUR) / 1000),
        ..Default::default()
    }]);
    let seen = account_headroom(account, now_ms()).unwrap();
    assert_eq!(seen.source, HeadroomSource::OauthProbe);
    assert_eq!(probe_five_hour_history(account).len(), 1);
}
