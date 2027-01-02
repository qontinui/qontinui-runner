//! The processor lane of the spawn guard: does this computer have a processor
//! free for one more unattended start?
//!
//! Plan `2026-11-04-no-machine-budget-spans-every-spawn-path-and-nothing-sheds-load-from-running-sessions`,
//! Phase 1a (design decision D1). The memory and thread lanes read `proceed` on
//! nawa for six hours on 2027-01-01 while its cores were 80 to 98 % busy.
//!
//! ## The rule
//!
//! A reading TRIPS when BOTH hold (operator rule, 2027-01-02):
//!
//! * pressure: PSI `cpu some avg10` is at or above [`PSI_SOME_AVG10_TRIP`];
//! * busy cores: `cpu_busy_permille` is above [`CPU_BUSY_TRIP_PERMILLE`].
//!
//! Pressure alone is not enough: a CI job held at its own processor limit raises
//! it on a computer with idle cores. Busy cores alone are not enough: a
//! computer that is fully used and keeps up is a computer used well.
//!
//! [`OPEN_AFTER_READINGS`] tripping readings in a row open a HOLD; it ends once
//! [`CLEAR_AFTER`] has passed with no tripping reading. Without that second half
//! the nawa window is 24 short holds instead of one.
//!
//! ## What a hold does
//!
//! It is a WARN, never a CRITICAL: an operator's start proceeds with a notice,
//! an unattended one waits. A hold may last for hours, and work that waits must
//! still move, so once a hold is older than [`PERMIT_AFTER`] one unattended
//! start is let through per [`PERMIT_EVERY`]. That permit is shared by every
//! unattended door (the continuation guard, the launch admission and
//! `unattended_spawn_gate`) and is taken once per start: a start that took it at
//! the guard carries it to the gate.
//!
//! ## What it never does
//!
//! A missing reading, or one older than [`STALE_AFTER`], is UNKNOWN and holds
//! nothing; `/health` says `unknown`. Load average is not read at all, as a
//! fallback or otherwise (served policy `production-and-cost`
//! `spawns-outrank-ci-and-builds-cpu-lane`). Off Linux there is no pressure
//! sensor and the lane reads `not_supported`. The runner's own background work
//! (`background_work_verdict`) does not consult this lane, so clean-up is not
//! starved on a busy computer.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use super::{GateObservation, LaneMetric, SpawnGate};

/// PSI `cpu some avg10`, in percent, at or above which a reading is under
/// pressure.
pub(crate) const PSI_SOME_AVG10_TRIP: f64 = 20.0;
/// Busy share of all cores, in permille, ABOVE which the cores count as busy.
pub(crate) const CPU_BUSY_TRIP_PERMILLE: i32 = 875;
/// Tripping readings in a row that open a hold.
pub(crate) const OPEN_AFTER_READINGS: u32 = 2;
/// Time with no tripping reading after which a hold ends.
pub(crate) const CLEAR_AFTER: Duration = Duration::from_secs(300);
/// Age past which the last reading says nothing about now.
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(90);
/// How often this lane samples. Its own timer and its own previous counters:
/// the fleet sampler runs only on a paired primary runner.
pub(crate) const SAMPLE_EVERY: Duration = Duration::from_secs(30);
/// Age of a hold from which one unattended start per [`PERMIT_EVERY`] goes.
pub(crate) const PERMIT_AFTER: Duration = Duration::from_secs(600);
/// Spacing of those starts.
pub(crate) const PERMIT_EVERY: Duration = Duration::from_secs(120);

/// [`GateObservation::lane`] of this lane.
pub(crate) const LANE_NAME: &str = "cpu";

/// PURE: does one reading trip? Both conditions, always.
fn trips(psi_some_avg10: f64, busy_permille: i32) -> bool {
    psi_some_avg10 >= PSI_SOME_AVG10_TRIP && busy_permille > CPU_BUSY_TRIP_PERMILLE
}

/// One sample; either half is `None` when it could not be read.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Sample {
    at: Instant,
    psi_some_avg10: Option<f64>,
    busy_permille: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Hold {
    since: Instant,
    last_trip: Instant,
    /// Pressure of the newest TRIPPING reading: what a message quotes. The
    /// newest reading of all may be back under the limit while the hold runs.
    psi_at_last_trip: f64,
}

