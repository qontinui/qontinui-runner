//! The live census of coord-dispatched sessions this runner hosts, published on
//! the host-lane resource sample as `live_dispatched_sessions` (plan
//! `2026-12-03-coord-admission-reads-runner-load-and-the-tenant-in-flight-cap-stops-starving-repair-lanes`
//! Phase 2.3; the number coord's D3 backstop counts against its own in-flight
//! rows).
//!
//! ## Two populations, one count
//!
//! * **Terminal-hosted** sessions outlive the code that spawned them, so they
//!   are counted from the `TerminalManager` registry itself: every pane whose
//!   SHELL is alive and whose
//!   [`crate::terminal::session::TerminalSession::spawn_origin`] is a
//!   coord-dispatched origin. A pane that is gone from the registry, or whose
//!   shell has exited, is not counted. A pane whose `claude` exited back to a
//!   live shell prompt IS still counted: liveness here is the shell's, and
//!   telling the two apart needs a process walk per pane, which this read does
//!   not pay. That error runs high, never low.
//! * **Headless** sessions (a headless or ACP continuation, a coord
//!   `spawn_requested` launch) live exactly as long as the future that awaits
//!   the child, so they are counted by a [`HeadlessDispatchGuard`] held across
//!   that await — released on every exit route, a panic or a cancelled future
//!   included.
//!
//! ## `completeness`: across a runner restart the count can be a floor
//!
//! A pane that outlived the previous runner process keeps a coord-dispatched
//! origin only when its durable lifecycle record proves one, and the only such
//! proof is a gate continuation's sticky `gate_id`:
//!
//! * a pane re-adopted from its PTY holder
//!   (`terminal::holder_boot_sweep::recorded_spawn_origin`), and
//! * a gate continuation the boot restore resumed into a fresh pane
//!   (`commands::terminal::adopt_restored_continuation_in`)
//!
//! are both counted. Every other carried-over pane — a re-adopted or resumed
//! unit continuation, condition check or handoff — cannot be told apart from
//! an operator's own session, so it is not counted. Headless sessions die with
//! the runner and leave nothing to miss.
//!
//! The census says so in its own JSON rather than in this comment, because
//! coord reads the JSON: `"completeness": "exact"` when no live pane is in
//! that position, else `"floor"` with `"unattributed"`, the number of live
//! panes with no proven dispatched origin that MAY host a coord-dispatched
//! session: every pane whose spawn origin is `BootResume` (a holder
//! re-adoption, but also a fresh pane `POST /control/sessions/resume` opens,
//! which is not carried over at all) and every pane the boot restore resumed
//! this boot. It is a may-be count, not a carried-over count: it errs high,
//! so `total + unattributed` stays an upper bound on the dispatched sessions
//! the census cannot attribute. Expect `floor` as the normal state on a box
//! that restores tabs across a restart. Neither value is exact in the strict
//! sense either way: liveness is the pane's SHELL, so a pane whose claude
//! exited back to its prompt is still counted and `total` can run high. When the lifecycle
//! registry that names this boot's restored panes cannot be read, the census
//! is `floor` with `unattributed` counting only what the terminal registry
//! alone can name (holder re-adoptions), so it too is a lower bound.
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

use std::collections::{BTreeMap, BTreeSet};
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

/// One live pane as the census sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LivePane {
    /// The pane's (proven, else spawn-time) origin; `None` for a pane not
    /// built by a tracked spawn (a test fixture).
    pub origin: Option<SpawnOrigin>,
    /// Whether this boot's restore resumed a session into the pane.
    pub restored_this_boot: bool,
}

/// Whether `pane` has no proven dispatched origin yet may host a
/// coord-dispatched session: a `BootResume` pane (holder re-adoption or a
/// resume-door spawn) or one this boot's restore resumed. Errs high.
fn is_unattributed(pane: &LivePane) -> bool {
    let dispatched = pane.origin.and_then(dispatch_source_key).is_some();
    !dispatched && (pane.origin == Some(SpawnOrigin::BootResume) || pane.restored_this_boot)
}

/// PURE: fold the live panes and the headless counts into the wire shape
/// `{"total": n, "by_source": {"<source>": n, ...}, "completeness": "exact"}`,
/// or `"completeness": "floor", "unattributed": m` when `m` carried-over panes
/// could not be attributed or `restore_set_known` is false (see the module
/// doc). Panes that are not coord-dispatched are not counted; a source with no
/// session is absent from `by_source` rather than present as `0`.
pub(crate) fn census_json(
    panes: impl IntoIterator<Item = LivePane>,
    restore_set_known: bool,
    headless: &BTreeMap<&'static str, usize>,
) -> serde_json::Value {
    let mut by_source: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut unattributed = 0usize;
    for pane in panes {
        if let Some(key) = pane.origin.and_then(dispatch_source_key) {
            *by_source.entry(key).or_default() += 1;
        } else if is_unattributed(&pane) {
            unattributed += 1;
        }
    }
    for (key, n) in headless {
        if *n > 0 {
            *by_source.entry(key).or_default() += n;
        }
    }
    let total: usize = by_source.values().sum();
    if unattributed == 0 && restore_set_known {
        serde_json::json!({
            "total": total,
            "by_source": by_source,
            "completeness": "exact",
        })
    } else {
        serde_json::json!({
            "total": total,
            "by_source": by_source,
            "completeness": "floor",
            "unattributed": unattributed,
        })
    }
}

