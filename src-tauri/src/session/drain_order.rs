//! Which outbox chains a drain tick runs first (plan
//! `2026-12-29-a-queued-continuation-outcome-is-starved-by-heartbeat-timeouts-and-loses-to-the-stranded-reroute`,
//! Phase 1).
//!
//! `coord_sync::drain_tick` runs a bounded pool of chains, and one push that
//! gets no HTTP answer stops every chain that has not started. So a chain's
//! PLACE decides whether it is attempted at all. Sorted by lane id, a synthetic
//! (uuid v5) lane came after every session (uuid v7), and one heartbeat timeout
//! a tick kept it from ever being tried. Two rules replace that order:
//!
//! 1. **Front share.** Up to [`FRONT_SHARE`] dispatch-report lanes
//!    ([`is_dispatch_report_kind`]) start first: fewest failures, then oldest
//!    row. A lane that fails goes onto its own backoff, so untried lanes move
//!    up. The rest keep their place, so a coord that hangs until the client
//!    timeout can never take every slot from the sessions.
//! 2. **Rotation.** Every other chain runs in [`ChainKey`] order, resuming
//!    after the last one the previous ticks reached ([`next_cursor`]), so no id
//!    is starved for sorting late.
//!
//! Order WITHIN a lane is untouched: a chain is one lane's rows in seq order.
//! Order BETWEEN lanes was never a contract (see `OutboxWriter::pending`).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::local_store::OutboxRecord;
use super::SessionEventKind;

/// Most dispatch-report lanes that go to the front of one tick: half of
/// `coord_sync::MAX_CONCURRENT_PUSH_CHAINS`.
pub(super) const FRONT_SHARE: usize = 4;

/// The kinds that tell coord what became of a dispatch it made. coord acts on
/// the SILENCE of each (it re-routes the continuation, keeps the launch listed,
/// counts the spawn as in flight), so a late one costs a duplicate or a slot.
pub(super) fn is_dispatch_report_kind(kind: &str) -> bool {
    [
        SessionEventKind::GateContinuationOutcome,
        SessionEventKind::LaunchConsumedAck,
        SessionEventKind::SpawnFailedReport,
    ]
    .iter()
    .any(|k| k.as_str() == kind)
}

/// A chain's place in the rotation: ordinary chains by session id, then the
/// keep-alive heartbeat chains by session id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ChainKey {
    // Field order IS the sort order.
    pub(super) keepalive: bool,
    pub(super) session_id: Uuid,
}

/// One lane's rows for this tick, in seq order. Never empty.
#[derive(Debug, Clone)]
pub(super) struct Chain {
    pub(super) keepalive: bool,
    /// Set by [`order_chains`]: this chain is in the tick's front share.
    pub(super) front: bool,
    pub(super) records: Vec<OutboxRecord>,
}

impl Chain {
    pub(super) fn new(keepalive: bool, records: Vec<OutboxRecord>) -> Self {
        debug_assert!(!records.is_empty(), "a chain has a head row");
        Self {
            keepalive,
            front: false,
            records,
        }
    }

    pub(super) fn key(&self) -> ChainKey {
        ChainKey {
            keepalive: self.keepalive,
            session_id: self.records[0].session_id,
        }
    }
}

/// The order this tick starts `chains` in: the front share, then the rest
/// resuming after `cursor`. `failures` is a lane's current run of failures.
///
/// `cursor` need not name a chain that still exists: the rest resume at the
/// first key past it.
pub(super) fn order_chains(
    chains: Vec<Chain>,
    failures: impl Fn(Uuid) -> u32,
    cursor: Option<ChainKey>,
) -> Vec<Chain> {
    let (mut reports, mut rest): (Vec<Chain>, Vec<Chain>) = chains
        .into_iter()
        .partition(|c| !c.keepalive && is_dispatch_report_kind(&c.records[0].event_kind));
    reports.sort_by_key(|c| {
        let head = &c.records[0];
        (failures(head.session_id), head.recorded_at, head.session_id)
    });
    rest.extend(reports.split_off(reports.len().min(FRONT_SHARE)));
    rest.sort_by_key(Chain::key);
    if let Some(cursor) = cursor {
        let resume = rest.partition_point(|c| c.key() <= cursor);
        rest.rotate_left(resume);
    }
    let mut ordered = reports;
    for chain in &mut ordered {
        chain.front = true;
    }
    ordered.extend(rest);
    ordered
}

/// What one chain did, for [`next_cursor`].
#[derive(Debug, Clone, Copy)]
pub(super) struct ChainRun {
    pub(super) key: ChainKey,
    /// Index in the order [`order_chains`] returned.
    pub(super) position: usize,
    pub(super) front: bool,
    /// The chain pushed at least one row.
    pub(super) attempted: bool,
}

