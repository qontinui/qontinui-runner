//! The memory ladder scaled to the machine — SHADOW ONLY.
//!
//! Plan `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`,
//! Phase 2. The shipped memory floors are absolute GiB constants, correct for a
//! box of about [`REFERENCE_COMMIT_LIMIT`] and too low to be reached in time on
//! a bigger one. This module derives what the ladder WOULD be at the machine's
//! own size, judges the fleet sampler's readings against it, and counts and logs
//! where the answer differs from the shipped one.
//!
//! **Nothing here changes a verdict.** No gate reads this module. Arming a scaled
//! ladder is a separate change with its own evidence, which these counts are.
//!
//! ## Two candidates, because two plans propose one
//!
//! - **`linear`** (this plan): ONE factor, [`commit_ladder_scale`], on every rung
//!   and on the caps, so the ladder keeps its order by construction.
//! - **`fraction`** (plan
//!   `2026-11-04-no-machine-budget-spans-every-spawn-path-and-nothing-sheds-load-from-running-sessions`):
//!   warn at 8 % and refuse at 4 % of the total, never below the shipped floors,
//!   with a ceiling of 25 % of the total. It defines the session pair only, so it
//!   has no `ci_node` rung to compare.
//!
//! Both are folded by [`super::fold_floors`], the fold the enforced floors go
//! through, with only the machine-owned terms replaced: a floor the machine owner
//! or the tenant wrote is an absolute figure and is never multiplied.

use std::sync::Mutex;

use super::{evaluate, fold_floors, format_gib, Lane, SessionFloors, SESSION_FLOOR_MAX_BYTES};
use crate::ci_node::admission::{
    DEFER_FREE_COMMIT_GB, MAX_SESSION_DEFER_FLOOR_GB, MIN_FREE_COMMIT_GB,
};
use crate::settings::SessionGuardSettings;

const GIB_BYTES: u64 = 1024 * 1024 * 1024;

/// The machine size the shipped memory ladder is already right for: 32 GiB, the
/// commit limit of a 16 GiB box with Windows' default pagefile. There the shipped
/// 3 / 1.5 GiB session floors are 9.4 % / 4.7 % of the total. PROVISIONAL: the
/// replay that would arm a scaled ladder confirms or moves it.
pub(crate) const REFERENCE_COMMIT_LIMIT: u64 = 32 * GIB_BYTES;

/// The largest factor [`commit_ladder_scale`] applies. Bounds what a very large
/// (or misreported) total may compose, for the reason
/// [`SESSION_FLOOR_MAX_BYTES`]' doc gives: an unreachable floor does not make the
/// guard stricter, it makes the machine unusable.
pub(crate) const SCALE_MAX: f64 = 4.0;

/// The `fraction` candidate's warn / refuse floors and ceiling, in percent of the
/// machine's total.
const FRACTION_WARN_PCT: u64 = 8;
const FRACTION_CRITICAL_PCT: u64 = 4;
const FRACTION_CEILING_PCT: u64 = 25;

/// How far to scale the memory ladder on a machine whose total is `basis`. PURE.
///
/// `basis` is the total PAIRED with the free reading the floors judge
/// ([`crate::fleet::machine_capability`]'s `ladderBasis`), never the Linux
/// kernel's `CommitLimit`.
///
/// Clamped to at least `1.0`: a box below the reference gets the shipped
/// constants, never looser ones. No total, and a total of `0` (a probe that
/// answered nonsense), both give EXACTLY `1.0`: UNKNOWN neither loosens
/// protection nor manufactures any.
pub(crate) fn commit_ladder_scale(basis: Option<u64>) -> f64 {
    match basis {
        None | Some(0) => 1.0,
        Some(total) => (total as f64 / REFERENCE_COMMIT_LIMIT as f64).clamp(1.0, SCALE_MAX),
    }
}

