//! Tests for [`super`] — literal expected values, and the failing arm of every
//! rule the plan names: the coalescing window, the bounded drop-oldest queue,
//! null-not-zero stats, a stale census nulled, the 404 degrade.

use super::*;
use crate::ci_node::admission::{headroom_defer_term, headroom_defers, Headroom, HeadroomTerm};
use crate::fleet::resource_sample::{Saturation, SaturationSource};
use crate::resource_guard::{GateObservation, LaneMetric};
use std::cell::Cell;

const GIB: u64 = 1024 * 1024 * 1024;

fn memory_observation() -> GateObservation {
    GateObservation {
        lane: "host".to_string(),
        metric: LaneMetric::FreeCommitBytes,
        observed: 1_000_000_000,
        limit: 1_610_612_736,
    }
}

fn thread_observation() -> GateObservation {
    GateObservation {
        lane: "threads".to_string(),
        metric: LaneMetric::ThreadCount,
        observed: 412,
        limit: 400,
    }
}

fn unknown_stats() -> BoxStats {
    BoxStats {
        session_count_terminal: None,
        session_count_live_claude: None,
        active_ci_runners: None,
        ci_jobs_queued: None,
        calibration: json!({}),
        fleet_calibration: fleet_calibration_snapshot(),
        box_stats: json!({}),
    }
}

fn known_stats() -> BoxStats {
    BoxStats {
        session_count_terminal: Some(7),
        session_count_live_claude: Some(12),
        active_ci_runners: Some(2),
        ci_jobs_queued: Some(1),
        calibration: json!({"thread_ceilings": {"warn": 256}}),
        fleet_calibration: fleet_calibration_snapshot(),
        box_stats: json!({"thread_count": 300}),
    }
}

fn fixed_instant() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-11-24T12:00:00Z")
        .expect("literal timestamp")
        .with_timezone(&chrono::Utc)
}

fn event(id: &str) -> PressureStopEvent {
    build_event(
        id.to_string(),
        fixed_instant(),
        StopKind::RefusedSpawn,
        Severity::Critical,
        WhatClass::TerminalSpawn,
        &StopReading::from_observation(&memory_observation()).expect("host lane"),
        None,
        unknown_stats(),
        0,
    )
}

/// Admit a stop of `(kind, lane, what)` at `now`.
fn adm(em: &mut Emitter, kind: StopKind, lane: StopLane, what: WhatClass, now: Instant) -> Admit {
    let stop = Stop {
        kind,
        severity: Severity::Warn,
        what,
        reading: StopReading {
            lane,
            guard_lane: "host",
            observed: Some(1),
            limit: Some(2),
        },
        reason: None,
        extra: Value::Null,
    };
    em.admit(&stop, now, fixed_instant())
}

fn ids(em: &mut Emitter) -> Vec<String> {
    let all = em.take_batch(usize::MAX);
    let out = all.iter().map(|e| e.client_event_id.clone()).collect();
    em.requeue(all);
    out
}

// ---------------------------------------------------------------------------
// Constants and vocabulary
// ---------------------------------------------------------------------------

#[test]
fn the_constants_are_the_plans_numbers() {
    assert_eq!(COALESCE_WINDOW, Duration::from_secs(60));
    assert_eq!(QUEUE_CAP, 64);
    assert_eq!(MAX_BATCH, 20);
    assert_eq!(POST_TIMEOUT, Duration::from_secs(8));
    assert_eq!(MAX_JSON_BYTES, 8192);
    // One census interval (600 s) plus 120 s of slack.
    assert_eq!(CENSUS_MAX_AGE, Duration::from_secs(720));
}

#[test]
fn the_vocabulary_is_coords_closed_sets() {
    assert_eq!(StopKind::RefusedSpawn.as_str(), "refused_spawn");
    assert_eq!(StopKind::DeferredLaunch.as_str(), "deferred_launch");
    assert_eq!(
        StopKind::DeferredContinuation.as_str(),
        "deferred_continuation"
    );
    assert_eq!(StopKind::DeferredCiJob.as_str(), "deferred_ci_job");
    assert_eq!(StopLane::MemoryFreeCommit.as_str(), "memory_free_commit");
    assert_eq!(StopLane::ThreadPressure.as_str(), "thread_pressure");
    assert_eq!(Severity::Warn.as_str(), "warn");
    assert_eq!(Severity::Critical.as_str(), "critical");
    assert_eq!(Severity::from_word("warn"), Some(Severity::Warn));
    assert_eq!(Severity::from_word("critical"), Some(Severity::Critical));
    assert_eq!(Severity::from_word("proceed"), None);
    for (what, wire) in [
        (WhatClass::TerminalSpawn, "terminal_spawn"),
        (WhatClass::RunnerInstance, "runner_instance"),
        (WhatClass::CoordLaunch, "coord_launch"),
        (WhatClass::GateContinuation, "gate_continuation"),
        (WhatClass::CiJob, "ci_job"),
        (WhatClass::LoopingAgent, "looping_agent"),
        (WhatClass::Other, "other"),
    ] {
        assert_eq!(what.as_str(), wire);
    }
}

#[test]
fn the_spawn_nouns_the_callers_pass_map_to_classes_and_nothing_is_guessed() {
    assert_eq!(
        WhatClass::from_spawn_noun("terminal session"),
        WhatClass::TerminalSpawn
    );
    assert_eq!(
        WhatClass::from_spawn_noun("runner instance"),
        WhatClass::RunnerInstance
    );
    assert_eq!(
        WhatClass::from_spawn_noun("looping-agent session"),
        WhatClass::LoopingAgent
    );
    assert_eq!(
        WhatClass::from_spawn_noun("scheduled remote agent"),
        WhatClass::Other
    );
    assert_eq!(
        WhatClass::from_spawn_noun("Terminal Session"),
        WhatClass::Other
    );
}

// ---------------------------------------------------------------------------
// Event construction
// ---------------------------------------------------------------------------

#[test]
fn a_memory_refusal_builds_the_literal_wire_event() {
    let ev = build_event(
        "id-1".to_string(),
        fixed_instant(),
        StopKind::RefusedSpawn,
        Severity::Critical,
        WhatClass::TerminalSpawn,
        &StopReading::from_observation(&memory_observation()).expect("host lane"),
        Some("commit_pressure:critical:1000000000_under_1610612736".to_string()),
        known_stats(),
        3,
    );
    let wire = serde_json::to_value(&ev).expect("serializes");
    assert_eq!(
        wire,
        json!({
            "client_event_id": "id-1",
            "observed_at": "2026-11-24T12:00:00.000Z",
            "stop_kind": "refused_spawn",
            "lane": "memory_free_commit",
            "guard_lane": "host",
            "severity": "critical",
            "what_class": "terminal_spawn",
            "observed": 1_000_000_000i64,
            "limit_value": 1_610_612_736i64,
            "reason": "commit_pressure:critical:1000000000_under_1610612736",
            "session_count_terminal": 7,
            "session_count_live_claude": 12,
            "active_ci_runners": 2,
            "ci_jobs_queued": 1,
            "calibration": {"thread_ceilings": {"warn": 256}},
            "fleet_calibration": {"state": "unknown", "reason": "fleet-calibration state source not shipped"},
            "suppressed_count": 3,
            "dropped_before": 0,
            "box_stats": {"thread_count": 300},
        })
    );
}

#[test]
fn a_thread_refusal_carries_the_thread_lane_and_the_threads_pool() {
    let reading = StopReading::from_observation(&thread_observation()).expect("threads lane");
    assert_eq!(
        reading,
        StopReading {
            lane: StopLane::ThreadPressure,
            guard_lane: "threads",
            observed: Some(412),
            limit: Some(400),
        }
    );
    let wsl = GateObservation {
        lane: "wsl".to_string(),
        ..memory_observation()
    };
    assert_eq!(
        StopReading::from_observation(&wsl).map(|r| r.guard_lane),
        Some("wsl")
    );
}

#[test]
fn an_unknown_guard_lane_is_not_sent_as_a_guess() {
    let bogus = GateObservation {
        lane: "container".to_string(),
        ..memory_observation()
    };
    assert_eq!(StopReading::from_observation(&bogus), None);
}

#[test]
fn unknown_counts_are_null_on_the_wire_never_zero() {
    let wire = serde_json::to_value(event("id-2")).expect("serializes");
    for field in [
        "session_count_terminal",
        "session_count_live_claude",
        "active_ci_runners",
        "ci_jobs_queued",
        "reason",
    ] {
        assert_eq!(
            wire.get(field),
            Some(&Value::Null),
            "{field} must be present and null"
        );
    }
}

#[test]
fn the_wire_carries_exactly_coords_field_set() {
    let wire = serde_json::to_value(event("id-3")).expect("serializes");
    let mut keys: Vec<&str> = wire
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "active_ci_runners",
            "box_stats",
            "calibration",
            "ci_jobs_queued",
            "client_event_id",
            "dropped_before",
            "fleet_calibration",
            "guard_lane",
            "lane",
            "limit_value",
            "observed",
            "observed_at",
            "reason",
            "session_count_live_claude",
            "session_count_terminal",
            "severity",
            "stop_kind",
            "suppressed_count",
            "what_class",
        ]
    );
}

