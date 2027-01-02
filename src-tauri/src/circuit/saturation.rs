//! Wait-timeout episodes: whether the resource behind a breaker has been
//! saturated for a while, and since when.
//!
//! Plan `2026-12-29-devops-a-saturated-runner-database-pool-reads-ok-to-coord`
//! D1. A wait timeout never trips the breaker, so a full pool reads `closed`
//! while its callers fail. The lifetime counter cannot say whether that is
//! happening NOW: this window can, and one report then carries its own
//! evidence.
//!
//! An episode is live while at least [`SATURATION_MIN_EVENTS`] wait timeouts
//! fall in the trailing [`SATURATION_QUIET`]. It is a function of the events
//! and the clock alone: reading it ([`SaturationWindow::view`]) changes
//! nothing, so how often anyone looks cannot move a boundary.

use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime};

/// Fewer wait timeouts than this in the window are strays, not an episode.
pub const SATURATION_MIN_EVENTS: usize = 5;

/// The trailing window. The incident behind the plan had a 146 s gap inside
/// one continuous saturation, so it must be well above that.
pub const SATURATION_QUIET: Duration = Duration::from_secs(300);

/// A saturation that is going on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaturationEpisode {
    /// Wall clock of its first wait timeout. For display: no rule reads it.
    pub since: SystemTime,
    /// From its first to its LAST wait timeout, on the monotonic clock. Never
    /// up to now, so a quiet tail does not count as saturation.
    pub duration: Duration,
    /// Wait timeouts in it, the first ones included.
    pub events: u64,
}

/// The saturation that ended last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedSaturation {
    pub episode: SaturationEpisode,
    /// Wall clock of its last wait timeout.
    pub ended_at: SystemTime,
}

#[derive(Debug, Clone)]
struct Live {
    first: (Instant, SystemTime),
    last: (Instant, SystemTime),
    events: u64,
}

impl Live {
    fn episode(&self) -> SaturationEpisode {
        SaturationEpisode {
            since: self.first.1,
            duration: self.last.0.saturating_duration_since(self.first.0),
            events: self.events,
        }
    }

    fn ended(&self) -> EndedSaturation {
        EndedSaturation {
            episode: self.episode(),
            ended_at: self.last.1,
        }
    }
}

/// The last few wait timeouts and the episode they make up.
#[derive(Debug, Default)]
pub(super) struct SaturationWindow {
    /// The newest [`SATURATION_MIN_EVENTS`] wait timeouts, oldest first.
    recent: VecDeque<(Instant, SystemTime)>,
    live: Option<Live>,
    last: Option<EndedSaturation>,
}