/// Why [`commit_ladder_scale`] gave the factor it gave, so a `1.0` says whether
/// the machine is small or its size is UNKNOWN. PURE.
pub(crate) fn scale_source(basis: Option<u64>) -> &'static str {
    match basis {
        None | Some(0) => "unknown_identity",
        Some(total) if total <= REFERENCE_COMMIT_LIMIT => "below_reference",
        Some(_) => "derived",
    }
}

/// `base × scale`. A scale of `1.0` returns `base` itself rather than a float
/// round-trip of it, which is what makes the identity exact for every `u64`.
fn scale_bytes(base: u64, scale: f64) -> u64 {
    if scale <= 1.0 {
        return base;
    }
    // `as` from f64 saturates, so an absurd product cannot wrap.
    (base as f64 * scale).round() as u64
}

/// The two session floors, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionRungs {
    pub(crate) warn: u64,
    pub(crate) critical: u64,
}

/// Every free-commit rung the runner itself enforces, at one scale, in bytes.
///
/// `cargo-guard.sh`'s and the supervisor's rungs are out of process and are not
/// modelled here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommitLadder {
    pub(crate) session: SessionRungs,
    /// `ci_node`'s defer floor: `defer_commit_floor_gb`'s rule at this scale.
    pub(crate) ci_defer: u64,
    /// `ci_node`'s hard reject floor.
    pub(crate) ci_reject: u64,
}

fn session_rungs(folded: &SessionGuardSettings) -> SessionRungs {
    SessionRungs {
        warn: folded.warn_free_commit_bytes,
        critical: folded.critical_free_commit_bytes,
    }
}

/// The `linear` candidate at `scale`. PURE. At `1.0` every rung is the shipped
/// one byte for byte, so this is also how the shipped ladder is spelled here.
///
/// The caps scale with the rungs. Against fixed caps the ladder would invert at
/// the top: at 4.0 the reject floor (16 GiB, uncapped) would sit above a defer
/// floor capped at 12.
pub(crate) fn linear_ladder(
    local: &SessionGuardSettings,
    fleet: SessionFloors,
    scale: f64,
) -> CommitLadder {
    let shipped = SessionGuardSettings::default();
    let (folded, _) = fold_floors(
        local,
        fleet,
        scale_bytes(shipped.warn_free_commit_bytes, scale),
        scale_bytes(shipped.critical_free_commit_bytes, scale),
        scale_bytes(SESSION_FLOOR_MAX_BYTES, scale),
    );
    let defer = scale_bytes(DEFER_FREE_COMMIT_GB * GIB_BYTES, scale);
    // `probe_headroom` hands the session term to `defer_commit_floor_gb` only
    // while the guard is enabled, and that rule rounds it UP to whole GiB.
    let ci_defer = if local.enabled {
        let session_term = folded
            .warn_free_commit_bytes
            .div_ceil(GIB_BYTES)
            .saturating_mul(GIB_BYTES);
        defer.max(session_term.min(scale_bytes(MAX_SESSION_DEFER_FLOOR_GB * GIB_BYTES, scale)))
    } else {
        defer
    };
    CommitLadder {
        session: session_rungs(&folded),
        ci_defer,
        ci_reject: scale_bytes(MIN_FREE_COMMIT_GB * GIB_BYTES, scale),
    }
}

/// The `fraction` candidate's session pair. PURE. An UNKNOWN total gives the
/// shipped pair.
///
/// The shipped floors win over the ceiling: on a box so small that 25 % of it is
/// under 3 GiB, the ceiling is held at the shipped warn floor.
pub(crate) fn fraction_rungs(
    local: &SessionGuardSettings,
    fleet: SessionFloors,
    basis: Option<u64>,
) -> SessionRungs {
    let shipped = SessionGuardSettings::default();
    let Some(total) = basis.filter(|t| *t > 0) else {
        return linear_ladder(local, fleet, 1.0).session;
    };
    let pct = |p: u64| (u128::from(total) * u128::from(p) / 100) as u64;
    let (folded, _) = fold_floors(
        local,
        fleet,
        shipped.warn_free_commit_bytes.max(pct(FRACTION_WARN_PCT)),
        shipped
            .critical_free_commit_bytes
            .max(pct(FRACTION_CRITICAL_PCT)),
        shipped
            .warn_free_commit_bytes
            .max(pct(FRACTION_CEILING_PCT)),
    );
    session_rungs(&folded)
}

