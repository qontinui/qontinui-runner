#![cfg(test)]

use super::*;
use crate::coord_drain_state::CoordDrainState;

fn states_that_pause() -> Vec<CoordDrainState> {
    vec![
        CoordDrainState::Drained {
            until: None,
            reason: Some("rebuild".into()),
        },
        CoordDrainState::Unknown {
            since: chrono::Utc::now(),
            cause: "3 consecutive failed drain read(s)".into(),
        },
    ]
}

#[test]
fn a_claim_error_spawns_anyway_only_while_autonomous_spawns_run() {
    for state in [
        CoordDrainState::Clear,
        CoordDrainState::NotEnrolled { why: "no coord" },
    ] {
        assert_eq!(
            apply_drain_to_claim(decide_spawn(503, ""), &state),
            SpawnDecision::SpawnDespiteClaimError {
                cause: "claim returned status 503".into(),
                claim_sent: ClaimSent::Unknown,
            }
        );
    }
    for state in states_that_pause() {
        match apply_drain_to_claim(decide_spawn(503, ""), &state) {
            SpawnDecision::DeferClaimErrorByDrain { cause, reason, .. } => {
                assert_eq!(cause, "claim returned status 503");
                assert!(reason.contains("gate_continuation"), "{reason}");
            }
            other => panic!("{state:?}: expected a deferral, got {other:?}"),
        }
    }
}

#[test]
fn a_granted_or_cancelled_claim_is_untouched_by_the_drain() {
    for state in states_that_pause() {
        assert_eq!(
            apply_drain_to_claim(decide_spawn(200, "{}"), &state),
            SpawnDecision::Spawn
        );
        assert_eq!(
            apply_drain_to_claim(
                decide_spawn(409, r#"{"error":"cancelled","cancel_reason":"x"}"#),
                &state
            ),
            SpawnDecision::SkipCancelled {
                reason: Some("x".into())
            }
        );
        // A rerouted refusal spawns nothing, so the drain must not turn it
        // into a deferral — that would post this device's stamp onto a row
        // coord has handed to another device.
        assert_eq!(
            apply_drain_to_claim(decide_spawn(409, r#"{"error":"rerouted"}"#), &state),
            SpawnDecision::SkipRerouted {
                target_device_id: None
            }
        );
        // Nor the lost-race or unnamed refusals: both spawn nothing.
        assert_eq!(
            apply_drain_to_claim(decide_spawn(409, r#"{"error":"already_consumed"}"#), &state),
            SpawnDecision::SkipAlreadyConsumed { consumed_by: None }
        );
        assert_eq!(
            apply_drain_to_claim(decide_spawn(409, r#"{"error":"expired"}"#), &state),
            SpawnDecision::SkipRefused {
                error: "expired".into()
            }
        );
        // Same for a strict-pin wrong_device refusal: the row is held at
        // its pin, and this device must neither spawn nor defer it.
        assert_eq!(
            apply_drain_to_claim(decide_spawn(409, r#"{"error":"wrong_device"}"#), &state),
            SpawnDecision::SkipWrongDevice {
                target_device_id: None
            }
        );
    }
}

#[test]
fn drain_stamp_follows_the_class_detail_grammar() {
    use crate::coord_drain_state::DeferClass;
    assert_eq!(
        drain_stamp_reason(DeferClass::Drained),
        "device_drain:drained"
    );
    assert_eq!(
        drain_stamp_reason(DeferClass::Unknown),
        "device_drain:unknown"
    );
    // The stamp comes from the decision, so it names the class that
    // deferred even if the live state has moved on since.
    for state in states_that_pause() {
        let decision = apply_drain_to_claim(decide_spawn(503, ""), &state);
        let SpawnDecision::DeferClaimErrorByDrain { class, .. } = decision else {
            panic!("{decision:?}");
        };
        let expected = if matches!(state, CoordDrainState::Drained { .. }) {
            "device_drain:drained"
        } else {
            "device_drain:unknown"
        };
        assert_eq!(drain_stamp_reason(class), expected);
    }
}

/// The claim's "spawn anyway" re-check honours a dispatch role that closes
/// the agent lane, with the drain itself clear; an open or absent role
/// leaves it exactly as the drain alone decides.
#[test]
fn a_claim_error_spawn_is_deferred_by_a_closing_dispatch_role() {
    use crate::coord_drain_state::{DeferClass, DispatchRole};
    for role in [DispatchRole::CiNode, DispatchRole::Bench] {
        match apply_drain_to_claim_with_role(
            decide_spawn(503, ""),
            &CoordDrainState::Clear,
            Some(role),
        ) {
            SpawnDecision::DeferClaimErrorByDrain { class, .. } => {
                assert_eq!(class, DeferClass::RoleClosed, "{role:?}");
                assert_eq!(drain_stamp_reason(class), "device_drain:role_closed");
            }
            other => panic!("{role:?}: expected a deferral, got {other:?}"),
        }
    }
    for role in [None, Some(DispatchRole::Workhorse)] {
        assert_eq!(
            apply_drain_to_claim_with_role(
                decide_spawn(503, ""),
                &CoordDrainState::Clear,
                role
            ),
            apply_drain_to_claim(decide_spawn(503, ""), &CoordDrainState::Clear),
            "{role:?}"
        );
    }
}

#[test]
fn continuation_admission_keys_units_by_dispatch_and_gates_by_gate() {
    use crate::agent_authorization::DrainAdmission;
    use crate::coord_drain_state::SpawnOrigin;
    let g = uuid::Uuid::from_u128(1);
    let d = uuid::Uuid::from_u128(2);
    assert_eq!(
        continuation_drain_admission(Some(g), Some(d)),
        DrainAdmission::work(SpawnOrigin::UnitContinuation, format!("dispatch:{d}"))
    );
    assert_eq!(
        continuation_drain_admission_for(ConsumeTarget::Gate(g, 0)),
        DrainAdmission::work(SpawnOrigin::GateContinuation, format!("gate:{g}"))
    );
    assert_eq!(
        continuation_drain_admission_for(ConsumeTarget::None),
        DrainAdmission::from(SpawnOrigin::GateContinuation)
    );
}
