//! Coord desired-state reconciliation — the PURE resolver.
//!
//! Phase 8 of plan `2026-07-17-session-autonomy-fabric.md`. Phase 1's Tier-0
//! supervisor decided whether to keep a looping agent alive from ONE input: the
//! runner-local registry flag. That is correct for a single machine and wrong
//! for a fleet — five runners each reading their own local registry will each
//! keep "the" merge shepherd alive, and the tenant gets five shepherds.
//!
//! Phase 8 makes COORD the declared source of truth ("this tenant wants N merge
//! shepherds, armed") and leaves the local registry as the fallback. This module
//! is the pure fold of those two inputs into one answer; the impure poll lives
//! in the bin at `looping_agent_coord.rs`, and the actual mutual exclusion is
//! enforced by the slot leases in [`super::lease`] — this resolver only decides
//! WHETHER and HOW MANY, never WHO.
//!
//! ## Fail-safe contract (the important part)
//!
//! Coord `armed = false`, no rule for the role, or coord UNREACHABLE all fall
//! back to the local registry posture. Since the operator decision of
//! 2026-10-30 that posture is seeded `enabled = true` (see
//! `registry::builtin_merge_shepherd`), so this resolver alone no longer keeps
//! an unreachable coord from being read as permission to spawn. What does is
//! the claim-first slot lease (`super::lease`, and `reconcile_slot_lease` in
//! the bin's `looping_agent_supervisor.rs`): `running` here is only the wish,
//! a spawn additionally needs a lease coord granted, and an UNREACHABLE coord
//! answers `Unavailable` — never a free slot — so nothing spawns. The failure
//! mode we accept (a coord outage stops new shepherds from being spawned) is
//! strictly safer than the one we refuse (a coord outage, or a half-parsed
//! response, spawns agents nobody asked for). A local-registry actor still
//! races for slot 0 only, so the fallback can never yield more than one
//! shepherd per tenant.
//!
//! The fallback answers "should this runner WANT the agent", and it folds "no
//! rule" and "could not read the rules" together. Two consumers must not: a
//! HELD slot is never released BECAUSE the rule is unread (`lease::stop_step`;
//! a dead tab or a closed lane still releases it), and an unread rule is an [`Exclusion::Unknown`], which takes
//! no new slot for a tab that would have to be spawned.

/// One coord-declared desired-state rule, as served by
/// `GET /coord/agent-desired-state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordDesiredState {
    /// The `coord.sessions.role` wire value this rule governs (`merge_shepherd`).
    pub role: String,
    /// How many sessions of this role the tenant wants running FLEET-WIDE —
    /// NOT per runner. Every runner sees the same N and they race for the N
    /// slot leases, which is what turns "N" into a fleet-wide invariant.
    pub count: u32,
    /// The operator-held arming switch.
    pub armed: bool,
    /// Devices that must not take one of this role's slots (plan
    /// `2026-10-28-merge-shepherd-slot-is-won-by-any-runner-regardless-of-role-or-load`
    /// D4). `None` is UNKNOWN — coord served `null` because the stored list
    /// does not decode — and is never read as "excludes nothing". Judged by
    /// [`device_exclusion`], never by [`resolve`]: zeroing the posture would
    /// release a slot whose tab is still alive.
    pub excluded_device_ids: Option<Vec<uuid::Uuid>>,
}

/// Is THIS device excluded from a role's slots?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exclusion {
    /// Coord's rules were read and do not exclude this device.
    NotExcluded,
    /// Coord's rule names this device.
    Excluded,
    /// The rules, the list, or this device's own id could not be read. It
    /// releases nothing, and it is not permission to take a NEW slot for a tab
    /// this runner would have to spawn.
    Unknown,
}

/// Decode the wire value of `excluded_device_ids`. An ABSENT key is a coord
/// that predates the field, which excludes nothing; `null`, a non-array or any
/// undecodable entry is UNKNOWN for the whole list, because the entry that did
/// not decode may be this device.
pub fn parse_excluded_device_ids(value: Option<&serde_json::Value>) -> Option<Vec<uuid::Uuid>> {
    let Some(value) = value else {
        return Some(Vec::new());
    };
    value
        .as_array()?
        .iter()
        .map(|id| uuid::Uuid::parse_str(id.as_str()?).ok())
        .collect()
}