/// All three ladders on one machine.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Ladders {
    scale: f64,
    source: &'static str,
    shipped: CommitLadder,
    linear: CommitLadder,
    fraction: SessionRungs,
}

fn ladders(local: &SessionGuardSettings, fleet: SessionFloors, basis: Option<u64>) -> Ladders {
    let scale = commit_ladder_scale(basis);
    Ladders {
        scale,
        source: scale_source(basis),
        shipped: linear_ladder(local, fleet, 1.0),
        linear: linear_ladder(local, fleet, scale),
        fraction: fraction_rungs(local, fleet, basis),
    }
}

/// What the session gate answers for `free` against `rungs`: `"proceed"`,
/// `"warn"` or `"critical"`. PURE. Goes through [`evaluate`], so the shadow has
/// the real gate's boundaries and its disabled-guard arm.
fn session_verdict(free: u64, local: &SessionGuardSettings, rungs: SessionRungs) -> &'static str {
    let guard = SessionGuardSettings {
        warn_free_commit_bytes: rungs.warn,
        critical_free_commit_bytes: rungs.critical,
        ..local.clone()
    };
    evaluate(Lane::Host.as_str(), Some(free), &guard)
        .tripped()
        .map_or("proceed", |(word, _)| word)
}

/// What each ladder answers for one free-commit reading. The `ci_node` figures
/// cover its COMMIT arm only; its other arms do not read this ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Verdicts {
    shipped_session: &'static str,
    linear_session: &'static str,
    fraction_session: &'static str,
    /// (shipped, linear): would `ci_node` defer / reject a build.
    ci_defer: (bool, bool),
    ci_reject: (bool, bool),
}

fn verdicts(free: u64, local: &SessionGuardSettings, l: &Ladders) -> Verdicts {
    Verdicts {
        shipped_session: session_verdict(free, local, l.shipped.session),
        linear_session: session_verdict(free, local, l.linear.session),
        fraction_session: session_verdict(free, local, l.fraction),
        ci_defer: (free < l.shipped.ci_defer, free < l.linear.ci_defer),
        ci_reject: (free < l.shipped.ci_reject, free < l.linear.ci_reject),
    }
}

/// Counts since this process started. `samples` is the denominator of every
/// disagreement; `unreadable` samples had no free-commit reading, on which every
/// ladder fails open, so they were judged by none of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShadowCounts {
    pub(crate) samples: u64,
    pub(crate) unreadable: u64,
    pub(crate) linear_session_disagreements: u64,
    pub(crate) linear_ci_defer_disagreements: u64,
    pub(crate) linear_ci_reject_disagreements: u64,
    pub(crate) fraction_session_disagreements: u64,
}

impl ShadowCounts {
    const ZERO: ShadowCounts = ShadowCounts {
        samples: 0,
        unreadable: 0,
        linear_session_disagreements: 0,
        linear_ci_defer_disagreements: 0,
        linear_ci_reject_disagreements: 0,
        fraction_session_disagreements: 0,
    };

    fn record(&mut self, verdicts: Option<Verdicts>) {
        let Some(v) = verdicts else {
            self.unreadable += 1;
            return;
        };
        self.samples += 1;
        self.linear_session_disagreements += u64::from(v.linear_session != v.shipped_session);
        self.linear_ci_defer_disagreements += u64::from(v.ci_defer.0 != v.ci_defer.1);
        self.linear_ci_reject_disagreements += u64::from(v.ci_reject.0 != v.ci_reject.1);
        self.fraction_session_disagreements += u64::from(v.fraction_session != v.shipped_session);
    }
}

/// The part of an observation that makes it news. Figures are keyed at
/// hundredths (of the factor, of a GiB), so a system-managed pagefile growing by
/// a few MiB is not a new line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Edge {
    scale_centi: u64,
    source: &'static str,
    rungs_centi_gib: [u64; 10],
    verdicts: Option<Verdicts>,
}