impl SaturationWindow {
    /// Whether the window holds enough wait timeouts at `now`.
    fn dense(&self, now: Instant) -> bool {
        self.recent.len() == SATURATION_MIN_EVENTS
            && self
                .recent
                .front()
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) <= SATURATION_QUIET)
    }

    /// Count one wait timeout.
    pub(super) fn record(&mut self, now: Instant, wall: SystemTime) {
        // An episode that lapsed before this event is over, even if the event
        // makes the window dense again: that is a new one. Its onset is the
        // oldest timeout in the window, so the two can share a few.
        if !self.dense(now) {
            if let Some(live) = self.live.take() {
                self.last = Some(live.ended());
            }
        }
        if self.recent.len() == SATURATION_MIN_EVENTS {
            self.recent.pop_front();
        }
        self.recent.push_back((now, wall));
        if let Some(live) = self.live.as_mut() {
            live.last = (now, wall);
            live.events += 1;
        } else if self.dense(now) {
            self.live = Some(Live {
                first: self.recent[0],
                last: (now, wall),
                events: SATURATION_MIN_EVENTS as u64,
            });
        }
    }

    /// The live episode and the one that ended last, as of `now`.
    pub(super) fn view(
        &self,
        now: Instant,
    ) -> (Option<SaturationEpisode>, Option<EndedSaturation>) {
        match &self.live {
            Some(live) if self.dense(now) => (Some(live.episode()), self.last.clone()),
            Some(live) => (None, Some(live.ended())),
            None => (None, self.last.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window driven by seconds from a fixed origin.
    struct Timeline {
        window: SaturationWindow,
        base: Instant,
        wall: SystemTime,
    }

    impl Timeline {
        fn new() -> Self {
            Self {
                window: SaturationWindow::default(),
                base: Instant::now(),
                wall: SystemTime::UNIX_EPOCH,
            }
        }

        fn wall(&self, secs: u64) -> SystemTime {
            self.wall + Duration::from_secs(secs)
        }

        fn timeouts(&mut self, at: impl IntoIterator<Item = u64>) {
            for s in at {
                let wall = self.wall(s);
                self.window.record(self.base + Duration::from_secs(s), wall);
            }
        }

        fn at(&self, secs: u64) -> (Option<SaturationEpisode>, Option<EndedSaturation>) {
            self.window.view(self.base + Duration::from_secs(secs))
        }

        fn episode(&self, since: u64, last: u64, events: u64) -> SaturationEpisode {
            SaturationEpisode {
                since: self.wall(since),
                duration: Duration::from_secs(last - since),
                events,
            }
        }
    }

    #[test]
    fn four_timeouts_are_strays_and_the_fifth_starts_an_episode_at_the_first() {
        let mut t = Timeline::new();
        t.timeouts([10, 20, 30, 40]);
        assert_eq!(t.at(40), (None, None));
        t.timeouts([50]);
        assert_eq!(t.at(50), (Some(t.episode(10, 50, 5)), None));
    }

    #[test]
    fn five_timeouts_spread_wider_than_the_window_are_no_episode() {
        let mut t = Timeline::new();
        t.timeouts([0, 76, 152, 228, 304]);
        assert_eq!(t.at(304), (None, None));
    }

    #[test]
    fn the_incidents_146_second_gap_stays_one_episode() {
        let mut t = Timeline::new();
        t.timeouts(0..100);
        t.timeouts([245]);
        assert_eq!(t.at(245), (Some(t.episode(0, 245, 101)), None));
    }

    #[test]
    fn one_timeout_per_100_seconds_after_a_burst_ends_it() {
        let mut t = Timeline::new();
        t.timeouts(0..10);
        t.timeouts([109, 209, 309]);
        // By 309 s only four of the last 300 seconds' timeouts are left, so it
        // lapsed before that one came: it ends at the one before.
        let (live, last) = t.at(309);
        assert_eq!(live, None);
        assert_eq!(
            last,
            Some(EndedSaturation {
                episode: t.episode(0, 209, 12),
                ended_at: t.wall(209),
            })
        );
        t.timeouts([409, 509, 609, 709]);
        assert_eq!(t.at(709).0, None, "the thin tail never starts another");
    }

    #[test]
    fn a_quiet_episode_expires_on_reading_alone_after_exactly_the_window() {
        let mut t = Timeline::new();
        t.timeouts([0, 0, 0, 0, 0]);
        assert_eq!(t.at(300), (Some(t.episode(0, 0, 5)), None));
        let ended = Some(EndedSaturation {
            episode: t.episode(0, 0, 5),
            ended_at: t.wall(0),
        });
        assert_eq!(t.at(301), (None, ended));
    }

    #[test]
    fn the_duration_stops_at_the_last_timeout_and_not_at_the_reading() {
        let mut t = Timeline::new();
        t.timeouts([0, 10, 20, 30, 40]);
        assert_eq!(t.at(290).0, Some(t.episode(0, 40, 5)));
    }

    #[test]
    fn the_last_episode_survives_until_the_next_one_ends_in_turn() {
        let mut t = Timeline::new();
        t.timeouts(0..5);
        t.timeouts(1000..1006);
        let first = EndedSaturation {
            episode: t.episode(0, 4, 5),
            ended_at: t.wall(4),
        };
        assert_eq!(
            t.at(1006),
            (Some(t.episode(1000, 1005, 6)), Some(first.clone()))
        );
        assert_eq!(
            t.at(2000),
            (
                None,
                Some(EndedSaturation {
                    episode: t.episode(1000, 1005, 6),
                    ended_at: t.wall(1005),
                })
            )
        );
    }

    #[test]
    fn an_event_that_ends_one_episode_can_start_the_next_which_overlaps_it() {
        let mut t = Timeline::new();
        t.timeouts([0, 75, 150, 225, 300]);
        assert_eq!(t.at(300), (Some(t.episode(0, 300, 5)), None));
        // At 375 s the timeout at 0 is out of the window, so the first episode
        // is over; the last five are dense again, so the next one has begun.
        t.timeouts([375]);
        assert_eq!(
            t.at(375),
            (
                Some(t.episode(75, 375, 5)),
                Some(EndedSaturation {
                    episode: t.episode(0, 300, 5),
                    ended_at: t.wall(300),
                })
            )
        );
    }
}