/// Judge this device against the tenant's rules for `role`. `rules` is `None`
/// when the poll failed. A readable rule set with no rule for the role excludes
/// nothing. A DISARMED rule's list still counts: it says where the role may not
/// run, which stays true when the local registry is what wants it running.
pub fn device_exclusion(
    rules: Option<&[CoordDesiredState]>,
    role: &str,
    device_id: Option<uuid::Uuid>,
) -> Exclusion {
    let Some(rules) = rules else {
        return Exclusion::Unknown;
    };
    let Some(rule) = rule_for_role(rules, role) else {
        return Exclusion::NotExcluded;
    };
    match (rule.excluded_device_ids.as_deref(), device_id) {
        (Some([]), _) => Exclusion::NotExcluded,
        (Some(ids), Some(me)) if ids.contains(&me) => Exclusion::Excluded,
        (Some(_), Some(_)) => Exclusion::NotExcluded,
        (None, _) | (_, None) => Exclusion::Unknown,
    }
}

/// Which input decided the effective posture. Carried purely so the supervisor
/// can log an edge-triggered transition ("now following coord" / "fell back to
/// the local registry") instead of leaving an operator guessing why a shepherd
/// did or didn't come up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesiredSource {
    /// An armed coord rule decided this.
    Coord,
    /// No armed coord rule (absent, disarmed, or coord unreachable) — the
    /// runner-local registry decided.
    LocalRegistry,
    /// This runner INSTANCE may not hold a fleet slot (a supervisor temp
    /// runner, a named or nameless secondary) and was not opted in, so a
    /// fleet-role agent is held off here whatever coord or the registry said.
    /// See [`gate_instance`].
    InstanceIneligible,
}

/// The resolved answer for one agent this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveDesired {
    /// Should this agent be running at all?
    pub running: bool,
    /// How many fleet-wide slots exist for its role. The supervisor races for
    /// a free one; holding none means it does not spawn.
    pub slots: u32,
    pub source: DesiredSource,
}

/// Hard ceiling on slots the runner will ever chase, mirroring coord's
/// `agent_desired_state::MAX_COUNT`.
///
/// Duplicated deliberately rather than shared: coord and the runner ship as
/// separate binaries on independent release trains, so a runner in the field
/// can be older than the coord serving it. The storm cap must hold even when a
/// coord (or a hand-edited rule row, or a future coord that raises its own
/// ceiling) hands this runner a larger number. Clamping locally means the
/// blast radius of any such disagreement is bounded by the code actually doing
/// the spawning.
pub const MAX_SLOTS: u32 = 16;

/// Fold coord's declaration and the local registry into the effective posture.
///
/// * `local_enabled` — `def.enabled` (the operator's local master switch).
/// * `local_running` — `def.desired_state == DesiredState::Running`.
/// * `coord` — the rule for THIS agent's role, or `None` when there is no rule
///   or coord could not be reached.
///
/// An armed coord rule with `count == 0` is a real answer, not a missing one:
/// it means "the tenant wants zero of these right now" and it WINS over a
/// locally-enabled registry. That is what makes coord a usable fleet-wide OFF
/// switch — an operator disabling shepherds centrally must not be silently
/// overridden by a stale local flag on one runner.
pub fn resolve(
    local_enabled: bool,
    local_running: bool,
    coord: Option<&CoordDesiredState>,
) -> EffectiveDesired {
    match coord {
        Some(rule) if rule.armed => {
            let slots = rule.count.min(MAX_SLOTS);
            EffectiveDesired {
                running: slots > 0,
                slots,
                source: DesiredSource::Coord,
            }
        }
        // Disarmed / absent / unreachable → the local registry decides (its
        // seed posture is `enabled = true`; the slot lease, not this flag, is
        // what stops an unreachable coord from spawning). One slot: a runner
        // acting on its own local flag is a single-machine actor by definition.
        _ => EffectiveDesired {
            running: local_enabled && local_running,
            slots: 1,
            source: DesiredSource::LocalRegistry,
        },
    }
}