#[derive(Debug)]
struct State {
    sample: Option<Sample>,
    /// Tripping readings in a row.
    run: u32,
    hold: Option<Hold>,
    last_permit: Option<Instant>,
}

impl State {
    fn end_hold_if_over(&mut self, now: Instant) {
        if self
            .hold
            .is_some_and(|h| now.saturating_duration_since(h.last_trip) >= CLEAR_AFTER)
        {
            self.hold = None;
        }
    }

    /// The newest sample when it is complete and fresh.
    fn known(&self, now: Instant) -> Option<(f64, i32)> {
        let s = self
            .sample
            .filter(|s| now.saturating_duration_since(s.at) <= STALE_AFTER)?;
        Some((s.psi_some_avg10?, s.busy_permille?))
    }

    /// The hold in force at `now`. UNKNOWN never holds: a hold is suspended
    /// while the newest sample is missing or stale.
    fn holding(&self, now: Instant) -> Option<Hold> {
        self.known(now)?;
        self.hold
            .filter(|h| now.saturating_duration_since(h.last_trip) < CLEAR_AFTER)
    }

    fn admission(&self, now: Instant) -> CpuAdmission {
        let Some(hold) = self.holding(now) else {
            return CpuAdmission::Open;
        };
        let first = hold.since + PERMIT_AFTER;
        let ready = self
            .last_permit
            .map_or(first, |p| first.max(p + PERMIT_EVERY));
        if now >= ready {
            CpuAdmission::PermitFree
        } else {
            CpuAdmission::Wait(ready)
        }
    }
}

/// What the lane answers an unattended start that carries no permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CpuAdmission {
    /// No hold: start.
    Open,
    /// A hold, and its next permit is free: one start may take it.
    PermitFree,
    /// A hold, and no permit before the instant carried.
    Wait(Instant),
}

/// One permit taken. Give it back with [`CpuPermit::refund`] when no process
/// started.
#[derive(Debug, Clone, Copy)]
#[must_use = "a permit is charged to one start; carry it to the spawn gate or refund it"]
pub(crate) struct CpuPermit {
    lane: &'static CpuLane,
    at: Instant,
    prev: Option<Instant>,
}

impl CpuPermit {
    /// No process started on this permit: give it back, unless a later one has
    /// been taken since.
    pub(crate) fn refund(self) {
        let mut s = self.lane.lock();
        if s.last_permit == Some(self.at) {
            s.last_permit = self.prev;
        }
    }
}

/// The lane's state word for `/health`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CpuLaneState {
    Clear,
    Holding,
    Unknown,
    NotSupported,
}

impl CpuLaneState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            CpuLaneState::Clear => "clear",
            CpuLaneState::Holding => "holding",
            CpuLaneState::Unknown => "unknown",
            CpuLaneState::NotSupported => "not_supported",
        }
    }
}

/// The lane. One process-global instance serves the runner ([`live`]); tests
/// build their own.
#[derive(Debug)]
pub(crate) struct CpuLane {
    supported: bool,
    state: Mutex<State>,
}

static LIVE: CpuLane = CpuLane::new(cfg!(target_os = "linux"));

/// The runner's own lane.
pub(crate) const fn live() -> &'static CpuLane {
    &LIVE
}