/// The terminal ids this boot's restore resumed a session into, or `None`
/// when that cannot be read (no managed lifecycle store, an unreadable one,
/// or no recorded boot instant).
fn restored_this_boot_terminals(app: &tauri::AppHandle) -> Option<BTreeSet<String>> {
    use crate::session::session_lifecycle_store::{
        SessionLifecycleStore, RESTORE_TIER_TERMINAL_ONLY,
    };
    let boot_ms = crate::session::tracking_health::primary_boot_unix_millis()?;
    let store = tauri::Manager::try_state::<std::sync::Arc<SessionLifecycleStore>>(app)?;
    let records = store.all_records_checked().ok()?;
    Some(
        records
            .into_iter()
            .filter(|r| r.state == "open")
            .filter(|r| r.restored_from_boot_at.is_some_and(|t| t >= boot_ms))
            // A terminal-only restore brought back a bare shell, no session.
            .filter(|r| r.restore_tier.as_deref() != Some(RESTORE_TIER_TERMINAL_ONLY))
            .map(|r| r.terminal_id)
            .filter(|t| !t.trim().is_empty())
            .collect(),
    )
}

/// The live census, or `None` when the terminal registry cannot be read
/// (UNKNOWN — the field is then omitted, never sent as zero).
pub(crate) fn live_census() -> Option<serde_json::Value> {
    use std::sync::Arc;
    let app = crate::tauri_app_handle::current()?;
    let manager = tauri::Manager::try_state::<Arc<crate::terminal::TerminalManager>>(&app)?;
    let panes = manager.spawn_origins_checked()?;
    let restored = restored_this_boot_terminals(&app);
    let live = panes.into_iter().map(|(id, origin)| LivePane {
        origin,
        restored_this_boot: restored.as_ref().is_some_and(|r| r.contains(&id)),
    });
    Some(census_json(live, restored.is_some(), &headless_counts()))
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

    /// A pane spawned by this runner process, not carried over.
    fn fresh(origin: Option<SpawnOrigin>) -> LivePane {
        LivePane {
            origin,
            restored_this_boot: false,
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
            ]
            .map(fresh),
            true,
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
                "completeness": "exact",
            })
        );
    }

    #[test]
    fn an_idle_census_is_a_measured_zero_with_an_empty_map() {
        let v = census_json(
            [fresh(Some(SpawnOrigin::OperatorTerminal))],
            true,
            &BTreeMap::new(),
        );
        assert_eq!(
            v,
            serde_json::json!({"total": 0, "by_source": {}, "completeness": "exact"})
        );
    }

    /// Review r2 C1: a carried-over pane with no proven origin makes the
    /// census a FLOOR, and the JSON names how many such panes there are — a
    /// holder re-adoption left as a boot resume, and a pane this boot's
    /// restore resumed into an operator tab. A carried-over pane whose origin
    /// WAS proven is counted and does not degrade the census; a fresh operator
    /// tab is neither.
    #[test]
    fn carried_over_panes_with_no_proven_origin_make_the_census_a_floor() {
        let v = census_json(
            [
                fresh(Some(SpawnOrigin::BootResume)),
                LivePane {
                    origin: Some(SpawnOrigin::OperatorTerminal),
                    restored_this_boot: true,
                },
                LivePane {
                    origin: Some(SpawnOrigin::GateContinuation),
                    restored_this_boot: true,
                },
                fresh(Some(SpawnOrigin::OperatorTerminal)),
            ],
            true,
            &BTreeMap::new(),
        );
        assert_eq!(
            v,
            serde_json::json!({
                "total": 1,
                "by_source": {"gate_continuation": 1},
                "completeness": "floor",
                "unattributed": 2,
            })
        );
    }

    /// Review r2 C1: when this boot's restored panes cannot be named, the
    /// census cannot claim to be exact even with nothing unattributed.
    #[test]
    fn an_unreadable_restore_set_makes_the_census_a_floor() {
        let v = census_json(
            [fresh(Some(SpawnOrigin::OperatorTerminal))],
            false,
            &BTreeMap::new(),
        );
        assert_eq!(
            v,
            serde_json::json!({
                "total": 0,
                "by_source": {},
                "completeness": "floor",
                "unattributed": 0,
            })
        );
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