#[test]
fn an_oversized_snapshot_becomes_a_typed_unknown_not_a_rejected_event() {
    let fat = json!({"blob": "x".repeat(MAX_JSON_BYTES)});
    let capped = cap_json("calibration", fat);
    assert_eq!(capped["state"], json!("unknown"));
    assert_eq!(
        capped["reason"],
        json!("calibration snapshot was 8203 bytes, over the 8192-byte wire cap")
    );
    let small = json!({"a": 1});
    assert_eq!(cap_json("calibration", small.clone()), small);
}

#[test]
fn fleet_calibration_is_a_typed_unknown_until_its_seam_is_filled() {
    assert_eq!(
        fleet_calibration_snapshot(),
        json!({"state": "unknown", "reason": "fleet-calibration state source not shipped"})
    );
}

// ---------------------------------------------------------------------------
// Coalescing
// ---------------------------------------------------------------------------

#[test]
fn two_refusals_inside_the_window_post_one_event_and_the_next_carries_suppressed_1() {
    let mut em = Emitter::new(QUEUE_CAP);
    let t0 = Instant::now();
    let key = (
        StopKind::RefusedSpawn,
        StopLane::MemoryFreeCommit,
        WhatClass::TerminalSpawn,
    );
    assert_eq!(
        adm(&mut em, key.0, key.1, key.2, t0),
        Admit::Post { suppressed: 0 }
    );
    assert_eq!(
        adm(&mut em, key.0, key.1, key.2, t0 + Duration::from_secs(30)),
        Admit::Suppressed
    );
    assert_eq!(
        adm(&mut em, key.0, key.1, key.2, t0 + Duration::from_secs(61)),
        Admit::Post { suppressed: 1 }
    );
}

#[test]
fn the_window_closes_at_exactly_60_seconds() {
    let mut em = Emitter::new(QUEUE_CAP);
    let t0 = Instant::now();
    let (k, l, w) = (
        StopKind::DeferredLaunch,
        StopLane::ThreadPressure,
        WhatClass::CoordLaunch,
    );
    assert_eq!(adm(&mut em, k, l, w, t0), Admit::Post { suppressed: 0 });
    assert_eq!(
        adm(&mut em, k, l, w, t0 + Duration::from_millis(59_999)),
        Admit::Suppressed
    );
    assert_eq!(
        adm(&mut em, k, l, w, t0 + Duration::from_millis(59_999)),
        Admit::Suppressed
    );
    assert_eq!(
        adm(&mut em, k, l, w, t0 + Duration::from_secs(60)),
        Admit::Post { suppressed: 2 }
    );
    // The window re-opened at 60 s: a stop at 61 s is inside it.
    assert_eq!(
        adm(&mut em, k, l, w, t0 + Duration::from_secs(61)),
        Admit::Suppressed
    );
}

#[test]
fn coalescing_is_per_kind_lane_and_class() {
    let mut em = Emitter::new(QUEUE_CAP);
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(1);
    assert_eq!(
        adm(
            &mut em,
            StopKind::RefusedSpawn,
            StopLane::MemoryFreeCommit,
            WhatClass::TerminalSpawn,
            t0
        ),
        Admit::Post { suppressed: 0 }
    );
    // Each differs from the first in exactly one coordinate.
    assert_eq!(
        adm(
            &mut em,
            StopKind::RefusedSpawn,
            StopLane::MemoryFreeCommit,
            WhatClass::LoopingAgent,
            t1
        ),
        Admit::Post { suppressed: 0 }
    );
    assert_eq!(
        adm(
            &mut em,
            StopKind::RefusedSpawn,
            StopLane::ThreadPressure,
            WhatClass::TerminalSpawn,
            t1
        ),
        Admit::Post { suppressed: 0 }
    );
    assert_eq!(
        adm(
            &mut em,
            StopKind::DeferredContinuation,
            StopLane::MemoryFreeCommit,
            WhatClass::TerminalSpawn,
            t1
        ),
        Admit::Post { suppressed: 0 }
    );
}

// ---------------------------------------------------------------------------
// The bounded queue
// ---------------------------------------------------------------------------

#[test]
fn overflow_drops_the_oldest_and_the_next_event_says_so() {
    let mut em = Emitter::new(QUEUE_CAP);
    for i in 0..64 {
        em.push(event(&format!("e{i}")));
    }
    assert_eq!(em.len(), 64);
    em.push(event("e64"));
    assert_eq!(em.len(), 64);
    let batch = em.take_batch(usize::MAX);
    assert_eq!(
        batch.first().map(|e| e.client_event_id.as_str()),
        Some("e1")
    );
    assert_eq!(
        batch.last().map(|e| e.client_event_id.as_str()),
        Some("e64")
    );
    assert_eq!(batch.last().map(|e| e.dropped_before), Some(1));
    // Only the event that followed the drop carries it.
    assert_eq!(batch.iter().map(|e| e.dropped_before).sum::<u32>(), 1);
}

#[test]
fn a_dropped_event_hands_on_the_loss_it_was_carrying() {
    let mut em = Emitter::new(2);
    em.push(event("a"));
    em.note_lost(3);
    em.push(event("b")); // carries 3
    em.push(event("c")); // drops "a": 1
    em.push(event("d")); // drops "b": 1 + its 3
    let batch = em.take_batch(usize::MAX);
    let got: Vec<(String, u32)> = batch
        .iter()
        .map(|e| (e.client_event_id.clone(), e.dropped_before))
        .collect();
    assert_eq!(got, vec![("c".to_string(), 1), ("d".to_string(), 4)]);
}

#[test]
fn a_requeued_batch_goes_back_in_order_at_the_front() {
    let mut em = Emitter::new(QUEUE_CAP);
    for id in ["a", "b", "c", "d"] {
        em.push(event(id));
    }
    let batch = em.take_batch(3);
    assert_eq!(em.len(), 1);
    em.requeue(batch);
    assert_eq!(ids(&mut em), vec!["a", "b", "c", "d"]);
}

#[test]
fn take_batch_takes_at_most_the_batch_size() {
    let mut em = Emitter::new(QUEUE_CAP);
    for i in 0..25 {
        em.push(event(&format!("e{i}")));
    }
    assert_eq!(em.take_batch(MAX_BATCH).len(), 20);
    assert_eq!(em.len(), 5);
}

// ---------------------------------------------------------------------------
// The census: stale is nulled, absent is nulled, both with a reason
// ---------------------------------------------------------------------------

#[test]
fn a_fresh_census_is_a_count_with_its_age() {
    let now_ms = 1_000_000_000;
    assert_eq!(
        live_claude_from_census(Some((now_ms - 1_000, 12)), now_ms, CENSUS_MAX_AGE),
        (Some(12), Some(1_000), None)
    );
    // Exactly at the bound is still fresh.
    assert_eq!(
        live_claude_from_census(Some((now_ms - 720_000, 0)), now_ms, CENSUS_MAX_AGE),
        (Some(0), Some(720_000), None)
    );
}

#[test]
fn a_stale_census_is_nulled_and_its_age_still_recorded() {
    let now_ms = 1_000_000_000;
    let (count, age, reason) =
        live_claude_from_census(Some((now_ms - 720_001, 12)), now_ms, CENSUS_MAX_AGE);
    assert_eq!(count, None);
    assert_eq!(age, Some(720_001));
    assert_eq!(
        reason.as_deref(),
        Some("the session-tracking census is 720001 ms old, past the 720000 ms bound")
    );
}

#[test]
fn no_census_yet_is_unknown_not_zero() {
    assert_eq!(
        live_claude_from_census(None, 5, CENSUS_MAX_AGE),
        (
            None,
            None,
            Some("no session-tracking census has completed yet".to_string())
        )
    );
}

// ---------------------------------------------------------------------------
// record_into: the switch, and a failing reader
// ---------------------------------------------------------------------------

/// Instance facts for a test that is not about them.
fn no_instance() -> serde_json::Map<String, Value> {
    serde_json::Map::new()
}

fn a_stop() -> Stop {
    Stop {
        kind: StopKind::RefusedSpawn,
        severity: Severity::Critical,
        what: WhatClass::TerminalSpawn,
        reading: StopReading::from_observation(&memory_observation()).expect("host lane"),
        reason: None,
        extra: Value::Null,
    }
}

#[test]
fn a_stop_s_extra_facts_land_in_box_stats() {
    let sink = Mutex::new(Emitter::new(QUEUE_CAP));
    let stop = Stop {
        extra: json!({"observed_is_projection": true, "projected_pending_spawns": 2}),
        ..a_stop()
    };
    assert!(record_into(&sink, true, stop, known_stats, no_instance));
    let batch = sink.lock().expect("lock").take_batch(1);
    assert_eq!(
        batch[0].box_stats,
        json!({
            "thread_count": 300,
            "observed_is_projection": true,
            "projected_pending_spawns": 2,
        })
    );
    // A non-object extra adds nothing.
    assert_eq!(merge_extra(json!({"a": 1}), &Value::Null), json!({"a": 1}));
}

#[test]
fn a_failed_stats_read_gives_its_carried_count_back_to_the_window() {
    let mut em = Emitter::new(QUEUE_CAP);
    let t0 = Instant::now();
    let stop = a_stop();
    assert_eq!(
        em.admit(&stop, t0, fixed_instant()),
        Admit::Post { suppressed: 0 }
    );
    assert_eq!(
        em.admit(&stop, t0 + Duration::from_secs(1), fixed_instant()),
        Admit::Suppressed
    );
    // The next window's event was owed 1; its stats read failed.
    let next = t0 + Duration::from_secs(61);
    assert_eq!(
        em.admit(&stop, next, fixed_instant()),
        Admit::Post { suppressed: 1 }
    );
    em.restore_suppressed(&stop, 1);
    // So the one after carries it.
    assert_eq!(
        em.admit(&stop, next + Duration::from_secs(61), fixed_instant()),
        Admit::Post { suppressed: 1 }
    );
}