fn edge(l: &Ladders, verdicts: Option<Verdicts>) -> Edge {
    let centi = |bytes: u64| (bytes as f64 / GIB_BYTES as f64 * 100.0).round() as u64;
    Edge {
        scale_centi: (l.scale * 100.0).round() as u64,
        source: l.source,
        rungs_centi_gib: [
            l.shipped.session.warn,
            l.shipped.session.critical,
            l.shipped.ci_defer,
            l.shipped.ci_reject,
            l.linear.session.warn,
            l.linear.session.critical,
            l.linear.ci_defer,
            l.linear.ci_reject,
            l.fraction.warn,
            l.fraction.critical,
        ]
        .map(centi),
        verdicts,
    }
}

/// The counts, and the last observation logged.
#[derive(Debug)]
struct ShadowState {
    counts: ShadowCounts,
    last: Option<Edge>,
}

impl ShadowState {
    const NEW: ShadowState = ShadowState {
        counts: ShadowCounts::ZERO,
        last: None,
    };

    /// Count one observation; `true` when it differs from the last one and is
    /// worth a line.
    fn observe(&mut self, l: &Ladders, verdicts: Option<Verdicts>) -> bool {
        self.counts.record(verdicts);
        let now = edge(l, verdicts);
        self.last.replace(now) != Some(now)
    }
}

static STATE: Mutex<ShadowState> = Mutex::new(ShadowState::NEW);

/// Judge one fleet sample against the shipped ladder and both candidates, count
/// it, and log it when it is news. **Changes no verdict.**
///
/// Called from `fleet::resource_sample::collect_host_lane`, on a blocking thread
/// and off every spawn path, with the reading that sample publishes. It takes no
/// reading of its own; it takes two short locks, the fleet-floor cache's and this
/// module's counters.
/// The first observation after boot always logs, which gives a reader of the log
/// its baseline.
pub(crate) fn note_sample(
    basis: Option<u64>,
    free_commit: Option<u64>,
    local: &SessionGuardSettings,
) {
    let fleet = crate::mcp::fleet_policy_poller::fleet_session_floors(Lane::Host.as_str());
    let l = ladders(local, fleet, basis);
    let v = free_commit.map(|free| verdicts(free, local, &l));
    let (news, counts) = {
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        (state.observe(&l, v), state.counts)
    };
    if !news {
        return;
    }
    let or_unknown = |bytes: Option<u64>| bytes.map_or("UNKNOWN".to_string(), format_gib);
    tracing::info!(
        target: "resource_guard::commit_ladder_shadow",
        scale = l.scale,
        scale_source = l.source,
        verdicts = ?v,
        counts = ?counts,
        "resource_guard: SHADOW memory ladder, enforces nothing. Free {} of {}. Shipped: session \
         {} / {}, ci_node defer {} / reject {}. Linear at {:.2}: session {} / {}, ci_node defer \
         {} / reject {}. Fraction: session {} / {}",
        or_unknown(free_commit),
        or_unknown(basis),
        format_gib(l.shipped.session.warn),
        format_gib(l.shipped.session.critical),
        format_gib(l.shipped.ci_defer),
        format_gib(l.shipped.ci_reject),
        l.scale,
        format_gib(l.linear.session.warn),
        format_gib(l.linear.session.critical),
        format_gib(l.linear.ci_defer),
        format_gib(l.linear.ci_reject),
        format_gib(l.fraction.warn),
        format_gib(l.fraction.critical),
    );
}

/// The `/health` `commitLadderShadow` block for a machine whose ladder basis is
/// `basis`. The rungs are derived now; the counts are [`note_sample`]'s.
///
/// `samples: 0` means nothing has been judged, never that the ladders agree. A
/// secondary runner never samples. A primary counts only while it is paired, has
/// a coord base and holds a usable device credential, and first samples seconds
/// after boot.
pub(crate) fn health_json(basis: Option<u64>) -> serde_json::Value {
    let local = crate::settings::get_session_guard_settings();
    let fleet = crate::mcp::fleet_policy_poller::fleet_session_floors(Lane::Host.as_str());
    let counts = STATE.lock().unwrap_or_else(|e| e.into_inner()).counts;
    shadow_json(&ladders(&local, fleet, basis), counts)
}

