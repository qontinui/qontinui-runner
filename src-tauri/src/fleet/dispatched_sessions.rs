//! The live census of coord-dispatched sessions this runner hosts, published on
//! the host-lane resource sample as `live_dispatched_sessions` (plan
//! `2026-12-03-coord-admission-reads-runner-load-and-the-tenant-in-flight-cap-stops-starving-repair-lanes`
//! Phase 2.3; the number coord's D3 backstop counts against its own in-flight
//! rows).
//!
//! ## Two populations, one count
//!
//! * **Terminal-hosted** sessions outlive the code that spawned them, so they
//!   are counted from the `TerminalManager` registry itself: every LIVE pane
//!   whose [`crate::terminal::TerminalSession::spawn_origin`] is a
//!   coord-dispatched origin. A pane that is gone from the registry, or whose
//!   process has exited, is not counted, so this half cannot drift from what
//!   the runner actually runs.
//!
//! ## Across a runner restart the count is a floor
//!
//! A pane re-adopted from its PTY holder after a restart keeps a
//! coord-dispatched origin only when its durable lifecycle record proves one
//! (`terminal::holder_boot_sweep::recorded_spawn_origin`): a gate
//! continuation, by its sticky `gate_id`. A re-adopted unit continuation or
//! condition check records no origin there and is re-adopted as a boot resume,
//! which is not counted. A headless session dies with the runner.
//! * **Headless** sessions (a headless or ACP continuation, a coord
//!   `spawn_requested` launch) live exactly as long as the future that awaits
//!   the child, so they are counted by a [`HeadlessDispatchGuard`] held across
//!   that await — released on every exit route, a panic or a cancelled future
//!   included.
//!
//! ## The `by_source` key
//!
//! Coord's `dispatch_source` vocabulary where the runner knows it:
//! `gate_continuation` and `unit_continuation` are the values coord stamps on
//! a continuation's own rows (`agent_runtime.rs` `GateContinuationPayload::allocation`).
//! Every other coord-dispatched session (a `spawn_requested` launch, a
//! condition check, a handoff) arrives with no `dispatch_source` on its
//! payload, so it is counted under `unknown` rather than given a name coord
//! never wrote.
//!
//! ## UNKNOWN, never 0
//!
//! When the terminal registry cannot be read (no `AppHandle`, no managed
//! state, a poisoned lock) the census is `None` and the field is OMITTED from
//! the sample. A fabricated `{"total": 0}` would tell coord a loaded box holds
//! nothing, which is the exact inversion the sample's other process-scoped
//! counters refuse ([`super::resource_sample::live_terminal_session_count`]).

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use crate::coord_drain_state::SpawnOrigin;

/// The `by_source` key for sessions whose coord `dispatch_source` this runner
/// does not know.
pub(crate) const UNKNOWN_SOURCE: &str = "unknown";

/// The `by_source` key for a coord-dispatched `origin`, or `None` when the
/// origin is not coord-dispatched (an operator tab, a looping agent, a
/// scheduler task, a boot resume, ...).
pub(crate) fn dispatch_source_key(origin: SpawnOrigin) -> Option<&'static str> {
    match origin {
        SpawnOrigin::GateContinuation | SpawnOrigin::UnitContinuation => Some(origin.as_wire()),
        SpawnOrigin::CoordDispatch => Some(UNKNOWN_SOURCE),
        SpawnOrigin::LoopingAgent
        | SpawnOrigin::Steward
        | SpawnOrigin::Respawn
        | SpawnOrigin::Scheduler
        | SpawnOrigin::Orchestration
        | SpawnOrigin::BootResume
        | SpawnOrigin::OperatorTerminal
        | SpawnOrigin::OperatorChat
        | SpawnOrigin::Unknown => None,
    }
}

/// Live headless coord-dispatched sessions, by `by_source` key.
static HEADLESS: LazyLock<Mutex<BTreeMap<&'static str, usize>>> = LazyLock::new(Default::default);

/// RAII count of one live headless coord-dispatched session. Hold it across
/// the await that lives as long as the child; dropping it un-counts the
/// session.
#[derive(Debug)]
#[must_use = "dropping the guard un-counts the session at once"]
pub(crate) struct HeadlessDispatchGuard(&'static str);

impl HeadlessDispatchGuard {
    /// Count one headless session under `source` (a `by_source` key —
    /// [`dispatch_source_key`] or [`UNKNOWN_SOURCE`]).
    pub(crate) fn enter(source: &'static str) -> Self {
        *HEADLESS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(source)
            .or_default() += 1;
        Self(source)
    }

    /// [`Self::enter`] for a spawn `origin`; `None` when the origin is not
    /// coord-dispatched.
    pub(crate) fn for_origin(origin: SpawnOrigin) -> Option<Self> {
        dispatch_source_key(origin).map(Self::enter)
    }
}

impl Drop for HeadlessDispatchGuard {
    fn drop(&mut self) {
        let mut map = HEADLESS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = map.get_mut(self.0) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(self.0);
            }
        }
    }
}