#[test]
fn a_storm_that_ends_is_reported_by_a_trailing_event() {
    let mut em = Emitter::new(QUEUE_CAP);
    let t0 = Instant::now();
    let stop = a_stop();
    let last_at = chrono::DateTime::parse_from_rfc3339("2026-11-24T12:00:40Z")
        .expect("literal")
        .with_timezone(&chrono::Utc);
    assert_eq!(
        em.admit(&stop, t0, fixed_instant()),
        Admit::Post { suppressed: 0 }
    );
    for s in [10, 20, 40] {
        assert_eq!(
            em.admit(&stop, t0 + Duration::from_secs(s), last_at),
            Admit::Suppressed
        );
    }
    // Still inside the window: nothing trails yet.
    assert_eq!(queue_trailing(&mut em, t0 + Duration::from_secs(59)), 0);
    assert_eq!(queue_trailing(&mut em, t0 + Duration::from_secs(60)), 1);
    let batch = em.take_batch(usize::MAX);
    assert_eq!(batch.len(), 1);
    let ev = &batch[0];
    // Three suppressed stops: the trailing row IS the last one, carrying 2.
    assert_eq!(ev.suppressed_count, 2);
    assert_eq!(ev.observed_at, "2026-11-24T12:00:40.000Z");
    assert_eq!(ev.stop_kind, "refused_spawn");
    assert_eq!(ev.session_count_live_claude, None);
    assert_eq!(ev.box_stats["trailing"], json!(true));
    // The window is gone: the next stop opens a fresh one.
    assert_eq!(
        em.admit(&stop, t0 + Duration::from_secs(61), fixed_instant()),
        Admit::Post { suppressed: 0 }
    );
    // A window that suppressed nothing trails nothing.
    assert_eq!(queue_trailing(&mut em, t0 + Duration::from_secs(200)), 0);
}

#[test]
fn clearing_drops_the_queue_the_windows_and_the_pending_loss() {
    let mut em = Emitter::new(QUEUE_CAP);
    em.push(event("a"));
    em.note_lost(5);
    let stop = a_stop();
    let t0 = Instant::now();
    em.admit(&stop, t0, fixed_instant());
    em.clear();
    assert!(em.is_empty());
    assert_eq!(em.pending_dropped(), 0);
    assert_eq!(
        em.admit(&stop, t0, fixed_instant()),
        Admit::Post { suppressed: 0 }
    );
}

#[test]
fn the_switch_off_fills_nothing_and_never_reads_the_box() {
    // Call flags, not panicking readers: a reader's panic is caught inside
    // `record_into`, so it would look exactly like a reader never called.
    let sink = Mutex::new(Emitter::new(QUEUE_CAP));
    let box_read = Cell::new(false);
    let instance_read = Cell::new(false);
    let queued = record_into(
        &sink,
        false,
        a_stop(),
        || {
            box_read.set(true);
            known_stats()
        },
        || {
            instance_read.set(true);
            no_instance()
        },
    );
    // The flags first: they are what this test exists to prove.
    assert!(
        !box_read.get(),
        "the box is never read when reporting is off"
    );
    assert!(
        !instance_read.get(),
        "the instance is never read when reporting is off"
    );
    assert!(!queued);
    assert_eq!(sink.lock().expect("lock").len(), 0);
}

#[test]
fn the_switch_on_queues_one_event_with_the_stats_read() {
    let sink = Mutex::new(Emitter::new(QUEUE_CAP));
    assert!(record_into(&sink, true, a_stop(), known_stats, no_instance));
    // Inside the window: counted, not queued, and neither the box nor the
    // instance is read again (call flags: a caught panic would look the same
    // as no call).
    let box_read = Cell::new(false);
    let instance_read = Cell::new(false);
    let queued = record_into(
        &sink,
        true,
        a_stop(),
        || {
            box_read.set(true);
            known_stats()
        },
        || {
            instance_read.set(true);
            no_instance()
        },
    );
    assert!(!box_read.get(), "a suppressed stop does not read the box");
    assert!(
        !instance_read.get(),
        "a suppressed stop does not read the instance"
    );
    assert!(!queued, "a suppressed stop queues nothing");
    let mut em = sink.lock().expect("lock");
    let batch = em.take_batch(usize::MAX);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].session_count_live_claude, Some(12));
    assert_eq!(batch[0].suppressed_count, 0);
}

#[test]
fn a_panicking_reader_queues_nothing_and_does_not_unwind_into_the_guard() {
    let sink = Mutex::new(Emitter::new(QUEUE_CAP));
    let queued = record_into(
        &sink,
        true,
        a_stop(),
        || -> BoxStats { panic!("a gauge read failed") },
        no_instance,
    );
    assert!(!queued);
    assert_eq!(sink.lock().expect("lock").len(), 0);
}

#[test]
fn a_panicking_instance_reader_keeps_the_measured_event_with_a_null_instance() {
    let sink = Mutex::new(Emitter::new(QUEUE_CAP));
    let queued = record_into(&sink, true, a_stop(), known_stats, || {
        panic!("instance read failed")
    });
    assert!(queued, "a failed instance read does not cost the event");
    let batch = sink.lock().expect("lock").take_batch(usize::MAX);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].box_stats["instance"], Value::Null);
    assert_eq!(batch[0].box_stats["counts_scope"], counts_scope());
    assert_eq!(batch[0].box_stats["thread_count"], json!(300));
}

#[test]
fn a_panicking_instance_reader_keeps_the_carried_suppressed_count() {
    // Seed a window two minutes in the past holding 3 suppressed stops, so it
    // has expired by the time `record_into` admits at `Instant::now()`.
    let sink = Mutex::new(Emitter::new(QUEUE_CAP));
    let stop = a_stop();
    let t0 = Instant::now()
        .checked_sub(Duration::from_secs(120))
        .expect("the monotonic clock has run for two minutes");
    {
        let mut em = sink.lock().expect("lock");
        assert_eq!(
            em.admit(&stop, t0, fixed_instant()),
            Admit::Post { suppressed: 0 }
        );
        for s in [5, 10, 15] {
            assert_eq!(
                em.admit(&stop, t0 + Duration::from_secs(s), fixed_instant()),
                Admit::Suppressed
            );
        }
        // `admit` only decides; nothing is queued yet.
        assert_eq!(em.len(), 0);
    }

    let queued = record_into(&sink, true, stop, known_stats, || {
        panic!("instance read failed")
    });
    assert!(queued, "a failed instance read does not cost the event");
    let batch = sink.lock().expect("lock").take_batch(usize::MAX);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].suppressed_count, 3, "the carried count survives");
    assert_eq!(batch[0].box_stats["instance"], Value::Null);
    assert_eq!(batch[0].box_stats["counts_scope"], counts_scope());
}

// ---------------------------------------------------------------------------
// Response triage, per status code
// ---------------------------------------------------------------------------

#[test]
fn a_404_or_405_keeps_the_events_and_backs_off_quietly() {
    for status in [404u16, 405] {
        match triage(status, Some("not found"), 3) {
            Delivery::Requeue { class, backoff, .. } => {
                assert_eq!(class, "route_absent");
                assert_eq!(backoff, Some(Duration::from_secs(300)));
            }
            other => panic!("{status}: {other:?}"),
        }
    }
}

#[test]
fn a_503_keeps_the_events_for_the_next_tick() {
    assert_eq!(
        triage(503, None, 1),
        Delivery::Requeue {
            class: "unavailable",
            backoff: None,
            detail: "HTTP 503".to_string(),
        }
    );
}

#[test]
fn a_401_or_403_keeps_the_events_and_backs_off() {
    for status in [401u16, 403] {
        match triage(status, None, 1) {
            Delivery::Requeue { class, backoff, .. } => {
                assert_eq!(class, "auth");
                assert_eq!(backoff, Some(Duration::from_secs(300)));
            }
            other => panic!("{status}: {other:?}"),
        }
    }
}