fn shadow_json(l: &Ladders, counts: ShadowCounts) -> serde_json::Value {
    serde_json::json!({
        "armed": false,
        "scale": l.scale,
        "scaleSource": l.source,
        "scaleMax": SCALE_MAX,
        "referenceBytes": REFERENCE_COMMIT_LIMIT,
        "shipped": l.shipped,
        "linear": l.linear,
        "fraction": { "session": l.fraction },
        "countsSinceBoot": counts,
    })
}

#[cfg(test)]
mod tests {
    use super::super::merge_floors;
    use super::*;
    use crate::ci_node::admission::defer_commit_floor_gb;

    /// MSI, the operator box of the plan's worked example: 71.71 GiB.
    const MSI: u64 = 75_191_424 * 1024;

    fn guard(warn: u64, critical: u64) -> SessionGuardSettings {
        SessionGuardSettings {
            warn_free_commit_bytes: warn,
            critical_free_commit_bytes: critical,
            ..SessionGuardSettings::default()
        }
    }

    fn fleet(warn: Option<u64>, critical: Option<u64>) -> SessionFloors {
        SessionFloors {
            warn_free_bytes: warn,
            critical_free_bytes: critical,
            ..SessionFloors::default()
        }
    }

    fn scales() -> impl Iterator<Item = f64> {
        (100..=400).map(|c| f64::from(c) / 100.0)
    }

    fn assert_gib(actual: u64, expected: f64, what: &str) {
        let gib = actual as f64 / GIB_BYTES as f64;
        assert!((gib - expected).abs() < 0.01, "{what}: {gib:.4}");
    }

    #[test]
    fn unknown_and_small_machines_are_exactly_the_identity_and_say_which() {
        for (basis, source) in [
            (None, "unknown_identity"),
            (Some(0), "unknown_identity"),
            (Some(1), "below_reference"),
            (Some(REFERENCE_COMMIT_LIMIT), "below_reference"),
        ] {
            assert_eq!(commit_ladder_scale(basis), 1.0, "{basis:?}");
            assert_eq!(scale_source(basis), source, "{basis:?}");
        }
        assert_eq!(scale_source(Some(REFERENCE_COMMIT_LIMIT + 1)), "derived");
        assert_eq!(commit_ladder_scale(Some(u64::MAX)), SCALE_MAX);
    }

    /// At 1.0 every rung equals what the ENFORCED functions answer, byte for
    /// byte: `merge_floors` for the session pair, `defer_commit_floor_gb` over it
    /// for the CI defer rung, as `probe_headroom` composes them.
    #[test]
    fn at_scale_one_every_rung_is_the_enforced_one() {
        let guards = [
            SessionGuardSettings::default(),
            guard(5 * GIB_BYTES + 123, 2 * GIB_BYTES),
            guard(20 * GIB_BYTES, 20 * GIB_BYTES),
            guard(0, 0),
            SessionGuardSettings {
                enabled: false,
                ..guard(9 * GIB_BYTES, GIB_BYTES)
            },
        ];
        let fleets = [
            fleet(None, None),
            fleet(Some(10 * GIB_BYTES + 1), None),
            fleet(None, Some(6 * GIB_BYTES)),
            fleet(Some(u64::MAX), Some(u64::MAX)),
        ];
        for local in &guards {
            for f in fleets {
                let enforced = merge_floors(local, f);
                let session_term = local.enabled.then_some(enforced.warn_free_commit_bytes);
                assert_eq!(
                    linear_ladder(local, f, 1.0),
                    CommitLadder {
                        session: session_rungs(&enforced),
                        ci_defer: defer_commit_floor_gb(session_term) * GIB_BYTES,
                        ci_reject: MIN_FREE_COMMIT_GB * GIB_BYTES,
                    },
                    "{local:?} {f:?}"
                );
                for basis in [None, Some(0)] {
                    assert_eq!(fraction_rungs(local, f, basis), session_rungs(&enforced));
                }
            }
        }
    }