/// The env var that opts a NON-primary runner instance into racing for fleet
/// looping-agent slots. Exactly `1` opts in; anything else (absent, `0`,
/// `true`) does not. It exists so a supervisor temp runner can still be used
/// to live-test the Merge Shepherd itself (pass it via `spawn-test`'s
/// `extra_env`).
pub const ALLOW_SECONDARY_ENV: &str = "QONTINUI_LOOPING_AGENT_ALLOW_SECONDARY";

/// May this runner instance hold a FLEET looping-agent slot?
///
/// * `is_primary` — the canonical instance (the bin's
///   `instance::owns_shared_root_state()`, which fails closed: a nameless
///   secondary on a non-default port reads as NOT primary).
/// * `opt_in` — the raw value of [`ALLOW_SECONDARY_ENV`], if set.
///
/// Plan `2026-12-05-a-temp-runner-wins-the-fleet-merge-shepherd-slot`: a
/// supervisor `spawn-test` temp runner shares the primary's device id and
/// tenant, so nothing fleet-side can tell it apart; it won the tenant's Merge
/// Shepherd slot and drove real PRs from a process whose lifetime is a test.
pub fn instance_may_hold_fleet_slots(is_primary: bool, opt_in: Option<&str>) -> bool {
    is_primary || opt_in == Some("1")
}

/// Gate the resolved posture on whether this INSTANCE may hold fleet slots.
///
/// A fleet-role agent (`has_fleet_role`) on an instance that may not hold
/// fleet slots resolves NOT running, with [`DesiredSource::InstanceIneligible`]
/// so the edge-triggered posture log names why; `slots` is kept for the log.
/// Every other case passes `effective` through unchanged — an agent with no
/// fleet role holds no slot and is supervised from the local registry alone.
///
/// Zeroing the posture is safe HERE, unlike for the authz refusal or a coord
/// exclusion (which change during a process's life and would release a slot
/// whose tab is alive — the #1025 hazard): process env and instance identity
/// are fixed at spawn, so a gated process never holds a slot to release.
pub fn gate_instance(
    effective: EffectiveDesired,
    has_fleet_role: bool,
    instance_may_hold_fleet_slots: bool,
) -> EffectiveDesired {
    if has_fleet_role && !instance_may_hold_fleet_slots {
        EffectiveDesired {
            running: false,
            slots: effective.slots,
            source: DesiredSource::InstanceIneligible,
        }
    } else {
        effective
    }
}