/// The headless half of the census, as it stands now.
fn headless_counts() -> BTreeMap<&'static str, usize> {
    HEADLESS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// PURE: fold the terminal panes' origins and the headless counts into the
/// wire shape `{"total": n, "by_source": {"<source>": n, ...}}`. Origins that
/// are not coord-dispatched are skipped; a source with no session is absent
/// from `by_source` rather than present as `0`.
pub(crate) fn census_json(
    terminal_origins: impl IntoIterator<Item = Option<SpawnOrigin>>,
    headless: &BTreeMap<&'static str, usize>,
) -> serde_json::Value {
    let mut by_source: BTreeMap<&'static str, usize> = BTreeMap::new();
    for origin in terminal_origins {
        // A pane with no recorded origin was not built by a tracked spawn
        // (a test fixture); it is not known to be coord-dispatched.
        if let Some(key) = origin.and_then(dispatch_source_key) {
            *by_source.entry(key).or_default() += 1;
        }
    }
    for (key, n) in headless {
        if *n > 0 {
            *by_source.entry(key).or_default() += n;
        }
    }
    let total: usize = by_source.values().sum();
    serde_json::json!({
        "total": total,
        "by_source": by_source,
    })
}

/// The live census, or `None` when the terminal registry cannot be read
/// (UNKNOWN — the field is then omitted, never sent as zero).
pub(crate) fn live_census() -> Option<serde_json::Value> {
    use std::sync::Arc;
    let app = crate::tauri_app_handle::current()?;
    let manager = tauri::Manager::try_state::<Arc<crate::terminal::TerminalManager>>(&app)?;
    let origins = manager.spawn_origins_checked()?;
    Some(census_json(origins, &headless_counts()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialises the tests that touch the process-global headless map.
    static LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn only_coord_dispatched_origins_have_a_source_key() {
        for origin in SpawnOrigin::ALL {
            let key = dispatch_source_key(origin);
            match origin {
                SpawnOrigin::GateContinuation => assert_eq!(key, Some("gate_continuation")),
                SpawnOrigin::UnitContinuation => assert_eq!(key, Some("unit_continuation")),
                SpawnOrigin::CoordDispatch => assert_eq!(key, Some("unknown")),
                _ => assert_eq!(key, None, "{origin} is not coord-dispatched"),
            }
        }
    }

    #[test]
    fn census_has_total_and_by_source() {
        let mut headless = BTreeMap::new();
        headless.insert("gate_continuation", 1usize);
        headless.insert("unknown", 2usize);
        let v = census_json(
            [
                Some(SpawnOrigin::GateContinuation),
                Some(SpawnOrigin::UnitContinuation),
                Some(SpawnOrigin::CoordDispatch),
                Some(SpawnOrigin::OperatorTerminal),
                Some(SpawnOrigin::LoopingAgent),
                None,
            ],
            &headless,
        );
        assert_eq!(
            v,
            serde_json::json!({
                "total": 6,
                "by_source": {
                    "gate_continuation": 2,
                    "unit_continuation": 1,
                    "unknown": 3,
                },
            })
        );
    }

    #[test]
    fn an_idle_census_is_a_measured_zero_with_an_empty_map() {
        let v = census_json([Some(SpawnOrigin::OperatorTerminal)], &BTreeMap::new());
        assert_eq!(v, serde_json::json!({"total": 0, "by_source": {}}));
    }

    #[test]
    fn headless_guard_counts_while_held_and_uncounts_on_drop() {
        let _l = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let before = headless_counts()
            .get("unit_continuation")
            .copied()
            .unwrap_or(0);
        let g1 = HeadlessDispatchGuard::for_origin(SpawnOrigin::UnitContinuation)
            .expect("unit continuation is coord-dispatched");
        let g2 = HeadlessDispatchGuard::enter("unit_continuation");
        assert_eq!(
            headless_counts().get("unit_continuation"),
            Some(&(before + 2))
        );
        drop(g1);
        assert_eq!(
            headless_counts().get("unit_continuation"),
            Some(&(before + 1))
        );
        drop(g2);
        assert_eq!(
            headless_counts()
                .get("unit_continuation")
                .copied()
                .unwrap_or(0),
            before
        );
        assert!(HeadlessDispatchGuard::for_origin(SpawnOrigin::OperatorChat).is_none());
    }
}