    /// A floor somebody wrote is absolute: above the scaled default and under the
    /// scaled cap it comes through unmultiplied, from either author.
    #[test]
    fn explicit_floors_are_never_multiplied() {
        for scale in scales() {
            let default_warn = scale_bytes(3 * GIB_BYTES, scale);
            let default_critical = scale_bytes(3 * GIB_BYTES / 2, scale);
            let cap = scale_bytes(SESSION_FLOOR_MAX_BYTES, scale);
            for (warn, critical) in [
                (4 * GIB_BYTES + 7, 2 * GIB_BYTES + 7),
                (12 * GIB_BYTES, 6 * GIB_BYTES),
                (30 * GIB_BYTES, 10 * GIB_BYTES),
            ] {
                let want_warn = warn.max(default_warn).min(cap);
                let want = SessionRungs {
                    warn: want_warn,
                    critical: critical.max(default_critical).min(want_warn),
                };
                let by_local = linear_ladder(&guard(warn, critical), fleet(None, None), scale);
                let by_fleet = linear_ladder(
                    &SessionGuardSettings::default(),
                    fleet(Some(warn), Some(critical)),
                    scale,
                );
                assert_eq!(by_local.session, want, "local at {scale}");
                assert_eq!(by_fleet.session, want, "fleet at {scale}");
            }
        }
    }

    /// On default settings the ladder keeps its order at every scale, and no cap
    /// is what orders two rungs: each is its own unclamped `base × scale`.
    #[test]
    fn the_scaled_ladder_keeps_its_order_and_no_cap_binds() {
        for scale in scales() {
            let l = linear_ladder(&SessionGuardSettings::default(), fleet(None, None), scale);
            assert!(l.ci_defer > l.ci_reject, "{scale}: {l:?}");
            assert!(l.ci_reject > l.session.warn, "{scale}: {l:?}");
            assert!(l.session.warn > l.session.critical, "{scale}: {l:?}");
            assert_eq!(l.session.warn, scale_bytes(3 * GIB_BYTES, scale));
            assert_eq!(l.session.critical, scale_bytes(3 * GIB_BYTES / 2, scale));
            assert_eq!(l.ci_defer, scale_bytes(8 * GIB_BYTES, scale));
        }
    }

    #[test]
    fn the_worked_examples() {
        let l = ladders(
            &SessionGuardSettings::default(),
            fleet(None, None),
            Some(MSI),
        );
        assert!((l.scale - 2.24).abs() < 0.005, "{}", l.scale);
        assert_gib(l.linear.session.warn, 6.72, "warn");
        assert_gib(l.linear.session.critical, 3.36, "critical");
        assert_gib(l.linear.ci_reject, 8.96, "reject");
        assert_gib(l.linear.ci_defer, 17.93, "defer");
        assert_gib(l.fraction.warn, 5.74, "fraction warn");
        assert_gib(l.fraction.critical, 2.87, "fraction critical");

        // A 377 GiB box: the factor is capped.
        let l = ladders(
            &SessionGuardSettings::default(),
            fleet(None, None),
            Some(377 * GIB_BYTES),
        );
        assert_eq!(l.scale, SCALE_MAX);
        assert_eq!(l.linear.ci_defer, 32 * GIB_BYTES);
        assert_eq!(l.linear.ci_reject, 16 * GIB_BYTES);
        assert_eq!(l.linear.session.warn, 12 * GIB_BYTES);
        assert_eq!(l.linear.session.critical, 6 * GIB_BYTES);
    }

