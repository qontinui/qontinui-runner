//! Plan `2026-11-04-gate-continuation-defers-unclaimed-on-unlaunchable-claude-cli-and-unsent-claim`
//! D3: a deferred stamp whose POST coord never answered, or answered with "try
//! again" (408, 429), must not hold the hourly rate-limit window; one coord
//! recorded or refused must.

#![cfg(test)]

use std::cell::Cell;
use std::time::{Duration, Instant};

use super::{
    classify_deferred_stamp_status, shorten_deferred_stamp_hold, should_post_deferred_stamp,
    stamp_within_window, DeferredStampPost, CONTINUATION_DEFERRED_STAMP_INTERVAL,
    CONTINUATION_DEFERRED_STAMP_RETRY,
};

#[test]
fn deferred_stamp_statuses_classify_by_what_coord_answered() {
    let unreached = [None, Some(302), Some(408), Some(429), Some(500), Some(503)];
    let held: Vec<_> = unreached
        .into_iter()
        .filter(|&status| classify_deferred_stamp_status(status) != DeferredStampPost::Unreached)
        .collect();
    assert!(held.is_empty(), "these hold the hour: {held:?}");
    for posted in [200, 204] {
        assert_eq!(
            classify_deferred_stamp_status(Some(posted)),
            DeferredStampPost::Posted,
            "{posted}"
        );
    }
    for rejected in [404, 409] {
        assert_eq!(
            classify_deferred_stamp_status(Some(rejected)),
            DeferredStampPost::Rejected,
            "{rejected}"
        );
    }
}

/// Run one production record / post / settle sequence at `now`; was it posted?
/// While the POST is in flight the slot must already be taken, or concurrent
/// deferrals of one gate would all post.
async fn stamp_at(gate: uuid::Uuid, now: Instant, answer: DeferredStampPost) -> bool {
    let posted = Cell::new(false);
    stamp_within_window(gate, now, || async {
        assert!(
            !should_post_deferred_stamp(gate, now),
            "the slot must be taken before the POST"
        );
        posted.set(true);
        answer
    })
    .await;
    posted.get()
}

#[tokio::test]
async fn an_unanswered_stamp_holds_only_the_retry_interval() {
    let gate = uuid::Uuid::now_v7();
    let t0 = Instant::now();
    let retry = t0 + CONTINUATION_DEFERRED_STAMP_RETRY;
    let second = Duration::from_secs(1);

    assert!(stamp_at(gate, t0, DeferredStampPost::Unreached).await);
    assert!(
        !stamp_at(gate, retry - second, DeferredStampPost::Posted).await,
        "a failing route must not be re-posted on every pass"
    );
    assert!(
        stamp_at(gate, retry, DeferredStampPost::Posted).await,
        "a stamp lost to an outage must not hold the hour"
    );
    assert!(
        !stamp_at(
            gate,
            retry + CONTINUATION_DEFERRED_STAMP_INTERVAL - second,
            DeferredStampPost::Posted
        )
        .await,
        "the answered retry holds the full hour"
    );
}

#[tokio::test]
async fn a_stamp_coord_answered_holds_the_hour() {
    for answered in [DeferredStampPost::Posted, DeferredStampPost::Rejected] {
        let gate = uuid::Uuid::now_v7();
        let t0 = Instant::now();
        let hour = t0 + CONTINUATION_DEFERRED_STAMP_INTERVAL;
        assert!(stamp_at(gate, t0, answered).await);
        assert!(
            !stamp_at(gate, hour - Duration::from_secs(1), answered).await,
            "{answered:?}"
        );
        assert!(stamp_at(gate, hour, answered).await, "{answered:?}");
    }
}

/// A stale settle (an older attempt's instant) leaves a newer hold alone.
#[test]
fn shortening_a_hold_touches_only_its_own_attempt() {
    let gate = uuid::Uuid::now_v7();
    let t0 = Instant::now();
    let t1 = t0 + CONTINUATION_DEFERRED_STAMP_INTERVAL;
    let after_retry = t1 + CONTINUATION_DEFERRED_STAMP_RETRY;
    assert!(should_post_deferred_stamp(gate, t0));
    assert!(should_post_deferred_stamp(gate, t1), "a newer attempt");
    shorten_deferred_stamp_hold(gate, t0);
    assert!(
        !should_post_deferred_stamp(gate, after_retry),
        "a stale settle must not shorten the newer hold"
    );
    shorten_deferred_stamp_hold(gate, t1);
    assert!(should_post_deferred_stamp(gate, after_retry));
}