#[test]
fn a_422_drops_the_batch() {
    assert_eq!(
        triage(422, Some(r#"{"error":"batch_too_large"}"#), 21),
        Delivery::Drop {
            class: "unprocessable",
            detail: r#"HTTP 422: {"error":"batch_too_large"}"#.to_string(),
        }
    );
    match triage(400, None, 1) {
        Delivery::Drop { class, .. } => assert_eq!(class, "client_error"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_5xx_keeps_the_events_with_a_jittered_backoff() {
    match triage(500, None, 1) {
        Delivery::Requeue { class, backoff, .. } => {
            assert_eq!(class, "server_error");
            let b = backoff.expect("a backoff");
            assert!(
                b >= Duration::from_secs(30) && b <= Duration::from_secs(60),
                "{b:?}"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_clean_200_is_stored_with_nothing_lost() {
    let body = r#"{"received":2,"accepted":2,"stored":1,"duplicate":1,"not_stored":[],
                  "rejected":[],"problems":[],"table_present":true,"persist_error":null}"#;
    assert_eq!(
        triage(200, Some(body), 2),
        Delivery::Stored {
            stored: 1,
            duplicate: 1,
            lost: 0,
            problems: vec![],
        }
    );
}

#[test]
fn a_200_with_a_persist_error_is_a_counted_loss_not_a_store() {
    let body = r#"{"received":2,"accepted":2,"stored":0,"duplicate":0,"not_stored":["a","b"],
                  "rejected":[],"table_present":true,"persist_error":"INSERT failed: boom"}"#;
    assert_eq!(
        triage(200, Some(body), 2),
        Delivery::Stored {
            stored: 0,
            duplicate: 0,
            lost: 2,
            problems: vec!["persist_error: INSERT failed: boom".to_string()],
        }
    );
}

#[test]
fn a_200_with_rejected_events_counts_them_lost() {
    let body = r#"{"received":2,"accepted":1,"stored":1,"duplicate":0,
                  "rejected":[{"index":1,"client_event_id":"b","reason":"unknown lane \"x\""}],
                  "table_present":true,"persist_error":null}"#;
    assert_eq!(
        triage(200, Some(body), 2),
        Delivery::Stored {
            stored: 1,
            duplicate: 0,
            lost: 1,
            problems: vec!["rejected: unknown lane \"x\"".to_string()],
        }
    );
}

#[test]
fn a_200_without_the_table_keeps_the_events() {
    let body = r#"{"received":1,"accepted":1,"stored":0,"duplicate":0,"table_present":false}"#;
    match triage(200, Some(body), 1) {
        Delivery::Requeue { class, backoff, .. } => {
            assert_eq!(class, "table_absent");
            assert_eq!(backoff, Some(Duration::from_secs(300)));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_200_that_is_not_the_documented_outcome_is_unknown() {
    assert!(matches!(
        triage(200, Some("ok"), 1),
        Delivery::Unknown { .. }
    ));
    assert!(matches!(triage(200, None, 1), Delivery::Unknown { .. }));
    assert!(matches!(
        triage(200, Some("{}"), 1),
        Delivery::Unknown { .. }
    ));
}

// ---------------------------------------------------------------------------
// apply: what each outcome does to the queue
// ---------------------------------------------------------------------------

#[test]
fn a_requeue_keeps_the_batch_and_arms_the_backoff() {
    let mut em = Emitter::new(QUEUE_CAP);
    em.push(event("a"));
    em.push(event("b"));
    let batch = em.take_batch(MAX_BATCH);
    let now = Instant::now();
    let lines = em.apply(triage(404, None, 2), batch, now);
    assert_eq!(em.len(), 2);
    assert!(em.backing_off(now + Duration::from_secs(299)));
    assert!(!em.backing_off(now + Duration::from_secs(300)));
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].0, LogLevel::Info);
    // The same failure class logs once, not every tick.
    let batch = em.take_batch(MAX_BATCH);
    assert!(em.apply(triage(404, None, 2), batch, now).is_empty());
}

#[test]
fn a_second_outage_after_a_recovery_is_logged_again() {
    let mut em = Emitter::new(QUEUE_CAP);
    let now = Instant::now();
    let ok = r#"{"stored":1,"duplicate":0,"table_present":true,"persist_error":null}"#;
    em.push(event("a"));
    let b = em.take_batch(1);
    assert_eq!(em.apply(triage(404, None, 1), b, now).len(), 1);
    let b = em.take_batch(1);
    assert_eq!(
        em.apply(triage(200, Some(ok), 1), b, now),
        vec![(
            LogLevel::Debug,
            "coord stored 1, duplicate 0 pressure-stop event(s)".to_string()
        )]
    );
    em.push(event("b"));
    let b = em.take_batch(1);
    let lines = em.apply(triage(404, None, 1), b, now);
    assert_eq!(lines.len(), 1, "the outage after a recovery is news");
}

#[test]
fn a_drop_counts_the_batch_into_the_next_events_dropped_before() {
    let mut em = Emitter::new(QUEUE_CAP);
    em.push(event("a"));
    em.push(event("b"));
    let batch = em.take_batch(MAX_BATCH);
    let lines = em.apply(triage(422, None, 2), batch, Instant::now());
    assert_eq!(lines[0].0, LogLevel::Warn);
    assert_eq!(em.len(), 0);
    assert_eq!(em.pending_dropped(), 2);
    em.push(event("c"));
    assert_eq!(em.take_batch(1)[0].dropped_before, 2);
}

#[test]
fn a_persist_failure_is_logged_loudly_and_counted() {
    let mut em = Emitter::new(QUEUE_CAP);
    em.push(event("a"));
    let batch = em.take_batch(MAX_BATCH);
    let body = r#"{"stored":0,"duplicate":0,"table_present":true,"persist_error":"boom"}"#;
    let lines = em.apply(triage(200, Some(body), 1), batch, Instant::now());
    assert_eq!(lines[0].0, LogLevel::Warn);
    assert_eq!(em.pending_dropped(), 1);
    assert!(!em.backing_off(Instant::now()));
}

// ---------------------------------------------------------------------------
// CI headroom: the single author of the verdict, quoted as a stop
// ---------------------------------------------------------------------------

#[test]
fn the_commit_term_quotes_the_defer_floor_in_bytes() {
    let h = Headroom {
        commit_available_bytes: Some(2 * GIB),
        ..Headroom::default()
    };
    let term = headroom_defer_term(h);
    assert_eq!(
        term,
        Some(HeadroomTerm::Commit {
            free_bytes: 2 * GIB,
            floor_bytes: 8 * GIB,
        })
    );
    let stop = ci_headroom_stop(term.expect("tripped"));
    assert_eq!(
        stop.reading,
        StopReading {
            lane: StopLane::MemoryFreeCommit,
            guard_lane: "host",
            observed: Some(2 * GIB),
            limit: Some(8 * GIB),
        }
    );
    assert_eq!(
        stop.reason.as_deref(),
        Some("ci_headroom:commit:2147483648_under_8589934592")
    );
    assert_eq!(stop.kind, StopKind::DeferredCiJob);
    assert_eq!(stop.what, WhatClass::CiJob);
    assert_eq!(stop.severity, Severity::Warn);
    assert_eq!(stop.extra, json!({"ci_headroom_term": "commit"}));
}

#[test]
fn the_swap_term_quotes_half_the_ceiling() {
    let h = Headroom {
        swap_total_bytes: Some(10 * GIB),
        swap_used_bytes: Some(6 * GIB),
        ..Headroom::default()
    };
    assert_eq!(
        headroom_defer_term(h),
        Some(HeadroomTerm::Swap {
            used_bytes: 6 * GIB,
            limit_bytes: 5 * GIB,
        })
    );
    // Swap USED over a ceiling share is not "free commit under a floor": the
    // columns stay null and the numbers ride box_stats.
    let stop = ci_headroom_stop(headroom_defer_term(h).expect("tripped"));
    assert_eq!(stop.reading.lane, StopLane::MemoryFreeCommit);
    assert_eq!(stop.reading.observed, None);
    assert_eq!(stop.reading.limit, None);
    assert_eq!(
        stop.extra,
        json!({
            "ci_headroom_term": "swap",
            "swap_used_bytes": 6 * GIB,
            "swap_defer_bytes": 5 * GIB,
        })
    );
}

#[test]
fn the_saturation_term_is_the_thread_class() {
    let h = Headroom {
        saturation: Saturation::threads(Some(900), Some(1000), SaturationSource::Cgroup),
        ..Headroom::default()
    };
    let term = headroom_defer_term(h).expect("tripped");
    assert_eq!(
        term,
        HeadroomTerm::Saturation {
            used: 900,
            limit: 800,
            counter: "threads",
        }
    );
    let stop = ci_headroom_stop(term);
    assert_eq!(
        stop.reading,
        StopReading {
            lane: StopLane::ThreadPressure,
            guard_lane: "threads",
            observed: Some(900),
            limit: Some(800),
        }
    );
    assert_eq!(
        stop.reason.as_deref(),
        Some("ci_headroom:saturation:900_over_800")
    );
    assert_eq!(
        stop.extra,
        json!({"ci_headroom_term": "saturation", "saturation_counter": "threads"})
    );
    // A PID ceiling says so rather than passing for threads.
    let pids = Headroom {
        saturation: Saturation::pids(Some(90), Some(100), SaturationSource::Cgroup),
        ..Headroom::default()
    };
    assert_eq!(
        headroom_defer_term(pids),
        Some(HeadroomTerm::Saturation {
            used: 90,
            limit: 80,
            counter: "pids",
        })
    );
}

#[test]
fn a_box_with_headroom_or_no_readings_is_no_term_and_no_defer() {
    let calm = Headroom {
        commit_available_bytes: Some(40 * GIB),
        swap_total_bytes: Some(10 * GIB),
        swap_used_bytes: Some(GIB),
        saturation: Saturation::threads(Some(100), Some(1000), SaturationSource::Cgroup),
        session_warn_floor_bytes: None,
    };
    assert_eq!(headroom_defer_term(calm), None);
    assert!(!headroom_defers(calm));
    assert_eq!(headroom_defer_term(Headroom::default()), None);
    assert!(!headroom_defers(Headroom::default()));
}

// ---------------------------------------------------------------------------
// Wiring: each hook site calls the recorder, in production code
// ---------------------------------------------------------------------------

/// The text of one function: from its definition `signature` (unique in the
/// file, so a test function can never be the match) to the first `}` at
/// column 0 after it. Line endings are tolerated either way.
fn fn_body<'a>(src: &'a str, signature: &str) -> &'a str {
    let start = src
        .find(signature)
        .unwrap_or_else(|| panic!("`{signature}` must exist"));
    assert_eq!(
        src.matches(signature).count(),
        1,
        "`{signature}` must name exactly one definition"
    );
    let rest = src.get(start..).unwrap_or("");
    let end = rest
        .find("\n}\n")
        .or_else(|| rest.find("\n}\r\n"))
        .map_or(rest.len(), |e| e + 2);
    rest.get(..end).unwrap_or(rest)
}

#[test]
fn admit_spawn_records_its_critical_refusal_before_returning_it() {
    // `admit_spawn` is a thin wrapper over `admit_spawn_observed`, which keeps
    // the refusal's observation typed; the verdict, the record and the refusal
    // text all live in the observed form.
    let src = include_str!("../resource_guard.rs");
    let wrapper = fn_body(src, "pub(crate) fn admit_spawn(");
    assert!(
        wrapper.contains("admit_spawn_observed(what, resource_override, app)"),
        "admit_spawn delegates to admit_spawn_observed"
    );
    let observed = fn_body(src, "pub(crate) fn admit_spawn_observed(");
    assert!(
        observed
            .contains("admit_verdict_observed(probe_for_spawn(), what, resource_override, app)"),
        "admit_spawn_observed runs the ladder over a fresh probe"
    );
    let body = fn_body(src, "pub(crate) fn admit_verdict_observed(");
    let record = body
        .find("pressure_stop::record_observation(")
        .expect("admit_spawn records its refusal");
    let refusal = body
        .rfind("message: critical_refusal(what, &observation)")
        .expect("admit_spawn refuses");
    assert!(
        record < refusal,
        "the stop is recorded before the refusal returns"
    );
    assert!(body.contains("StopKind::RefusedSpawn"));
    assert!(body.contains("WhatClass::from_spawn_noun(what)"));
    // Exactly one: the override and warn arms proceed, and are not stops.
    assert_eq!(
        body.matches("pressure_stop::record_observation(").count(),
        1
    );
}

#[test]
fn precheck_spawn_records_its_critical_refusal() {
    let src = include_str!("../resource_guard.rs");
    let body = fn_body(src, "pub(crate) fn precheck_spawn(");
    assert_eq!(
        body.matches("pressure_stop::record_observation(").count(),
        1
    );
    assert!(body.contains("StopKind::RefusedSpawn"));
}

#[test]
fn admit_launch_records_a_deferred_launch() {
    let src = include_str!("../agent_runtime.rs");
    let body = fn_body(src, "fn admit_launch(");
    assert!(body.contains("pressure_stop::record_observation("));
    assert!(body.contains("StopKind::DeferredLaunch"));
    assert!(body.contains("WhatClass::CoordLaunch"));
}

#[test]
fn the_continuation_load_pressure_arm_records_a_deferred_continuation() {
    let src = include_str!("../agent_runtime.rs");
    let body = fn_body(src, "async fn run_gate_continuation_inner(");
    let arm = body
        .find("ContinuationGuard::LoadPressure {")
        .expect("the load-pressure arm exists");
    let tail = body.get(arm..).unwrap_or("");
    let record = tail
        .find("StopKind::DeferredContinuation")
        .expect("the arm records the stop");
    let defer = tail
        .find("defer_continuation_unclaimed(")
        .expect("the arm defers");
    assert!(record < defer, "recorded before the deferral returns");
    assert!(tail.contains("WhatClass::GateContinuation"));
}

#[test]
fn the_ci_headroom_defer_records_and_the_at_cap_defer_does_not() {
    let src = include_str!("../ci_node/admission.rs");
    let body = fn_body(src, "fn admit(payload: CiDispatchPayload");
    let gate = body
        .find("if !at_cap {")
        .expect("the at-cap defer is excluded");
    let record = body
        .find("pressure_stop::record_ci_headroom(term)")
        .expect("the headroom defer records");
    assert!(gate < record);
    // `admission_decision` stays pure: no recorder inside it.
    let decision = fn_body(src, "pub(crate) fn admission_decision(");
    assert!(!decision.contains("pressure_stop"));
}

#[test]
fn a_flush_with_reporting_off_discards_before_it_can_post() {
    let src = include_str!("../pressure_stop.rs");
    let body = fn_body(src, "pub(crate) async fn flush(");
    let refresh = body
        .find("refresh_enabled_from_settings();")
        .expect("the switch is re-read");
    let off = body.find("if !enabled() {").expect("the off arm");
    let clear = body
        .find("lock_emitter().clear();")
        .expect("the off arm clears");
    let deliver = body.find("flush_to(").expect("the post");
    assert!(refresh < off && off < clear && clear < deliver);
    let post_half = fn_body(src, "pub(crate) async fn flush_to(");
    let take = post_half.find("take_batch(MAX_BATCH)").expect("the batch");
    let post = post_half.find("send_batch(").expect("the post");
    assert!(take < post);
    let set = fn_body(src, "pub(crate) fn set_enabled(");
    assert!(
        set.contains("lock_emitter().clear();"),
        "switching off empties the queue"
    );
}

/// `fn_body` with comment lines dropped, so prose that names a gate can
/// neither satisfy nor trip a needle.
fn code_of(body: &str) -> String {
    body.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_flusher_not_the_republisher_delivers_the_queue() {
    // Gone from the gated, machine-wide republisher…
    let fleet = include_str!("../fleet.rs");
    let republisher = code_of(fn_body(fleet, "pub fn spawn_budget_republisher("));
    assert!(republisher.contains("resource_sample::publish_once().await"));
    assert!(!republisher.contains("pressure_stop::flush"));
    assert!(!republisher.contains("pressure_stop::refresh_enabled_from_settings"));
    // …and present in the per-instance flusher, the switch read as SET before
    // the loop's first tick.
    let src = include_str!("../pressure_stop.rs");
    let flusher = code_of(fn_body(src, "pub(crate) fn spawn_flusher("));
    let refresh = flusher
        .find("refresh_enabled_from_settings();")
        .expect("the switch is read at start");
    let loop_start = flusher.find("loop {").expect("the loop");
    let flush = flusher.find("flush().await").expect("the flush");
    assert!(refresh < loop_start && loop_start < flush);
    assert!(flusher.contains("spawn_supervised_with_heartbeat("));
    assert!(flusher.contains("\"pressure_stop.flusher\""));
    assert!(flusher.contains("resource_sample::sample_interval_secs()"));
    assert!(flusher.contains("resource_sample::jittered_sleep(sample_secs)"));
}

/// The spellings an instance gate takes in this codebase: every
/// instance-identity predicate `instance.rs` / `instance_env.rs` serve, plus
/// the env vars they read.
const INSTANCE_GATES: [&str; 15] = [
    "owns_shared_root_state",
    "machine_state_publish_allowed",
    "is_secondary",
    "data_subdir",
    "instance_name",
    "instance_root",
    "primary_port",
    "runner_kind",
    "shares_primary_settings",
    "rooted_instance_id",
    "get_mcp_api_port",
    "QONTINUI_INSTANCE_NAME",
    "QONTINUI_INSTANCE_ROOT",
    "QONTINUI_PRIMARY_PORT",
    "QONTINUI_PORT",
];

/// [`code_of`] with every log-macro invocation (`trace!`/`debug!`/`info!`/
/// `warn!`/`error!`, to its matching `)`) removed: a log line may NAME the
/// instance, and naming is not gating.
fn gate_code_of(body: &str) -> String {
    let code = code_of(body);
    let mut out = String::with_capacity(code.len());
    let mut rest = code.as_str();
    loop {
        let next = ["trace!(", "debug!(", "info!(", "warn!(", "error!("]
            .iter()
            .filter_map(|m| rest.find(m).map(|i| (i, m.len())))
            .min_by_key(|(i, _)| *i);
        let Some((at, len)) = next else {
            out.push_str(rest);
            return out;
        };
        out.push_str(rest.get(..at).unwrap_or(""));
        let args = rest.get(at + len..).unwrap_or("");
        // A macro that never closes fails the scan rather than swallowing the
        // rest of the body (and any gate in it).
        let end = macro_args_end(args)
            .unwrap_or_else(|| panic!("gate scan: an unclosed log macro in:\n{args}"));
        rest = args.get(end..).unwrap_or("");
    }
}

/// The byte index just past the `)` closing a macro whose `(` is already
/// consumed, or `None` when it never closes. Parens are counted OUTSIDE
/// literals: strings (escapes honoured), raw strings (`r"…"`, `r#"…"#`, any
/// number of hashes, `b`/`br` prefixes) and char literals (`'x'`, `'\n'`,
/// `'\''`, `'"'`, `'('`) are opaque spans. A lifetime (`'static`) has no
/// closing quote and is skipped as a single `'`.
fn macro_args_end(args: &str) -> Option<usize> {
    let cs: Vec<(usize, char)> = args.char_indices().collect();
    let at = |k: usize| cs.get(k).map(|&(_, c)| c);
    let ident = |k: Option<usize>| {
        k.and_then(|k| at(k))
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
    };
    // `r` begins a raw-string prefix when it starts a token, or follows a
    // token-starting `b`.
    let raw_prefix = |k: usize| {
        !ident(k.checked_sub(1)) || (at(k.wrapping_sub(1)) == Some('b') && !ident(k.checked_sub(2)))
    };
    let mut depth = 1usize;
    let mut k = 0;
    while let Some(c) = at(k) {
        match c {
            '"' => {
                k += 1;
                loop {
                    match at(k)? {
                        '\\' => k += 2,
                        '"' => break,
                        _ => k += 1,
                    }
                }
                k += 1;
            }
            'r' if raw_prefix(k) => {
                let mut j = k + 1;
                while at(j) == Some('#') {
                    j += 1;
                }
                let hashes = j - k - 1;
                if at(j) != Some('"') {
                    k += 1;
                    continue;
                }
                // Find `"` followed by `hashes` `#`s.
                j += 1;
                loop {
                    if at(j)? == '"' && (1..=hashes).all(|h| at(j + h) == Some('#')) {
                        break;
                    }
                    j += 1;
                }
                k = j + 1 + hashes;
            }
            '\'' => {
                if at(k + 1) == Some('\\') {
                    // An escaped char: skip the escape, then to the closing
                    // quote (`'\u{..}'` included).
                    let mut j = k + 3;
                    while at(j)? != '\'' {
                        j += 1;
                    }
                    k = j + 1;
                } else if at(k + 2) == Some('\'') {
                    k += 3;
                } else {
                    // A lifetime.
                    k += 1;
                }
            }
            '(' => {
                depth += 1;
                k += 1;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return cs.get(k).map(|&(i, c)| i + c.len_utf8());
                }
                k += 1;
            }
            _ => k += 1,
        }
    }
    None
}

#[test]
fn gate_code_of_drops_log_lines_and_keeps_code() {
    let body = concat!(
        "info!(\n    instance = ?data_subdir_quiet(),\n    \"a (b)\"\n);\n",
        "if is_secondary() {\n    warn!(\"x\");\n}",
    );
    let code = gate_code_of(body);
    assert!(!code.contains("data_subdir_quiet"));
    assert!(!code.contains("warn!"));
    assert!(code.contains("if is_secondary() {"));
}

#[test]
fn gate_code_of_skips_parens_and_escaped_quotes_inside_strings() {
    // An unbalanced `(` and an escaped quote inside the message: the gate
    // after the log line must still be seen.
    let body = concat!(
        "warn!(\"unbalanced ( and a \\\" quote\");\n",
        "if is_secondary() { return; }",
    );
    let code = gate_code_of(body);
    assert!(!code.contains("unbalanced"));
    assert!(code.contains("if is_secondary() { return; }"));
}

#[test]
fn gate_code_of_treats_char_literals_and_raw_strings_as_opaque() {
    // Each log line hides a quote, paren or backslash that a naive matcher
    // would misread; the gate after it must still be found.
    let cases: [(&str, &str); 9] = [
        ("char", r###"info!("MARK {}", 'x');"###),
        ("escaped char", r###"info!("MARK {}", '\n');"###),
        ("escaped quote char", r###"info!("MARK {}", '\'');"###),
        ("double-quote char", r###"info!("MARK {}", '"');"###),
        ("paren char", r###"info!("MARK {}", '(');"###),
        ("lifetime", r###"info!("MARK {}", x as &'static str);"###),
        ("raw string", r###"info!(r"MARK ( \");"###),
        ("raw string, one hash", r###"info!(r#"MARK " ( "#);"###),
        ("raw string, two hashes", r###"info!(r##"MARK "# ( "##);"###),
    ];
    for (what, line) in cases {
        let body = format!("{line}\nif is_secondary() {{ return; }}");
        let code = gate_code_of(&body);
        assert!(!code.contains("MARK"), "{what}: the log line is dropped");
        assert!(
            code.contains("if is_secondary() { return; }"),
            "{what}: the gate after it is still seen, got {code:?}"
        );
    }
}

#[test]
#[should_panic(expected = "unclosed log macro")]
fn gate_code_of_fails_on_a_log_macro_that_never_closes() {
    gate_code_of("info!(\"never closed\"\nif is_secondary() { return; }");
}

/// The claim is LITERAL: no instance gate is spelled in the flusher's three
/// bodies or between the fleet-heartbeat thread's start and the call that
/// starts it (log lines aside — naming is not gating). A gate reached
/// transitively, inside a callee, is outside a source scan's reach.
#[test]
fn no_literal_instance_gate_in_the_flusher_or_at_its_start_site() {
    let src = include_str!("../pressure_stop.rs");
    // The loop, and the delivery it runs each tick: a gate in any of the three
    // would silence every secondary again.
    for signature in [
        "pub(crate) fn spawn_flusher(",
        "pub(crate) async fn flush(",
        "pub(crate) async fn flush_to(",
    ] {
        let body = gate_code_of(fn_body(src, signature));
        for gate in INSTANCE_GATES {
            assert!(!body.contains(gate), "`{signature}` is gated on {gate}");
        }
    }
    let fleet = include_str!("../fleet.rs");
    let republisher = code_of(fn_body(fleet, "pub fn spawn_budget_republisher("));
    assert!(
        republisher
            .contains("machine_state_publish_allowed(crate::instance::owns_shared_root_state())"),
        "the machine-wide republisher must stay primary-only"
    );

    // The start site: on the ungated `fleet-heartbeat` thread, beside the
    // republisher, with no gate between the thread's start and the call.
    // The window opens at the thread's whole STATEMENT, and that statement
    // must sit directly in `run_app`'s body (4-space indent, no enclosing
    // block), so neither a gate wrapping `std::thread::Builder::new()` nor one
    // inside the thread closure can pass.
    let main = include_str!("../main.rs");
    let name = main
        .find(".name(\"fleet-heartbeat\".to_string())")
        .expect("the fleet-heartbeat thread");
    let statement = "\n    std::thread::Builder::new()";
    let thread = main
        .get(..name)
        .and_then(|head| head.rfind(statement))
        .expect("the fleet-heartbeat thread's statement")
        + 1;
    assert!(
        main.get(thread + statement.len() - 1..name)
            .is_some_and(|gap| gap.trim().is_empty()),
        "the statement directly opens the fleet-heartbeat builder"
    );
    let enclosing_fn = main
        .get(..thread)
        .and_then(|head| head.rfind("\nfn ").or_else(|| head.rfind("\npub fn ")))
        .expect("an enclosing fn");
    assert!(
        main.get(enclosing_fn..thread)
            .is_some_and(|h| h.starts_with("\nfn run_app(") && !h.contains("\n}")),
        "the fleet-heartbeat thread is started straight from run_app"
    );
    let start = main
        .find("pressure_stop::spawn_flusher();")
        .expect("main.rs starts the flusher");
    assert_eq!(main.matches("pressure_stop::spawn_flusher();").count(), 1);
    let republisher_start = main
        .find("fleet::spawn_budget_republisher(fleet::MachineRole::Agent);")
        .expect("the republisher start");
    assert!(thread < republisher_start && republisher_start < start);
    let between = gate_code_of(main.get(thread..start).unwrap_or(""));
    for gate in INSTANCE_GATES {
        assert!(
            !between.contains(gate),
            "the flusher's start site sits behind {gate}"
        );
    }
}

// ---------------------------------------------------------------------------
// Which instance refused
// ---------------------------------------------------------------------------

/// The scope every instance declares — the primary's counts are its own
/// process's too.
fn counts_scope() -> Value {
    json!({
        "instance": [
            "session_count_terminal",
            "session_count_live_claude",
            "active_ci_runners",
            "ci_jobs_queued",
            "thread_count",
        ],
        "box": ["free_commit_bytes"],
    })
}

#[test]
fn a_primary_names_itself_and_scopes_its_counts_to_its_process() {
    let facts = instance_box_stats(true, None);
    assert_eq!(
        Value::Object(facts),
        json!({
            "instance": {"kind": "primary", "id": null},
            "counts_scope": counts_scope(),
        })
    );
}

#[test]
fn a_secondary_names_its_subdir_and_scopes_its_counts_the_same_way() {
    let facts = instance_box_stats(false, Some("instance-spawn-test-1".to_string()));
    assert_eq!(
        Value::Object(facts),
        json!({
            "instance": {"kind": "secondary", "id": "instance-spawn-test-1"},
            "counts_scope": counts_scope(),
        })
    );
}

#[test]
fn record_merges_this_instance_from_the_allowlisted_token() {
    let src = include_str!("../pressure_stop.rs");
    let body = code_of(fn_body(src, "pub(crate) fn collect_box_stats("));
    // The instance facts are merged by `record` (last), not read here.
    assert!(!body.contains("this_instance_box_stats"));
    let record = code_of(fn_body(src, "pub(crate) fn record("));
    assert!(record.contains("this_instance_box_stats,"));
    let here = code_of(fn_body(src, "pub(crate) fn this_instance_box_stats("));
    let flat = here.split_whitespace().collect::<Vec<_>>().join("");
    let needle = concat!(
        "instance_box_stats(crate::instance::owns_shared_root_state(),",
        "crate::instance::data_subdir_quiet(),",
    );
    assert!(flat.contains(needle));
    // The quiet resolver: `data_subdir()` re-logs a nameless secondary's
    // supervisor-bug `error!` on every call.
    assert!(!flat.contains("instance::data_subdir()"));
    // Never the raw name or root path.
    for body in [&body, &here, &record] {
        assert!(!body.contains("instance_name"));
        assert!(!body.contains("instance_root"));
        assert!(!body.contains("QONTINUI_INSTANCE_NAME"));
    }
}

#[test]
fn an_extra_cannot_override_the_instance_facts_on_either_path() {
    let forged = json!({
        "instance": {"kind": "primary", "id": null},
        "counts_scope": "box",
        "observed_is_projection": true,
    });
    let secondary = instance_box_stats(false, Some("instance-spawn-test-3".to_string()));
    let stop = Stop {
        extra: forged,
        ..a_stop()
    };

    // Measured: record_into.
    let sink = Mutex::new(Emitter::new(QUEUE_CAP));
    assert!(record_into(&sink, true, stop.clone(), known_stats, || {
        secondary.clone()
    }));
    let measured = sink.lock().expect("lock").take_batch(1);

    // Trailing: the same stop coalesced, then its window expires.
    let mut em = Emitter::new(QUEUE_CAP);
    let t0 = Instant::now();
    assert_eq!(
        em.admit(&stop, t0, fixed_instant()),
        Admit::Post { suppressed: 0 }
    );
    assert_eq!(
        em.admit(&stop, t0 + Duration::from_secs(5), fixed_instant()),
        Admit::Suppressed
    );
    assert_eq!(
        queue_trailing_for(&mut em, t0 + Duration::from_secs(60), || secondary.clone()),
        1
    );
    let trailing = em.take_batch(1);

    for (path, ev) in [("measured", &measured[0]), ("trailing", &trailing[0])] {
        assert_eq!(
            ev.box_stats["instance"],
            json!({"kind": "secondary", "id": "instance-spawn-test-3"}),
            "{path}: the extra's `instance` must not win"
        );
        assert_eq!(
            ev.box_stats["counts_scope"],
            counts_scope(),
            "{path}: the extra's `counts_scope` must not win"
        );
        // The rest of the extra still lands.
        assert_eq!(
            ev.box_stats["observed_is_projection"],
            json!(true),
            "{path}"
        );
    }
}

#[test]
fn a_trailing_event_names_its_instance_too() {
    let stop = a_stop();
    let storm = |em: &mut Emitter, t0: Instant| {
        assert_eq!(
            em.admit(&stop, t0, fixed_instant()),
            Admit::Post { suppressed: 0 }
        );
        assert_eq!(
            em.admit(&stop, t0 + Duration::from_secs(5), fixed_instant()),
            Admit::Suppressed
        );
    };

    // A secondary's trailing event: its instance, and its counts marked
    // per-instance like every measured event it sends.
    let mut em = Emitter::new(QUEUE_CAP);
    let t0 = Instant::now();
    storm(&mut em, t0);
    let secondary = instance_box_stats(false, Some("instance-spawn-test-9".to_string()));
    assert_eq!(
        queue_trailing_for(&mut em, t0 + Duration::from_secs(60), || secondary.clone()),
        1
    );
    let ev = &em.take_batch(usize::MAX)[0];
    assert_eq!(ev.box_stats["trailing"], json!(true));
    assert_eq!(
        ev.box_stats["instance"],
        json!({"kind": "secondary", "id": "instance-spawn-test-9"})
    );
    assert_eq!(ev.box_stats["counts_scope"], counts_scope());

    // A primary's: its instance, and the same per-process scope.
    let mut em = Emitter::new(QUEUE_CAP);
    storm(&mut em, t0);
    let primary = instance_box_stats(true, None);
    assert_eq!(
        queue_trailing_for(&mut em, t0 + Duration::from_secs(60), || primary.clone()),
        1
    );
    let ev = &em.take_batch(usize::MAX)[0];
    assert_eq!(
        ev.box_stats["instance"],
        json!({"kind": "primary", "id": null})
    );
    assert_eq!(ev.box_stats["counts_scope"], counts_scope());

    // And the process-level door carries this process's facts.
    let mut em = Emitter::new(QUEUE_CAP);
    storm(&mut em, t0);
    assert_eq!(queue_trailing(&mut em, t0 + Duration::from_secs(60)), 1);
    let ev = &em.take_batch(usize::MAX)[0];
    assert!(ev.box_stats["instance"]["kind"].is_string());
    assert_eq!(ev.box_stats["counts_scope"], counts_scope());
    // A trailing event classifies thread_count / free_commit_bytes, so it
    // carries them: null, with the reason.
    assert_eq!(ev.box_stats["thread_count"], Value::Null);
    assert_eq!(ev.box_stats["free_commit_bytes"], Value::Null);
    assert!(ev.box_stats["unknown"]["thread_count"].is_string());
    assert!(ev.box_stats["unknown"]["free_commit_bytes"].is_string());

    // The reader runs only when a window trails (a call flag: a caught panic
    // would look the same as no call)…
    let mut em = Emitter::new(QUEUE_CAP);
    let read = Cell::new(false);
    assert_eq!(
        queue_trailing_for(&mut em, t0, || {
            read.set(true);
            no_instance()
        }),
        0
    );
    assert!(!read.get(), "nothing trails, so the instance is not read");

    // …and a panicking one costs the instance facts (null), never the
    // trailing event or its count: three suppressed stops trail as one event
    // carrying the other two.
    assert_eq!(
        em.admit(&stop, t0, fixed_instant()),
        Admit::Post { suppressed: 0 }
    );
    for s in [5, 10, 15] {
        assert_eq!(
            em.admit(&stop, t0 + Duration::from_secs(s), fixed_instant()),
            Admit::Suppressed
        );
    }
    assert_eq!(
        queue_trailing_for(&mut em, t0 + Duration::from_secs(60), || {
            panic!("instance read failed")
        }),
        1
    );
    let ev = &em.take_batch(usize::MAX)[0];
    assert_eq!(ev.box_stats["instance"], Value::Null);
    assert_eq!(ev.box_stats["counts_scope"], counts_scope());
    assert_eq!(ev.box_stats["trailing"], json!(true));
    assert_eq!(ev.suppressed_count, 2);
}

// ---------------------------------------------------------------------------
// Delivery against a fake coord
// ---------------------------------------------------------------------------

mod fake_coord {
    use super::*;
    use axum::extract::State as AxumState;
    use axum::http::StatusCode as AxumStatus;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio::sync::Mutex as TokMutex;

    #[derive(Default)]
    struct Recorder {
        bodies: Vec<Value>,
        /// Answer 404 (route not deployed) while this is true.
        route_absent: bool,
        /// Answer 403 `auth_required` to a request with no `Authorization`
        /// header, as coord's `FleetPrincipal` extractor does
        /// (qontinui-coord `fleet_principal.rs`, `no_auth_rejects_403_auth_required`).
        require_bearer: bool,
        /// Whether each request carried an `Authorization` header.
        authorized: Vec<bool>,
        /// The path each request was posted to.
        paths: Vec<String>,
    }

    async fn spawn(rec: Arc<TokMutex<Recorder>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app: Router = Router::new()
            .route(
                "/coord/devices/{device_id}/resource-stop",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<Recorder>>>,
                     uri: axum::http::Uri,
                     headers: axum::http::HeaderMap,
                     Json(body): Json<Value>| async move {
                        let mut g = state.lock().await;
                        g.paths.push(uri.path().to_string());
                        let has_bearer = headers.contains_key(axum::http::header::AUTHORIZATION);
                        g.authorized.push(has_bearer);
                        if g.require_bearer && !has_bearer {
                            return (
                                AxumStatus::FORBIDDEN,
                                Json(json!({"error": "auth_required"})),
                            )
                                .into_response();
                        }
                        if g.route_absent {
                            return (AxumStatus::NOT_FOUND, "no route").into_response();
                        }
                        let n = body["events"].as_array().map_or(0, Vec::len);
                        g.bodies.push(body);
                        (
                            AxumStatus::OK,
                            Json(json!({
                                "received": n, "accepted": n, "stored": n, "duplicate": 0,
                                "not_stored": [], "rejected": [], "problems": [],
                                "table_present": true, "persist_error": null,
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .with_state(rec);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn a_404_degrades_quietly_then_the_same_events_land_once_the_route_exists() {
        let rec = Arc::new(TokMutex::new(Recorder {
            route_absent: true,
            ..Recorder::default()
        }));
        let base = spawn(rec.clone()).await;
        let url = stop_url(&base, "11111111-1111-1111-1111-111111111111");
        assert_eq!(
            url,
            format!("{base}/coord/devices/11111111-1111-1111-1111-111111111111/resource-stop")
        );
        let client = reqwest::Client::new();

        let mut em = Emitter::new(QUEUE_CAP);
        em.push(event("e1"));
        let now = Instant::now();

        let batch = em.take_batch(MAX_BATCH);
        let delivery = send_batch(&client, &url, &batch).await;
        assert!(matches!(
            delivery,
            Delivery::Requeue {
                class: "route_absent",
                ..
            }
        ));
        em.apply(delivery, batch, now);
        assert_eq!(em.len(), 1, "a 404 keeps the event");
        assert_eq!(em.pending_dropped(), 0, "a 404 is not a loss");

        rec.lock().await.route_absent = false;
        let batch = em.take_batch(MAX_BATCH);
        let delivery = send_batch(&client, &url, &batch).await;
        assert_eq!(
            delivery,
            Delivery::Stored {
                stored: 1,
                duplicate: 0,
                lost: 0,
                problems: vec![],
            }
        );
        em.apply(delivery, batch, now);
        assert_eq!(em.len(), 0);

        let bodies = rec.lock().await.bodies.clone();
        assert_eq!(bodies.len(), 1);
        let sent = &bodies[0]["events"][0];
        assert_eq!(sent["client_event_id"], json!("e1"));
        assert_eq!(sent["stop_kind"], json!("refused_spawn"));
        assert_eq!(sent["guard_lane"], json!("host"));
        assert_eq!(sent["session_count_live_claude"], Value::Null);
        // The body carries only the batch: the path is the device's identity.
        assert_eq!(
            bodies[0]
                .as_object()
                .map(|o| o.keys().cloned().collect::<Vec<_>>()),
            Some(vec!["events".to_string()])
        );
    }

    /// A local emitter holding one stop tagged with a SECONDARY's instance
    /// facts, merged by `record_into` exactly as `record` merges this
    /// process's.
    fn secondary_sink() -> std::sync::Mutex<Emitter> {
        let sink = std::sync::Mutex::new(Emitter::new(QUEUE_CAP));
        let secondary = instance_box_stats(false, Some("instance-spawn-test-7".to_string()));
        assert!(record_into(&sink, true, a_stop(), unknown_stats, || {
            secondary
        }));
        sink
    }

    #[tokio::test]
    async fn flush_to_posts_a_secondary_tagged_stop_to_the_devices_route() {
        let _amb = crate::test_env::isolated_ambient();
        let rec = Arc::new(TokMutex::new(Recorder::default()));
        let base = spawn(rec.clone()).await;
        let url = stop_url(&base, "22222222-2222-2222-2222-222222222222");
        let client = reqwest::Client::new();
        let sink = secondary_sink();

        // The same posting half `flush` (the flusher loop's tick) runs.
        assert_eq!(flush_to(&sink, &client, &url).await, 1);
        assert_eq!(sink.lock().expect("lock").len(), 0, "stored, so dequeued");

        let bodies = rec.lock().await.bodies.clone();
        assert_eq!(bodies.len(), 1, "coord received exactly one batch");
        let sent = &bodies[0]["events"][0];
        assert_eq!(sent["stop_kind"], json!("refused_spawn"));
        assert_eq!(
            sent["box_stats"]["instance"],
            json!({"kind": "secondary", "id": "instance-spawn-test-7"})
        );
        assert_eq!(sent["box_stats"]["counts_scope"], counts_scope());

        // Nothing left: the next tick posts nothing.
        assert_eq!(flush_to(&sink, &client, &url).await, 0);
        assert_eq!(rec.lock().await.bodies.len(), 1);
    }

    #[tokio::test]
    async fn flush_to_requeues_a_secondary_tagged_stop_refused_for_no_bearer() {
        // The fixture points secure storage at an empty dir, so no device JWT
        // resolves — the position a runner with no bearer (a rooted subject,
        // say) is in. The fake answers a bearer-less POST 403
        // `auth_required`, as coord's `FleetPrincipal` extractor does.
        let _amb = crate::test_env::isolated_ambient();
        let rec = Arc::new(TokMutex::new(Recorder {
            require_bearer: true,
            ..Recorder::default()
        }));
        let base = spawn(rec.clone()).await;
        let url = stop_url(&base, "33333333-3333-3333-3333-333333333333");
        let client = reqwest::Client::new();
        let sink = secondary_sink();

        assert_eq!(flush_to(&sink, &client, &url).await, 1);
        {
            let g = rec.lock().await;
            assert_eq!(
                g.authorized,
                vec![false],
                "the post went out with no bearer"
            );
            assert!(g.bodies.is_empty(), "coord stored nothing anonymously");
        }
        let mut em = sink.lock().expect("lock");
        assert_eq!(em.len(), 1, "a 403 requeues the stop, it does not drop it");
        assert_eq!(em.pending_dropped(), 0, "and it is not counted as a loss");
        assert!(
            em.backing_off(Instant::now()),
            "the auth class arms its backoff"
        );
        let kept = em.take_batch(MAX_BATCH);
        assert_eq!(kept[0].box_stats["instance"]["kind"], json!("secondary"));
        drop(em);

        // Backing off: the next tick does not post again.
        assert_eq!(flush_to(&sink, &client, &url).await, 0);
        assert_eq!(rec.lock().await.authorized.len(), 1);
    }

    /// `flush()` itself — the call `spawn_flusher`'s loop makes each tick —
    /// end to end: the device from `machine.json`, the coord base from
    /// `$COORD_HTTP_URL`, the process-global emitter, and the POST.
    ///
    /// The global emitter is shared with every test in this binary that runs
    /// a guard refusal, so this test never drains it and never counts a batch:
    /// it pushes ITS event at the back, flushes until the fake has recorded
    /// that id (FIFO, so bounded by how many batches a full queue takes), and
    /// checks the queue no longer holds it with a non-draining read. The
    /// fixture's env lock serialises it against every other fixture test (the
    /// env it writes, and any other global flush).
    #[tokio::test]
    async fn flush_delivers_the_global_queue_to_the_devices_stop_route() {
        let amb = crate::test_env::isolated_ambient();
        let device_id = "44444444-4444-4444-4444-444444444444";
        amb.write_machine_json(&format!(
            "{{\"device_id\":\"{device_id}\",\"hostname\":\"fixture-host\"}}"
        ));
        let rec = Arc::new(TokMutex::new(Recorder::default()));
        let base = spawn(rec.clone()).await;
        // Restored by the fixture on drop (`COORD_HTTP_URL` is a captured key).
        std::env::set_var("COORD_HTTP_URL", &base);
        assert_eq!(
            qontinui_runner_lib::profiles::connected_coord_base(),
            Some(base.clone()),
            "precondition: the fixture's coord base is the fake"
        );

        set_enabled(true);
        let id = format!("flush-e2e-{}", uuid::Uuid::new_v4());
        lock_emitter().push(event(&id));

        let posted = |bodies: &[Value]| -> usize {
            bodies
                .iter()
                .filter_map(|b| b["events"].as_array())
                .flatten()
                .filter(|e| e["client_event_id"] == json!(id))
                .count()
        };
        // Events other tests queued ahead of ours go first; a full queue
        // empties in QUEUE_CAP / MAX_BATCH rounds.
        let max_rounds = QUEUE_CAP.div_ceil(MAX_BATCH) + 1;
        let mut rounds = 0;
        while posted(&rec.lock().await.bodies) == 0 {
            // The direct signal: `pending_dropped` cannot tell, because the
            // push that evicts at QUEUE_CAP zeroes it in the same call.
            let still_queued = lock_emitter().holds(&id);
            assert!(
                rounds < max_rounds,
                "flush() never posted the queued event in {max_rounds} rounds; \
                 still queued: {still_queued} (false = evicted at QUEUE_CAP or \
                 taken by another flush; true = queued but not delivered)"
            );
            flush().await;
            rounds += 1;
        }

        let bodies = rec.lock().await.bodies.clone();
        assert_eq!(posted(&bodies), 1, "flush() posted the queued event once");
        let sent = bodies
            .iter()
            .filter_map(|b| b["events"].as_array())
            .flatten()
            .find(|e| e["client_event_id"] == json!(id))
            .expect("the event");
        assert_eq!(sent["stop_kind"], json!("refused_spawn"));
        assert!(
            !lock_emitter().holds(&id),
            "a stored event leaves the queue"
        );
        // Every POST went to the device's own route.
        let route = format!("/coord/devices/{device_id}/resource-stop");
        let paths = rec.lock().await.paths.clone();
        assert!(!paths.is_empty());
        assert!(paths.iter().all(|p| *p == route), "{paths:?}");
    }

    /// While `settings.json` cannot be read, a saved "off" is not known:
    /// `flush()` posts nothing and keeps the queue. The repaired file's "off"
    /// then empties it. Shares the global emitter as the test above does.
    #[tokio::test]
    async fn flush_posts_nothing_while_the_settings_are_unreadable() {
        let amb = crate::test_env::isolated_ambient();
        amb.write_machine_json(
            r#"{"device_id":"55555555-5555-5555-5555-555555555555","hostname":"fixture-host"}"#,
        );
        let rec = Arc::new(TokMutex::new(Recorder::default()));
        let base = spawn(rec.clone()).await;
        std::env::set_var("COORD_HTTP_URL", &base);
        // What the switch's cache holds when the file is broken at the start.
        set_enabled(true);
        let id = format!("flush-unreadable-{}", uuid::Uuid::new_v4());
        lock_emitter().push(event(&id));

        let cut = r#"{"report_pressure_stops":false"#;
        amb.write_settings_json(cut);
        assert_eq!(
            qontinui_runner_lib::profiles::connected_coord_base(),
            Some(base),
            "precondition: coord is configured all the same"
        );
        flush().await;
        assert!(rec.lock().await.paths.is_empty(), "nothing is posted");
        assert!(lock_emitter().holds(&id), "the event waits");

        amb.write_settings_json(&format!("{cut}}}"));
        flush().await;
        assert!(rec.lock().await.paths.is_empty(), "the saved \"off\" holds");
        assert!(!lock_emitter().holds(&id), "and drops what was queued");
        set_enabled(true);
    }
}