    /// The fraction candidate never goes under the shipped pair, and its ceiling
    /// binds an explicit floor at a quarter of the machine.
    #[test]
    fn the_fraction_candidate_holds_its_minimum_and_its_ceiling() {
        let defaults = SessionGuardSettings::default();
        for total_gib in [4u64, 8, 16, 32] {
            let r = fraction_rungs(&defaults, fleet(None, None), Some(total_gib * GIB_BYTES));
            assert_eq!(r, session_rungs(&defaults), "{total_gib} GiB");
        }
        let r = fraction_rungs(
            &guard(100 * GIB_BYTES, 100 * GIB_BYTES),
            fleet(None, None),
            Some(64 * GIB_BYTES),
        );
        assert_eq!(r.warn, 16 * GIB_BYTES);
        assert_eq!(r.critical, 16 * GIB_BYTES);
    }

    /// The MSI box at 5 GiB free: today nothing speaks but CI's defer; the linear
    /// ladder would warn and reject a build, the fraction ladder would warn.
    #[test]
    fn a_disagreement_is_counted_per_rung_and_an_unreadable_sample_by_none() {
        let local = SessionGuardSettings::default();
        let l = ladders(&local, fleet(None, None), Some(MSI));
        let v = verdicts(5 * GIB_BYTES, &local, &l);
        assert_eq!(
            (v.shipped_session, v.linear_session, v.fraction_session),
            ("proceed", "warn", "warn")
        );
        assert_eq!(v.ci_defer, (true, true));
        assert_eq!(v.ci_reject, (false, true));

        let mut state = ShadowState::NEW;
        assert!(state.observe(&l, Some(v)), "the first observation is news");
        assert!(!state.observe(&l, Some(v)), "the same one is not");
        assert!(state.observe(&l, None), "a sensor going dark is");
        let roomy = verdicts(60 * GIB_BYTES, &local, &l);
        assert!(state.observe(&l, Some(roomy)));
        assert_eq!(
            state.counts,
            ShadowCounts {
                samples: 3,
                unreadable: 1,
                linear_session_disagreements: 2,
                linear_ci_defer_disagreements: 0,
                linear_ci_reject_disagreements: 2,
                fraction_session_disagreements: 2,
            }
        );
    }

    /// A capability that goes dark is news even though the factor stays 1.0, and
    /// a few MiB of pagefile growth is not.
    #[test]
    fn the_edge_ignores_drift_and_notices_the_source() {
        let local = SessionGuardSettings::default();
        let at = |basis| ladders(&local, fleet(None, None), basis);
        assert_ne!(edge(&at(None), None), edge(&at(Some(16 * GIB_BYTES)), None));
        let base = 64 * GIB_BYTES;
        assert_eq!(
            edge(&at(Some(base)), None),
            edge(&at(Some(base + 4 * 1024 * 1024)), None)
        );
    }

    /// A disabled guard has no session verdict on any ladder, as in the real gate.
    #[test]
    fn a_disabled_guard_never_disagrees_on_the_session_lane() {
        let local = SessionGuardSettings {
            enabled: false,
            ..SessionGuardSettings::default()
        };
        let l = ladders(&local, fleet(None, None), Some(MSI));
        let v = verdicts(1, &local, &l);
        assert_eq!(v.linear_session, "proceed");
        assert_eq!(v.fraction_session, "proceed");
    }

    #[test]
    fn the_health_block_says_it_is_not_armed_and_names_its_figures() {
        let l = ladders(
            &SessionGuardSettings::default(),
            fleet(None, None),
            Some(MSI),
        );
        let json = shadow_json(&l, ShadowCounts::ZERO);
        assert_eq!(json["armed"], false);
        assert_eq!(json["scaleSource"], "derived");
        assert_eq!(json["shipped"]["session"]["warn"], 3 * GIB_BYTES);
        assert_eq!(json["linear"]["ciDefer"], l.linear.ci_defer);
        assert_eq!(json["fraction"]["session"]["critical"], l.fraction.critical);
        assert_eq!(json["countsSinceBoot"]["samples"], 0);
        assert_eq!(json["countsSinceBoot"]["fractionSessionDisagreements"], 0);
    }
}