/// Pick this agent's rule out of the tenant's rule set by role.
pub fn rule_for_role<'a>(
    rules: &'a [CoordDesiredState],
    role: &str,
) -> Option<&'a CoordDesiredState> {
    rules.iter().find(|r| r.role == role)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coord(role: &str, count: u32, armed: bool) -> CoordDesiredState {
        CoordDesiredState {
            role: role.to_string(),
            count,
            armed,
            excluded_device_ids: Some(Vec::new()),
        }
    }

    #[test]
    fn device_exclusion_covers_every_arm() {
        let me = uuid::Uuid::from_u128(1);
        let other = uuid::Uuid::from_u128(2);
        let with = |ids: Option<Vec<uuid::Uuid>>, armed| {
            vec![CoordDesiredState {
                excluded_device_ids: ids,
                ..coord("merge_shepherd", 1, armed)
            }]
        };
        let judge =
            |rules: &[CoordDesiredState], dev| device_exclusion(Some(rules), "merge_shepherd", dev);
        for armed in [true, false] {
            assert_eq!(
                judge(&with(Some(vec![other, me]), armed), Some(me)),
                Exclusion::Excluded
            );
        }
        assert_eq!(
            judge(&with(Some(vec![other]), true), Some(me)),
            Exclusion::NotExcluded
        );
        assert_eq!(
            judge(&with(Some(vec![]), true), None),
            Exclusion::NotExcluded
        );
        // UNKNOWN: an undecodable list, no device id to compare, unread rules.
        assert_eq!(judge(&with(None, true), Some(me)), Exclusion::Unknown);
        assert_eq!(
            judge(&with(Some(vec![other]), true), None),
            Exclusion::Unknown
        );
        assert_eq!(
            device_exclusion(None, "merge_shepherd", Some(me)),
            Exclusion::Unknown
        );
        // Rules were read and none governs this role, whoever they exclude.
        assert_eq!(
            device_exclusion(Some(&with(Some(vec![me]), true)), "overlord", Some(me)),
            Exclusion::NotExcluded
        );
    }

    #[test]
    fn an_undecodable_exclusion_list_is_unknown_and_an_absent_one_excludes_nothing() {
        let me = uuid::Uuid::from_u128(1);
        let parse = |v: serde_json::Value| parse_excluded_device_ids(Some(&v));
        assert_eq!(parse_excluded_device_ids(None), Some(vec![]));
        assert_eq!(parse(serde_json::json!([])), Some(vec![]));
        assert_eq!(parse(serde_json::json!([me.to_string()])), Some(vec![me]));
        for bad in [
            serde_json::json!(null),
            serde_json::json!("x"),
            serde_json::json!([me.to_string(), "not-a-uuid"]),
            serde_json::json!([me.to_string(), 7]),
        ] {
            assert_eq!(parse(bad.clone()), None, "{bad}");
        }
    }

    /// An exclusion must never reach the posture: `running = false` is the
    /// clean-stop release, and the excluded holder's tab is alive.
    #[test]
    fn an_exclusion_never_zeroes_the_posture() {
        let rule = CoordDesiredState {
            excluded_device_ids: Some(vec![uuid::Uuid::from_u128(1)]),
            ..coord("merge_shepherd", 1, true)
        };
        assert!(resolve(false, false, Some(&rule)).running);
    }

    #[test]
    fn an_armed_coord_rule_decides_and_carries_its_slot_count() {
        let r = resolve(false, false, Some(&coord("merge_shepherd", 3, true)));
        assert_eq!(
            r,
            EffectiveDesired {
                running: true,
                slots: 3,
                source: DesiredSource::Coord,
            },
            "an armed coord rule must run the agent even though the local registry is disabled"
        );
    }

    #[test]
    fn coord_unreachable_falls_back_to_the_local_registry() {
        // Coord is unreachable (None) and the operator has locally disabled the
        // agent → nothing runs. (With a locally-enabled agent the resolver says
        // run; the slot lease is what then refuses to spawn while coord is
        // unreachable.)
        let r = resolve(false, false, None);
        assert!(
            !r.running,
            "a locally-disabled agent must not run while coord is unreachable"
        );
        assert_eq!(r.source, DesiredSource::LocalRegistry);

        // ...and a locally-enabled agent still runs while coord is unreachable,
        // so a coord outage cannot strand an operator who armed it locally.
        let r = resolve(true, true, None);
        assert!(r.running);
        assert_eq!(r.slots, 1, "a local-registry actor holds a single slot");
        assert_eq!(r.source, DesiredSource::LocalRegistry);
    }

    #[test]
    fn a_disarmed_coord_rule_falls_back_to_the_local_registry() {
        let r = resolve(false, false, Some(&coord("merge_shepherd", 5, false)));
        assert!(!r.running, "disarmed + locally disabled = nothing runs");
        assert_eq!(r.source, DesiredSource::LocalRegistry);

        // Disarmed does NOT mean "force off" — it means "coord abstains", so a
        // locally-enabled agent keeps running.
        let r = resolve(true, true, Some(&coord("merge_shepherd", 5, false)));
        assert!(r.running);
        assert_eq!(r.slots, 1);
        assert_eq!(r.source, DesiredSource::LocalRegistry);
    }

    #[test]
    fn an_armed_zero_count_is_a_fleet_wide_off_switch_that_beats_a_local_flag() {
        // The lever an operator pulls to stop the fleet. A stale local
        // `enabled=true` on one runner must not resurrect a shepherd the tenant
        // centrally turned off.
        let r = resolve(true, true, Some(&coord("merge_shepherd", 0, true)));
        assert!(
            !r.running,
            "an armed count=0 must override a locally-enabled registry"
        );
        assert_eq!(r.slots, 0);
        assert_eq!(r.source, DesiredSource::Coord);
    }

    #[test]
    fn a_local_stop_is_honored_when_coord_abstains() {
        // desired_state=Stopped locally, coord silent → stopped.
        assert!(!resolve(true, false, None).running);
    }

    #[test]
    fn slots_are_clamped_to_the_storm_ceiling() {
        // Defense in depth against an older runner meeting a newer coord (or a
        // hand-edited rule): the runner that does the spawning caps itself.
        let r = resolve(false, false, Some(&coord("merge_shepherd", 9000, true)));
        assert_eq!(r.slots, MAX_SLOTS);
        assert!(r.running);
    }

    #[test]
    fn rule_lookup_is_by_role() {
        let rules = vec![
            coord("merge_fixer", 1, true),
            coord("merge_shepherd", 2, true),
        ];
        assert_eq!(rule_for_role(&rules, "merge_shepherd").unwrap().count, 2);
        assert_eq!(rule_for_role(&rules, "merge_fixer").unwrap().count, 1);
        assert!(
            rule_for_role(&rules, "gardener").is_none(),
            "an unknown role must resolve to no rule (→ local fallback), not a wrong rule"
        );
    }

    #[test]
    fn only_a_primary_or_an_exact_one_may_hold_fleet_slots() {
        assert!(instance_may_hold_fleet_slots(true, None));
        assert!(instance_may_hold_fleet_slots(true, Some("0")));
        assert!(instance_may_hold_fleet_slots(false, Some("1")));
        for v in [None, Some("0"), Some("true"), Some(""), Some(" 1")] {
            assert!(
                !instance_may_hold_fleet_slots(false, v),
                "a non-primary must not hold fleet slots with opt-in {v:?}"
            );
        }
    }

    #[test]
    fn an_armed_coord_rule_on_a_non_primary_is_held_off() {
        let coord_posture = resolve(true, true, Some(&coord("merge_shepherd", 2, true)));
        let r = gate_instance(
            coord_posture,
            true,
            instance_may_hold_fleet_slots(false, None),
        );
        assert_eq!(
            r,
            EffectiveDesired {
                running: false,
                slots: 2,
                source: DesiredSource::InstanceIneligible,
            },
            "a temp runner must not race for the fleet slot even when coord arms the role"
        );
    }

    #[test]
    fn opting_in_leaves_the_coord_posture_unchanged_on_a_non_primary() {
        let coord_posture = resolve(false, false, Some(&coord("merge_shepherd", 1, true)));
        let r = gate_instance(
            coord_posture,
            true,
            instance_may_hold_fleet_slots(false, Some("1")),
        );
        assert_eq!(r, coord_posture);
        for v in [Some("0"), Some("true"), None] {
            let r = gate_instance(coord_posture, true, instance_may_hold_fleet_slots(false, v));
            assert!(!r.running, "opt-in {v:?} must not opt in");
            assert_eq!(r.source, DesiredSource::InstanceIneligible);
        }
    }

    #[test]
    fn the_primary_is_never_gated() {
        let coord_posture = resolve(false, false, Some(&coord("merge_shepherd", 1, true)));
        assert_eq!(
            gate_instance(
                coord_posture,
                true,
                instance_may_hold_fleet_slots(true, None)
            ),
            coord_posture
        );
        let local = resolve(true, true, None);
        assert_eq!(
            gate_instance(local, true, instance_may_hold_fleet_slots(true, None)),
            local
        );
    }

    #[test]
    fn a_role_less_agent_on_a_non_primary_is_not_gated() {
        let local = resolve(true, true, None);
        assert_eq!(gate_instance(local, false, false), local);
    }

    #[test]
    fn a_local_registry_posture_on_a_non_primary_is_gated_too() {
        // Coord silent or unreachable: the seeded-enabled local registry would
        // otherwise race this instance for slot 0.
        let r = gate_instance(resolve(true, true, None), true, false);
        assert!(!r.running);
        assert_eq!(r.slots, 1);
        assert_eq!(r.source, DesiredSource::InstanceIneligible);
    }

    #[test]
    fn another_roles_rule_never_leaks_into_this_agents_posture() {
        // A tenant running an armed fixer must not thereby spawn shepherds.
        let rules = vec![coord("merge_fixer", 4, true)];
        let mine = rule_for_role(&rules, "merge_shepherd");
        let r = resolve(false, false, mine);
        assert!(!r.running);
        assert_eq!(r.source, DesiredSource::LocalRegistry);
    }
}