/// Where the next tick resumes: the last non-front chain, in list order, that
/// was attempted — or `current` when none was. A chain that returned without
/// pushing never moves it, or an aborted tick would wrap the cursor every time;
/// nor does a front chain, whose place is not its key's.
pub(super) fn next_cursor(
    current: Option<ChainKey>,
    runs: impl IntoIterator<Item = ChainRun>,
) -> Option<ChainKey> {
    runs.into_iter()
        .filter(|r| r.attempted && !r.front)
        .max_by_key(|r| r.position)
        .map(|r| r.key)
        .or(current)
}

/// The dispatch-report half of `/health` `sessionOutbox`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct DispatchReportHealth {
    pub(super) pending: u64,
    pub(super) oldest_at: Option<DateTime<Utc>>,
    /// The oldest pending report whose lane this process has not tried since
    /// the lane was last empty. A starved lane ages it, but so do an outage (a
    /// tick stops at its first unanswered push) and a restart (nothing is tried
    /// yet). Ageing while `/health` `lastAckAt` stays recent is starvation;
    /// ageing beside a stale `lastAckAt` and a recent `lastFailure` is an
    /// outage.
    pub(super) oldest_unattempted_at: Option<DateTime<Utc>>,
}

/// Summarise the pending dispatch-report rows, given as `(lane, recorded_at)`.
pub(super) fn dispatch_report_health(
    rows: impl IntoIterator<Item = (Uuid, DateTime<Utc>)>,
    attempted: &HashSet<Uuid>,
) -> DispatchReportHealth {
    let earlier = |a: Option<DateTime<Utc>>, b| Some(a.map_or(b, |a| a.min(b)));
    let mut health = DispatchReportHealth::default();
    for (lane, at) in rows {
        health.pending += 1;
        health.oldest_at = earlier(health.oldest_at, at);
        if !attempted.contains(&lane) {
            health.oldest_unattempted_at = earlier(health.oldest_unattempted_at, at);
        }
    }
    health
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
    }

    fn chain(kind: SessionEventKind, id: u128, recorded: i64) -> Chain {
        Chain::new(
            false,
            vec![OutboxRecord {
                machine_id: Uuid::nil(),
                session_id: Uuid::from_u128(id),
                seq: 1,
                event_kind: kind.as_str().to_string(),
                payload: serde_json::json!({}),
                recorded_at: at(recorded),
                acked_at: None,
            }],
        )
    }

    fn session(id: u128) -> Chain {
        chain(SessionEventKind::Heartbeat, id, 0)
    }

    fn keepalive(id: u128) -> Chain {
        Chain {
            keepalive: true,
            ..session(id)
        }
    }

    fn report(id: u128, recorded: i64) -> Chain {
        chain(SessionEventKind::GateContinuationOutcome, id, recorded)
    }

    fn key(keepalive: bool, id: u128) -> ChainKey {
        ChainKey {
            keepalive,
            session_id: Uuid::from_u128(id),
        }
    }

    fn ids(chains: &[Chain]) -> Vec<u128> {
        chains
            .iter()
            .map(|c| c.records[0].session_id.as_u128())
            .collect()
    }

    /// 0, 1, 4, 5 and 9 lanes beside three sessions: at most four go first, and
    /// the overflow keeps its place among the others.
    #[test]
    fn at_most_four_report_lanes_go_first() {
        for (lanes, want) in [
            (0, vec![1, 2, 3]),
            (1, vec![101, 1, 2, 3]),
            (4, vec![101, 102, 103, 104, 1, 2, 3]),
            (5, vec![101, 102, 103, 104, 1, 2, 3, 105]),
            (
                9,
                vec![101, 102, 103, 104, 1, 2, 3, 105, 106, 107, 108, 109],
            ),
        ] {
            let mut chains: Vec<Chain> = (1..=3).map(session).collect();
            chains.extend((1..=lanes).map(|i| report(100 + i, i as i64)));
            let ordered = order_chains(chains, |_| 0, None);
            assert_eq!(ids(&ordered), want, "{lanes} lanes");
            assert_eq!(
                ordered.iter().filter(|c| c.front).count(),
                (lanes as usize).min(FRONT_SHARE),
                "{lanes} lanes"
            );
            assert!(ordered.iter().skip(FRONT_SHARE).all(|c| !c.front));
        }
    }

    /// All three kinds share ONE cap; no other kind is in the class.
    #[test]
    fn the_three_report_kinds_share_one_cap() {
        let kinds = [
            SessionEventKind::GateContinuationOutcome,
            SessionEventKind::LaunchConsumedAck,
            SessionEventKind::SpawnFailedReport,
        ];
        let mut chains = vec![session(1)];
        chains.extend(
            kinds
                .into_iter()
                .chain(kinds)
                .enumerate()
                .map(|(i, k)| chain(k, 100 + i as u128, i as i64)),
        );
        let ordered = order_chains(chains, |_| 0, None);
        assert_eq!(ids(&ordered), [100, 101, 102, 103, 1, 104, 105]);
        for other in [
            SessionEventKind::Started,
            SessionEventKind::Closed,
            SessionEventKind::Finished,
            SessionEventKind::Heartbeat,
            SessionEventKind::GateRegistration,
        ] {
            assert!(!is_dispatch_report_kind(other.as_str()), "{other:?}");
        }
    }

    /// Fewest failures first, then the oldest row — not the lane id.
    #[test]
    fn the_front_share_prefers_untried_then_oldest_lanes() {
        let chains = vec![
            report(101, 50),
            report(102, 40),
            report(103, 30),
            report(104, 20),
            report(105, 10),
        ];
        let failing = HashMap::from([(Uuid::from_u128(105), 3u32), (Uuid::from_u128(103), 1)]);
        let ordered = order_chains(chains, |id| failing.get(&id).copied().unwrap_or(0), None);
        assert_eq!(ids(&ordered), [104, 102, 101, 103, 105]);
    }

    /// Nine lanes that fail every time still all reach the front within three
    /// ticks.
    #[test]
    fn lanes_that_keep_failing_all_get_a_front_place() {
        let mut failures: HashMap<Uuid, u32> = HashMap::new();
        for _ in 0..3 {
            let chains = (1..=9).map(|i| report(100 + i, i as i64)).collect();
            let ordered = order_chains(chains, |id| failures.get(&id).copied().unwrap_or(0), None);
            for c in ordered.iter().filter(|c| c.front) {
                *failures.entry(c.records[0].session_id).or_insert(0) += 1;
            }
        }
        assert_eq!(failures.len(), 9, "{failures:?}");
    }

    /// The rest resume after the cursor and wrap; keep-alive chains sort last,
    /// by session id, and take part in the rotation.
    #[test]
    fn the_rest_resume_after_the_cursor_keepalives_included() {
        let chains = || {
            vec![
                keepalive(9),
                session(1),
                session(2),
                keepalive(2),
                session(3),
                report(100, 0),
            ]
        };
        let keys = |cursor| -> Vec<ChainKey> {
            order_chains(chains(), |_| 0, cursor)
                .iter()
                .map(Chain::key)
                .collect()
        };
        let report = key(false, 100);
        let (s1, s2, s3) = (key(false, 1), key(false, 2), key(false, 3));
        let (k2, k9) = (key(true, 2), key(true, 9));
        assert_eq!(keys(None), [report, s1, s2, s3, k2, k9]);
        assert_eq!(keys(Some(s1)), [report, s2, s3, k2, k9, s1]);
        assert_eq!(keys(Some(s3)), [report, k2, k9, s1, s2, s3]);
        assert_eq!(keys(Some(k2)), [report, k9, s1, s2, s3, k2]);
        assert_eq!(keys(Some(k9)), [report, s1, s2, s3, k2, k9], "wraps");
    }

    /// A cursor whose session has gone resumes at the next key; one past every
    /// key wraps to the start.
    #[test]
    fn a_cursor_whose_session_has_gone_still_resumes() {
        let chains = || vec![session(1), session(5), session(9)];
        assert_eq!(
            ids(&order_chains(chains(), |_| 0, Some(key(false, 4)))),
            [5, 9, 1]
        );
        assert_eq!(
            ids(&order_chains(chains(), |_| 0, Some(key(true, 1)))),
            [1, 5, 9]
        );
        assert!(order_chains(Vec::new(), |_| 0, Some(key(false, 4))).is_empty());
    }

    /// The cursor is the last attempted non-front chain in LIST order, whatever
    /// order the chains finished in.
    #[test]
    fn only_an_attempted_rotating_chain_moves_the_cursor() {
        let run = |id, position, front, attempted| ChainRun {
            key: key(false, id),
            position,
            front,
            attempted,
        };
        let current = Some(key(false, 7));
        assert_eq!(
            next_cursor(
                current,
                [
                    run(12, 3, false, true),
                    run(100, 0, true, true),
                    run(11, 2, false, true),
                    run(13, 4, false, false),
                    run(10, 1, false, true),
                ]
            ),
            Some(key(false, 12))
        );
        assert_eq!(
            next_cursor(current, [run(100, 0, true, true), run(13, 1, false, false)]),
            current,
            "front and unattempted chains leave it where it was"
        );
        assert_eq!(next_cursor(None, []), None);
    }

    #[test]
    fn report_health_separates_untried_from_tried() {
        let lane = Uuid::from_u128;
        assert_eq!(
            dispatch_report_health([], &HashSet::new()),
            DispatchReportHealth::default()
        );
        let rows = [(lane(1), at(10)), (lane(2), at(30)), (lane(3), at(20))];
        assert_eq!(
            dispatch_report_health(rows, &HashSet::from([lane(1)])),
            DispatchReportHealth {
                pending: 3,
                oldest_at: Some(at(10)),
                oldest_unattempted_at: Some(at(20)),
            }
        );
        assert_eq!(
            dispatch_report_health(rows, &HashSet::from([lane(1), lane(2), lane(3)]))
                .oldest_unattempted_at,
            None
        );
    }
}