impl CpuLane {
    pub(crate) const fn new(supported: bool) -> Self {
        Self {
            supported,
            state: Mutex::new(State {
                sample: None,
                run: 0,
                hold: None,
                last_permit: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fold one sample taken at `now` into the lane.
    pub(crate) fn observe(
        &self,
        now: Instant,
        psi_some_avg10: Option<f64>,
        busy_permille: Option<i32>,
    ) {
        let mut s = self.lock();
        s.end_hold_if_over(now);
        // A gap with no reading is not "in a row".
        if s.sample
            .is_some_and(|p| now.saturating_duration_since(p.at) > STALE_AFTER)
        {
            s.run = 0;
        }
        s.sample = Some(Sample {
            at: now,
            psi_some_avg10,
            busy_permille,
        });
        let psi = match (psi_some_avg10, busy_permille) {
            (Some(psi), Some(busy)) if trips(psi, busy) => psi,
            _ => {
                s.run = 0;
                return;
            }
        };
        s.run = s.run.saturating_add(1);
        if let Some(hold) = s.hold.as_mut() {
            hold.last_trip = now;
            hold.psi_at_last_trip = psi;
        } else if s.run >= OPEN_AFTER_READINGS {
            s.hold = Some(Hold {
                since: now,
                last_trip: now,
                psi_at_last_trip: psi,
            });
        }
    }

    /// What an unattended start carrying no permit meets at `now`.
    pub(crate) fn admission(&self, now: Instant) -> CpuAdmission {
        self.lock().admission(now)
    }

    /// Admit one unattended start at `now`: `Ok(None)` when nothing holds,
    /// `Ok(Some(permit))` when the hold's free permit was taken, `Err(next)`
    /// when there is none before `next`. Checked and recorded under one lock,
    /// so two doors can never take the same permit.
    pub(crate) fn take(&'static self, now: Instant) -> Result<Option<CpuPermit>, Instant> {
        let mut s = self.lock();
        match s.admission(now) {
            CpuAdmission::Open => Ok(None),
            CpuAdmission::Wait(next) => Err(next),
            CpuAdmission::PermitFree => {
                let permit = CpuPermit {
                    lane: self,
                    at: now,
                    prev: s.last_permit,
                };
                s.last_permit = Some(now);
                Ok(Some(permit))
            }
        }
    }

    /// Everything a verdict or a report needs, read under one lock.
    pub(crate) fn reading(&'static self, now: Instant) -> CpuLaneReading {
        let s = self.lock();
        let hold = s.holding(now);
        let state = if !self.supported {
            CpuLaneState::NotSupported
        } else if s.known(now).is_none() {
            CpuLaneState::Unknown
        } else if hold.is_some() {
            CpuLaneState::Holding
        } else {
            CpuLaneState::Clear
        };
        CpuLaneReading {
            lane: self,
            state,
            psi_some_avg10: s.sample.and_then(|x| x.psi_some_avg10),
            busy_permille: s.sample.and_then(|x| x.busy_permille),
            sample_age: s.sample.map(|x| now.saturating_duration_since(x.at)),
            held_for: hold.map(|h| now.saturating_duration_since(h.since)),
            admission: s.admission(now),
            next_permit_in: match s.admission(now) {
                CpuAdmission::Wait(at) => Some(at.saturating_duration_since(now)),
                _ => None,
            },
            verdict: hold.map_or(SpawnGate::Proceed, |h| {
                SpawnGate::Warn(observation(h.psi_at_last_trip))
            }),
        }
    }
}

/// The observation a hold reports: pressure in hundredths of a percent, so the
/// whole-number fields carry it exactly as the kernel prints it.
fn observation(psi: f64) -> GateObservation {
    GateObservation {
        lane: LANE_NAME.to_string(),
        metric: LaneMetric::CpuPressure,
        observed: hundredths(psi),
        limit: hundredths(PSI_SOME_AVG10_TRIP),
    }
}

fn hundredths(percent: f64) -> u64 {
    (percent * 100.0).round() as u64
}

/// The lane as read once; see [`CpuLane::reading`].
#[derive(Debug, Clone)]
pub(crate) struct CpuLaneReading {
    lane: &'static CpuLane,
    pub(crate) state: CpuLaneState,
    pub(crate) psi_some_avg10: Option<f64>,
    pub(crate) busy_permille: Option<i32>,
    pub(crate) sample_age: Option<Duration>,
    pub(crate) held_for: Option<Duration>,
    pub(crate) next_permit_in: Option<Duration>,
    pub(crate) admission: CpuAdmission,
    /// WARN while a hold runs: what an operator's start is told.
    pub(crate) verdict: SpawnGate,
}

impl CpuLaneReading {
    /// What an UNATTENDED start carrying no permit is judged by: the hold's
    /// WARN, except while its next permit is free.
    pub(crate) fn unattended_verdict(&self) -> SpawnGate {
        match self.admission {
            CpuAdmission::Wait(_) => self.verdict.clone(),
            CpuAdmission::Open | CpuAdmission::PermitFree => SpawnGate::Proceed,
        }
    }

    /// Admit one unattended start judged on this reading; see
    /// [`CpuLane::take`]. `Err` carries the WARN to refuse with: another start
    /// took the permit after this reading was made, or a hold began.
    pub(crate) fn take_permit(&self) -> Result<Option<CpuPermit>, SpawnGate> {
        let now = Instant::now();
        self.lane
            .take(now)
            .map_err(|_| self.lane.reading(now).verdict)
    }

    /// More starts this lane admits right now; `None` is no limit.
    pub(crate) fn launch_slots(&self) -> Option<usize> {
        match self.admission {
            CpuAdmission::Open => None,
            CpuAdmission::PermitFree => Some(1),
            CpuAdmission::Wait(_) => Some(0),
        }
    }

    /// The `/health` `spawnAdmission.cpu` block.
    pub(crate) fn health_json(&self) -> serde_json::Value {
        serde_json::json!({
            "metric": LaneMetric::CpuPressure.wire_name(),
            "state": self.state.as_str(),
            "psiCpuSomeAvg10": self.psi_some_avg10,
            "cpuBusyPermille": self.busy_permille,
            "sampleAgeSecs": self.sample_age.map(|d| d.as_secs()),
            "warnPsiCpuSomeAvg10": PSI_SOME_AVG10_TRIP,
            "warnCpuBusyPermille": CPU_BUSY_TRIP_PERMILLE,
            "heldForSecs": self.held_for.map(|d| d.as_secs()),
            "permitFree": self.admission == CpuAdmission::PermitFree,
            "nextPermitInSecs": self.next_permit_in.map(|d| d.as_secs()),
            "verdict": match self.verdict {
                SpawnGate::Proceed => "proceed",
                SpawnGate::Warn(_) => "warn",
                SpawnGate::Critical(_) => "critical",
            },
        })
    }
}

/// Start this lane's sampler, once per process. Off Linux there is no sensor
/// and nothing is started.
pub(crate) fn start_sampler() {
    #[cfg(target_os = "linux")]
    {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let spawned = std::thread::Builder::new()
                .name("cpu-lane".to_string())
                .spawn(|| {
                    let mut prev = None;
                    loop {
                        let psi = std::fs::read_to_string("/proc/pressure/cpu")
                            .ok()
                            .and_then(|t| crate::fleet::host_axes::parse_psi(&t))
                            .and_then(|p| p.some)
                            .map(|(avg10, _)| avg10);
                        let busy = crate::fleet::resource_sample::cpu_busy_since(&mut prev);
                        LIVE.observe(Instant::now(), psi, busy);
                        std::thread::sleep(SAMPLE_EVERY);
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(
                    "resource_guard: the processor lane's sampler did not start ({e}) — the lane \
                     reads unknown and holds nothing"
                );
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A lane with no reading, which holds nothing.
    pub(crate) fn quiet() -> &'static CpuLane {
        Box::leak(Box::new(CpuLane::new(true)))
    }

    /// A lane whose hold began `held_for` before `now`, tripping up to `now`.
    pub(crate) fn holding(now: Instant, held_for: Duration) -> &'static CpuLane {
        let lane = quiet();
        let since = now - held_for;
        lane.observe(since - SAMPLE_EVERY, Some(40.0), Some(960));
        let mut at = since;
        while at < now {
            lane.observe(at, Some(40.0), Some(960));
            at += SAMPLE_EVERY;
        }
        lane.observe(now, Some(40.0), Some(960));
        lane
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{holding, quiet};
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// An instant far enough from the clock's origin to subtract hours from.
    fn base() -> Instant {
        Instant::now() + secs(1_000_000)
    }

    /// The stored fleet samples of 2027-01-01 13:30Z to 22:00Z: epoch seconds,
    /// busy permille, pressure. **The pressure is avg60, a stand-in for avg10**:
    /// the fleet store keeps avg60 only.
    fn rows(csv: &str) -> Vec<(u64, Option<i32>, Option<f64>)> {
        csv.lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .map(|l| {
                let mut it = l.split(',');
                (
                    it.next().unwrap().parse().unwrap(),
                    it.next().unwrap().parse().ok(),
                    it.next().unwrap().parse().ok(),
                )
            })
            .collect()
    }

    const NAWA: &str = include_str!("fixtures/cpu-2027-01-01-nawa.csv");
    const NILAN: &str = include_str!("fixtures/cpu-2027-01-01-nilan.csv");

    /// 2027-01-01T00:00:00Z.
    const DAY: u64 = 1_798_761_600;
    fn at(h: u64, m: u64) -> u64 {
        DAY + h * 3_600 + m * 60
    }

    /// Replay rows through the real lane; the holds as `(first, last)` epoch
    /// seconds at which the lane read `holding` after a sample.
    fn episodes(rows: &[(u64, Option<i32>, Option<f64>)]) -> Vec<(u64, u64)> {
        let lane = quiet();
        let t0 = base();
        let mut out: Vec<(u64, u64)> = Vec::new();
        let mut open = false;
        for &(epoch, busy, psi) in rows {
            let now = t0 + secs(epoch - rows[0].0);
            lane.observe(now, psi, busy);
            let held = lane.reading(now).state == CpuLaneState::Holding;
            match (held, open) {
                (true, true) => out.last_mut().unwrap().1 = epoch,
                (true, false) => out.push((epoch, epoch)),
                _ => {}
            }
            open = held;
        }
        out
    }

    fn window(csv: &str, from: u64, to: u64) -> Vec<(u64, Option<i32>, Option<f64>)> {
        rows(csv)
            .into_iter()
            .filter(|r| r.0 >= from && r.0 < to)
            .collect()
    }

    #[test]
    fn nawa_window_is_one_hold_episode() {
        let six_hours = window(NAWA, at(14, 0), at(20, 0));
        assert_eq!(six_hours.len(), 587);
        let tripping = six_hours
            .iter()
            .filter(|(_, busy, psi)| trips(psi.unwrap(), busy.unwrap()))
            .count();
        assert_eq!(tripping, 530);
        // Without the hold's clearing time, each dip ends one: 24 of them.
        let mut bare = 0;
        let mut was = false;
        for (_, busy, psi) in &six_hours {
            let now = trips(psi.unwrap(), busy.unwrap());
            bare += usize::from(now && !was);
            was = now;
        }
        assert_eq!(bare, 24);
        assert_eq!(episodes(&six_hours).len(), 1);
    }

    #[test]
    fn nawa_is_released_once_the_load_has_gone() {
        let holds = episodes(&rows(NAWA));
        let of_the_load = holds
            .iter()
            .filter(|h| h.1 >= at(20, 0))
            .collect::<Vec<_>>();
        assert_eq!(of_the_load.len(), 1, "{holds:?}");
        assert!(of_the_load[0].1 < at(20, 31), "{holds:?}");
        assert!(
            !holds.iter().any(|h| h.1 >= at(21, 30)),
            "no hold from 21:30Z on: {holds:?}"
        );
    }

    #[test]
    fn nilan_holds_only_for_its_ten_busy_minutes() {
        let holds = episodes(&rows(NILAN));
        assert_eq!(holds.len(), 1, "{holds:?}");
        assert!(
            holds[0].0 >= at(16, 38) && holds[0].1 <= at(16, 52),
            "{holds:?}"
        );
    }

    #[test]
    fn a_reading_trips_only_when_both_limits_are_crossed() {
        assert!(trips(20.0, 876));
        assert!(!trips(20.0, 875), "875 is not above the limit");
        assert!(!trips(19.99, 876), "19.99 is under the limit");
        assert!(!trips(100.0, 400), "pressure alone: CI at its own limit");
        assert!(!trips(0.0, 1000), "busy alone: a computer used well");
    }

    #[test]
    fn two_tripping_readings_in_a_row_open_a_hold() {
        let lane = quiet();
        let t = base();
        let state = |now| lane.reading(now).state;
        lane.observe(t, Some(40.0), Some(960));
        assert_eq!(state(t), CpuLaneState::Clear);
        lane.observe(t + secs(30), Some(1.0), Some(960));
        lane.observe(t + secs(60), Some(40.0), Some(960));
        assert_eq!(state(t + secs(60)), CpuLaneState::Clear, "not in a row");
        // Two readings with an unread gap between them are not in a row either.
        lane.observe(t + secs(200), Some(40.0), Some(960));
        assert_eq!(state(t + secs(200)), CpuLaneState::Clear, "a gap");
        lane.observe(t + secs(230), Some(40.0), Some(960));
        assert_eq!(state(t + secs(230)), CpuLaneState::Holding);
    }

    #[test]
    fn a_hold_ends_300_seconds_after_its_last_tripping_reading() {
        let t = base();
        let lane = holding(t, secs(60));
        for n in 1..10 {
            lane.observe(t + secs(30 * n), Some(0.0), Some(100));
            assert_eq!(
                lane.reading(t + secs(30 * n)).state,
                CpuLaneState::Holding,
                "{} s after the last trip",
                30 * n
            );
        }
        lane.observe(t + secs(300), Some(0.0), Some(100));
        assert_eq!(lane.reading(t + secs(300)).state, CpuLaneState::Clear);
        // The message quotes the reading that tripped, not the calm one.
        let lane = holding(t, secs(60));
        lane.observe(t + secs(30), Some(3.0), Some(100));
        let SpawnGate::Warn(seen) = lane.reading(t + secs(30)).verdict else {
            panic!("held");
        };
        assert_eq!((seen.observed, seen.limit), (4_000, 2_000));
    }

    #[test]
    fn a_missing_or_stale_reading_never_holds() {
        let t = base();
        let none = quiet().reading(t);
        assert_eq!(none.state, CpuLaneState::Unknown);
        assert_eq!(none.verdict, SpawnGate::Proceed);

        let lane = holding(t, secs(900));
        let fresh = lane.reading(t + secs(90));
        assert_eq!(fresh.state, CpuLaneState::Holding);
        let stale = lane.reading(t + secs(91));
        assert_eq!(stale.state, CpuLaneState::Unknown);
        assert_eq!(stale.verdict, SpawnGate::Proceed);
        assert_eq!(stale.admission, CpuAdmission::Open);
        assert_eq!(stale.launch_slots(), None);

        for (psi, busy) in [(None, Some(990)), (Some(90.0), None), (None, None)] {
            let lane = holding(t, secs(900));
            lane.observe(t + secs(30), psi, busy);
            let r = lane.reading(t + secs(30));
            assert_eq!(r.state, CpuLaneState::Unknown, "{psi:?} {busy:?}");
            assert_eq!(r.admission, CpuAdmission::Open);
        }
    }

    #[test]
    fn a_computer_with_no_sensor_reads_not_supported() {
        static WINDOWS: CpuLane = CpuLane::new(false);
        let r = WINDOWS.reading(base());
        assert_eq!(r.state.as_str(), "not_supported");
        assert_eq!(r.verdict, SpawnGate::Proceed);
        assert_eq!(r.launch_slots(), None);
    }

    #[test]
    fn a_hold_is_a_warn_however_long_and_however_hard() {
        let t = base();
        let lane = quiet();
        for n in 0..1_000 {
            let now = t + secs(30 * n);
            lane.observe(now, Some(100.0), Some(1_000));
            assert!(!matches!(lane.reading(now).verdict, SpawnGate::Critical(_)));
        }
        assert!(matches!(
            lane.reading(t + secs(30 * 999)).verdict,
            SpawnGate::Warn(_)
        ));
    }

    /// Six hours of a full computer admit one unattended start per two minutes,
    /// none in the first ten, whichever door asks and however often.
    #[test]
    fn a_long_hold_admits_one_start_every_120_seconds() {
        let lane = quiet();
        let t = base();
        lane.observe(t - secs(30), Some(40.0), Some(960));
        let mut starts = Vec::new();
        for s in (0..=3_600).step_by(5) {
            let now = t + secs(s);
            if s % 30 == 0 {
                lane.observe(now, Some(40.0), Some(960));
            }
            for _door in 0..3 {
                let free = lane.reading(now).launch_slots();
                match lane.take(now) {
                    Ok(Some(_permit)) => {
                        assert_eq!(free, Some(1));
                        starts.push(s);
                    }
                    Ok(None) => panic!("the hold is open at {s}"),
                    Err(next) => {
                        assert_eq!(free, Some(0));
                        assert!(next > now);
                    }
                }
            }
        }
        let expected: Vec<u64> = (600..=3_600).step_by(120).collect();
        assert_eq!(starts, expected);
    }

    #[test]
    fn a_refunded_permit_is_free_again_and_a_superseded_one_is_not() {
        let t = base();
        let lane = holding(t, secs(900));
        let first = lane.take(t).unwrap().expect("free");
        assert!(lane.take(t + secs(1)).is_err());
        first.refund();
        let second = lane.take(t + secs(1)).unwrap().expect("free again");
        for n in 1..=4 {
            lane.observe(t + secs(30 * n), Some(40.0), Some(960));
        }
        let _later = lane.take(t + secs(121)).unwrap().expect("the next permit");
        second.refund();
        assert!(
            lane.take(t + secs(122)).is_err(),
            "an old refund does not free the later permit"
        );
    }
}
