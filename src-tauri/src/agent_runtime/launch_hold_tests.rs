#![cfg(test)]

use super::*;
use crate::agent_authorization::SpawnDecision as Authz;
use crate::coord_drain_state::DeferClass;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn deferred() -> Authz {
    Authz::DeferredByDrain {
        reason: "coord has drained this device".into(),
        class: DeferClass::Drained,
    }
}

#[tokio::test]
async fn a_deferred_launch_is_held_then_released_and_admitted() {
    let calls = Arc::new(AtomicUsize::new(0));
    let waits = Arc::new(AtomicUsize::new(0));
    let stop = tokio_util::sync::CancellationToken::new();
    let (c, w) = (calls.clone(), waits.clone());
    let out = hold_launch_for_drain(
        move || {
            let n = c.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 2 {
                    deferred()
                } else {
                    Authz::Allow
                }
            }
        },
        move || {
            w.fetch_add(1, Ordering::SeqCst);
            async {}
        },
        &stop,
    )
    .await;
    assert_eq!(out, LaunchHold::Admitted(Authz::Allow));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "re-authorized after each release"
    );
    assert_eq!(waits.load(Ordering::SeqCst), 2, "held once per deferral");
}

#[tokio::test]
async fn a_held_launch_is_stopped_by_the_stop_token_without_admitting() {
    let stop = tokio_util::sync::CancellationToken::new();
    let stopper = stop.clone();
    let out = hold_launch_for_drain(
        || async { deferred() },
        move || {
            // The drain never lifts; coord's stop request arrives instead.
            stopper.cancel();
            std::future::pending::<()>()
        },
        &stop,
    )
    .await;
    assert_eq!(out, LaunchHold::Stopped);
}

#[tokio::test]
async fn a_registry_refusal_is_not_held() {
    let stop = tokio_util::sync::CancellationToken::new();
    let refusal = Authz::Deny {
        reason: "disabled".into(),
    };
    let r = refusal.clone();
    let out = hold_launch_for_drain(
        move || {
            let r = r.clone();
            async move { r }
        },
        || async { panic!("a refusal must not wait for the drain") },
        &stop,
    )
    .await;
    assert_eq!(out, LaunchHold::Refused(refusal));
}
