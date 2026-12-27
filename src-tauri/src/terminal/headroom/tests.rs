use super::*;
use crate::terminal::agent_metrics::Limit;
use session_lifecycle::state::Timestamp;
use session_lifecycle::verdict::{HookSignal, Reading, VerdictSlot};

const NOW: u64 = 1_900_000_000_000;
const MIN: u64 = 60_000;
const HOUR: u64 = 60 * MIN;
const RESET: u64 = NOW + 2 * HOUR;

fn sample(ago: u64, pct: f64) -> FiveHourSample {
    FiveHourSample {
        at_ms: NOW - ago,
        pct,
        resets_at_ms: RESET,
    }
}

fn reading(source: HeadroomSource, five: f64, seven: f64) -> HeadroomReading {
    let limit = |pct| {
        Some(Limit {
            pct,
            resets_at_ms: Some(RESET),
        })
    };
    HeadroomReading {
        five_hour: limit(five),
        seven_day: limit(seven),
        source,
        observed_at_ms: NOW,
    }
}

#[test]
fn headroom_projection_reads_only_the_current_window() {
    // 30 points an hour from 50%: dry in 100 minutes, before the reset.
    let burning = [sample(HOUR, 20.0), sample(0, 50.0)];
    assert_eq!(projected_exhaustion_at(&burning), Some(NOW + 100 * MIN));
    // 10 an hour lasts past the reset; a flat or falling one never empties.
    for (first, last) in [(50.0, 60.0), (30.0, 30.0), (40.0, 30.0)] {
        let s = [sample(HOUR, first), sample(0, last)];
        assert_eq!(projected_exhaustion_at(&s), None, "{first} to {last}");
    }
    // The previous window's samples do not flatten this one's rate.
    let previous = FiveHourSample {
        at_ms: NOW - 2 * HOUR,
        pct: 90.0,
        resets_at_ms: NOW - 90 * MIN,
    };
    assert_eq!(
        projected_exhaustion_at(&[previous, burning[0], burning[1]]),
        Some(NOW + 100 * MIN)
    );
    // One sample, or two a second apart, is no rate.
    assert_eq!(projected_exhaustion_at(&burning[1..]), None);
    assert_eq!(
        projected_exhaustion_at(&[sample(1000, 20.0), sample(0, 50.0)]),
        None
    );
}

#[test]
fn headroom_triggers_at_the_threshold_or_a_near_exhaustion() {
    let fires = |five, seven, samples: &[FiveHourSample]| {
        trigger(
            &reading(HeadroomSource::CachedUsage, five, seven),
            samples,
            NOW,
        )
        .is_some()
    };
    assert!(fires(95.0, 10.0, &[]));
    assert!(fires(10.0, 99.0, &[]));
    assert!(!fires(94.9, 94.9, &[]));
    let near = [sample(HOUR, 20.0), sample(0, 80.0)];
    let far = [sample(HOUR, 20.0), sample(0, 50.0)];
    assert!(fires(80.0, 10.0, &near), "dry in 20 minutes");
    assert!(!fires(50.0, 10.0, &far), "dry in 100 minutes");
}

/// The forged-file case: a full cached reading beside a healthy probe.
#[test]
fn headroom_a_forged_full_reading_with_a_healthy_probe_confirms_nothing() {
    let forged = reading(HeadroomSource::CachedUsage, 100.0, 100.0);
    assert!(trigger(&forged, &[], NOW).is_some(), "it raises the hint");
    assert!(!probe_confirms(Some(&forged), &[], NOW));
    assert!(!probe_confirms(None, &[], NOW));
    let healthy = reading(HeadroomSource::OauthProbe, 20.0, 30.0);
    assert!(!probe_confirms(Some(&healthy), &[], NOW));
    let full = reading(HeadroomSource::OauthProbe, 96.0, 30.0);
    assert!(probe_confirms(Some(&full), &[], NOW));
}

#[test]
fn headroom_waits_for_an_event_to_end_the_turn() {
    let at = Timestamp(1_000);
    let caps = qontinui_runner_lib::cli_profile::state_capabilities(
        qontinui_runner_lib::cli_profile::profile_for("claude"),
    );
    let mut slot = VerdictSlot::new("t", caps, at);
    assert!(!at_turn_boundary(&slot.verdict(at)), "no evidence");
    slot.observe(Reading::Regex(AgentState::TurnEnded), at, at);
    assert!(!at_turn_boundary(&slot.verdict(at)), "read off the screen");
    slot.observe_event(HookSignal::PromptSubmitted, at);
    assert!(!at_turn_boundary(&slot.verdict(at)), "working");
    slot.observe_event(HookSignal::TurnEnded, at);
    assert!(at_turn_boundary(&slot.verdict(at)));
}

#[test]
fn headroom_hints_once_per_cooldown() {
    let id = "headroom-cooldown";
    assert!(claim_hint(id, NOW));
    assert!(!claim_hint(id, NOW + HINT_COOLDOWN_MS - 1));
    assert!(claim_hint(id, NOW + HINT_COOLDOWN_MS));
}
