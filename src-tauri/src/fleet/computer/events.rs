//! Computer events (plan §3.3, Phase 2.4): `oom_kill`, `service_failed`,
//! `service_recovered`, `reboot`, `telemetry_gap` — derived by comparing this
//! tick's observation with the last one.
//!
//! ## Why the observer state is on disk
//!
//! Every event here is a CHANGE, and the runner process does not outlive the
//! things it has to notice: a reboot kills it, and an OOM-killed box is
//! exactly when a runner restart is likely. An in-memory "previous" would
//! reset to "first observation, no events" at the worst possible moment. So
//! the previous observation (boot id, the `oom_kill` counter, each unit's
//! state) and the unsent events live in `<runner_dir>/computer-observer.json`.
//!
//! ## Stable, content-derived event ids
//!
//! `client_event_id` is derived from what the event IS (kind, unit, boot, the
//! counter value or the unit's own `StateChangeTimestamp`) — never from when
//! this process happened to notice it — so a re-derivation after a crash that
//! lost the state write produces the SAME id and coord's
//! `UNIQUE (computer_id, client_event_id)` dedupes it.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::services::WatchedUnit;
use super::services_bound::OverBound;
use super::slice_oom;

/// Upper bound on unsent events per computer. Beyond it the OLDEST are
/// dropped and a `telemetry_gap` marker says how many — a silent drop would
/// read as "nothing happened".
pub(crate) const MAX_PENDING_PER_COMPUTER: usize = 200;

/// One `computer_events` row on the wire (contract §3 `events[]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct ComputerEvent {
    pub(crate) client_event_id: String,
    pub(crate) kind: String,
    pub(crate) observed_at: String,
    pub(crate) detail: serde_json::Value,
}

/// The last observation of one unit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub(crate) struct UnitObs {
    pub(crate) active_state: Option<String>,
    pub(crate) result: Option<String>,
    pub(crate) state_changed_at: Option<String>,
    pub(crate) n_restarts: Option<u32>,
    pub(crate) cgroup_oom_kill: Option<u64>,
    /// A `service_failed` was emitted (or the unit was first seen failed) and
    /// no `service_recovered` has closed it yet.
    #[serde(default)]
    pub(crate) failed_open: bool,
    /// The unit's last NON-EMPTY `ControlGroup=`. A unit that died on the
    /// `unit_result` arm reports an empty one (its cgroup is gone), so this
    /// is what places its kill inside a watched slice (`slice_oom`). Absent
    /// in a state file written before it existed.
    #[serde(default)]
    pub(crate) control_group: Option<String>,
    /// Up to when this unit's OOM kills are already counted by its own event:
    /// the slice read's time (taken after the unit scan) on the last tick
    /// that event was derived. A kernel record in the unit's cgroup stamped at
    /// or before it is that kill, even when vmstat counts it a tick later.
    #[serde(default)]
    pub(crate) oom_counted_until: Option<DateTime<Utc>>,
}

/// The last observation of one computer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub(crate) struct ComputerObs {
    pub(crate) boot_id: Option<String>,
    pub(crate) oom_kill_total: Option<u64>,
    pub(crate) units: BTreeMap<String, UnitObs>,
    /// Last reported boot time — the reboot signal where the platform has no
    /// boot id (Windows).
    #[serde(default)]
    pub(crate) booted_at: Option<String>,
    /// When this computer was last observed, for pruning vanished guests.
    #[serde(default)]
    pub(crate) last_seen_at: Option<String>,
    /// `host` | `wsl_guest` | … — set by the reporter.
    #[serde(default)]
    pub(crate) kind: Option<String>,
    /// Per watched slice: its `memory.events` `oom_kill` baseline and its
    /// tracked children (`slice_oom`). Absent in a state file written before
    /// it existed, which loads as "no baseline yet".
    #[serde(default)]
    pub(crate) slices: BTreeMap<String, slice_oom::SliceObs>,
    /// When `oom_kill_total` was read (just before, so never too late).
    /// `last_seen_at` is not that time: it advances on a tick whose
    /// `/proc/vmstat` read failed, while the total is carried. Read it through
    /// [`vmstat_baseline_at`].
    #[serde(default)]
    pub(crate) oom_total_read_at: Option<DateTime<Utc>>,
    /// The kernel records that already named a kill outside every watched
    /// slice and that the next tick's window can still return.
    #[serde(default)]
    pub(crate) residual_records: Vec<slice_oom::ResidualRecord>,
}

/// How far two `booted_at` readings may disagree and still be the same boot.
/// Windows derives boot time from uptime, which jitters by a second or so.
///
/// **Reboot-id precision (Windows).** The id is the boot time rounded to this
/// window. sysinfo derives it from uptime, which jitters by about a second, so
/// a boot whose true time sits within that jitter of a bucket edge can be
/// read into two buckets: roughly 1 boot in 120 yields two `reboot` events
/// with different ids. Conversely two restarts less than this window apart
/// read as ONE boot and the second is not reported. A stable source
/// (`Win32_OperatingSystem.LastBootUpTime`) needs a WMI query — a COM call or
/// a PowerShell fork per tick — which is not cheap on this path, so the
/// rounding is the documented trade-off.
///
/// **Blind spot — Windows Fast Startup.** With Fast Startup on (the Windows
/// default), "Shut down" hibernates the kernel instead of ending it, so a
/// shutdown + power-on keeps the old boot time and is NOT seen as a reboot.
/// Only a Restart (or a shutdown with Fast Startup off) moves `booted_at`.
pub(crate) const BOOTED_AT_TOLERANCE_SECS: i64 = 120;

/// A computer not observed for this long is forgotten (a deleted or renamed
/// WSL distro would otherwise keep its state and queue forever).
pub(crate) const PRUNE_AFTER_SECS: i64 = 7 * 24 * 3600;

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Everything persisted between ticks and across runner restarts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub(crate) struct ObserverState {
    #[serde(default)]
    pub(crate) computers: BTreeMap<String, ComputerObs>,
    /// Unsent events per `identity_hash`.
    #[serde(default)]
    pub(crate) pending: BTreeMap<String, Vec<ComputerEvent>>,
    /// When the gated loop last ticked (RFC3339), for `telemetry_gap`.
    #[serde(default)]
    pub(crate) last_tick_at: Option<String>,
    #[serde(default)]
    pub(crate) last_tick_boot_id: Option<String>,
    /// Per `identity_hash`: its over-bound state (`services_bound`),
    /// persisted beside the events its transitions queue. Absent in a state
    /// file written before it existed, which loads as "nothing over".
    #[serde(default)]
    pub(crate) over_bound: BTreeMap<String, OverBound>,
}

/// This tick's observation of one computer, as the deriver needs it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ObsInput<'a> {
    pub(crate) boot_id: Option<&'a str>,
    pub(crate) booted_at: Option<&'a str>,
    pub(crate) oom_kill_total: Option<u64>,
    /// `None` = no service information this tick (keep the previous units).
    pub(crate) services: Option<&'a [WatchedUnit]>,
    /// The kinds this scan saw COMPLETELY (amendment A2): a remembered unit
    /// of such a kind that is absent now is gone; other kinds keep theirs.
    pub(crate) complete_kinds: &'a [&'static str],
    /// Keep the previous `oom_kill_total` when this tick has none. `false`
    /// for a WSL guest: the VM-wide counter is owned by one guest per VM, and
    /// a guest that loses ownership must CLEAR its baseline — carrying it would
    /// produce a bogus delta if it regains ownership later.
    pub(crate) carry_oom_baseline: bool,
    /// This tick's watched-slice read (`slice_oom`). `None` = this lane never
    /// reads slices (a non-Linux host, a WSL guest): every `oom_kill` event
    /// says `slices: "not_supported"` and the slice baselines are kept.
    pub(crate) slices: Option<&'a slice_oom::SliceOomRead>,
    /// Layer C's user-journal read (`journal_oom`), taken before the derive
    /// when `slice_oom::journal_window` asked for one.
    pub(crate) journal: Option<&'a super::journal_oom::JournalRead>,
    /// Phase 3's kernel-log read (`journal_oom`), taken with the journal read.
    pub(crate) kernel: Option<&'a super::journal_oom::KernelRead>,
}

pub(crate) fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// `<kind>:<32 hex>` — a SHA-256 over the kind and the identifying parts.
pub(crate) fn event_id(kind: &str, parts: &[&str]) -> String {
    let mut h = Sha256::new();
    h.update(kind.as_bytes());
    for p in parts {
        h.update([0x1f]);
        h.update(p.as_bytes());
    }
    let digest = h.finalize();
    format!("{kind}:{}", hex::encode(&digest[..16]))
}

fn is_up(state: Option<&str>) -> bool {
    matches!(
        state,
        Some("active" | "reloading" | "activating" | "deactivating")
    )
}

fn is_down(state: Option<&str>) -> bool {
    matches!(state, Some("failed" | "inactive"))
}

/// Whether this observation is a new boot relative to `prev`:
/// `(by_boot_id, by_booted_at)`. By boot id where both readings have one;
/// otherwise (Windows) by a `booted_at` that moved by more than the uptime
/// jitter. PURE — `derive` and the pre-derive journal window
/// (`slice_oom::journal_window`) both decide it here.
pub(crate) fn reboot_detected(prev: &ComputerObs, input: &ObsInput<'_>) -> (bool, bool) {
    let by_boot_id = matches!(
        (prev.boot_id.as_deref(), input.boot_id),
        (Some(a), Some(b)) if a != b
    );
    let by_booted_at = (prev.boot_id.is_none() || input.boot_id.is_none())
        && match (
            prev.booted_at.as_deref().and_then(parse_ts),
            input.booted_at.and_then(parse_ts),
        ) {
            (Some(a), Some(b)) => (b - a).num_seconds().abs() > BOOTED_AT_TOLERANCE_SECS,
            _ => false,
        };
    (by_boot_id, by_booted_at)
}

/// The `/proc/vmstat` `oom_kill` window `(baseline, current)` this tick can
/// compute a delta over, or `None` (the first observation ever, or no
/// reading on either side). After a reboot the counter restarted at 0, so
/// the baseline is 0: kills between boot and this first tick (an early-boot
/// OOM loop) are reported rather than silently absorbed. PURE.
pub(crate) fn vmstat_window(
    prev: Option<&ComputerObs>,
    rebooted: bool,
    input: &ObsInput<'_>,
) -> Option<(u64, u64)> {
    let prev = prev?;
    let baseline = if rebooted {
        Some(0)
    } else {
        prev.oom_kill_total
    };
    baseline.zip(input.oom_kill_total)
}

/// When the vmstat baseline of [`vmstat_window`] was read: where the kernel
/// log can first hold a kill the delta counts. A state file written before
/// `oom_total_read_at` existed falls back to `last_seen_at`. PURE.
pub(crate) fn vmstat_baseline_at(prev: &ComputerObs) -> Option<DateTime<Utc>> {
    prev.oom_total_read_at
        .or_else(|| prev.last_seen_at.as_deref().and_then(parse_ts))
}

/// A watched unit's OOM kill on this transition: `(count, attribution)`. A
/// cgroup `memory.events` delta while the cgroup lives, else the unit's own
/// `Result=oom-kill` on this transition (with `OOMPolicy=stop` the cgroup is
/// gone by the next tick — exactly the 2026-09-30 shape). PURE.
pub(crate) fn unit_oom_victim(
    p: &UnitObs,
    w: &WatchedUnit,
    rebooted: bool,
) -> Option<(u64, &'static str)> {
    let r = &w.row;
    let cg_delta = match (p.cgroup_oom_kill, w.cgroup_oom_kill) {
        (Some(a), Some(b)) if b > a && !rebooted => Some(b - a),
        _ => None,
    };
    if let Some(n) = cg_delta {
        Some((n, "cgroup_memory_events"))
    } else if r.result.as_deref() == Some("oom-kill")
        && is_down(r.active_state.as_deref())
        && (p.result.as_deref() != Some("oom-kill") || p.state_changed_at != r.state_changed_at)
    {
        Some((1, "unit_result"))
    } else {
        None
    }
}

/// The watched units' OOM kills this tick, as `slice_oom` subtracts them from
/// the slice that contains them — the same decision [`derive`] makes, for
/// the pre-derive journal window. A unit is placed by this tick's
/// `ControlGroup=`, else the last non-empty one persisted for it. PURE.
pub(crate) fn unit_kills(
    prev: &ComputerObs,
    input: &ObsInput<'_>,
    rebooted: bool,
) -> Vec<slice_oom::UnitKill> {
    let Some(current) = input.services else {
        return Vec::new();
    };
    current
        .iter()
        .filter_map(|w| {
            let p = prev.units.get(&w.row.unit)?;
            let (count, _) = unit_oom_victim(p, w, rebooted)?;
            Some(slice_oom::UnitKill {
                unit: w.row.unit.clone(),
                count,
                control_group: w.control_group.clone().or_else(|| p.control_group.clone()),
            })
        })
        .collect()
}

/// Derive this tick's events and the next observation.
pub(crate) fn derive(
    prev: Option<&ComputerObs>,
    input: &ObsInput<'_>,
    now: DateTime<Utc>,
) -> (Vec<ComputerEvent>, ComputerObs) {
    let now_s = rfc3339(now);
    let empty = ComputerObs::default();
    let first_ever = prev.is_none();
    let prev_opt = prev;
    let prev = prev.unwrap_or(&empty);
    let boot = input.boot_id.unwrap_or("");
    let mut events = Vec::new();

    // ---- reboot ---------------------------------------------------------
    let (by_boot_id, by_booted_at) = reboot_detected(prev, input);
    let rebooted = by_boot_id || by_booted_at;
    if rebooted {
        let id = if by_boot_id {
            event_id("reboot", &[boot])
        } else {
            // Rounded to the tolerance window: Windows derives boot time from
            // uptime, so two runner processes can read the same boot a second
            // apart — the id must not differ for that.
            let bucket = input
                .booted_at
                .and_then(parse_ts)
                .map(|t| {
                    t.timestamp().div_euclid(BOOTED_AT_TOLERANCE_SECS) * BOOTED_AT_TOLERANCE_SECS
                })
                .map(|b| b.to_string())
                .unwrap_or_default();
            event_id("reboot", &["booted_at", &bucket])
        };
        events.push(ComputerEvent {
            client_event_id: id,
            kind: "reboot".into(),
            observed_at: input.booted_at.map(str::to_string).unwrap_or(now_s.clone()),
            detail: json!({
                "previous_boot_id": prev.boot_id,
                "boot_id": input.boot_id,
                "booted_at": input.booted_at,
            }),
        });
    }

    // ---- per-unit: OOM attribution and state transitions -----------------
    let mut units = prev.units.clone();
    let mut attributed: u64 = 0;
    // Each watched unit's kill: the event's index, for the slice placement
    // below, and what the slices subtract from their own deltas.
    let mut unit_events: Vec<usize> = Vec::new();
    let mut unit_kills: Vec<slice_oom::UnitKill> = Vec::new();
    if let Some(current) = input.services {
        units.retain(|name, _| {
            current.iter().any(|w| &w.row.unit == name)
                || !input
                    .complete_kinds
                    .contains(&super::services::classify_unit(name))
        });
        for w in current {
            let r = &w.row;
            let cur_state = r.active_state.as_deref();
            let Some(p) = prev.units.get(&r.unit) else {
                // First sight of this unit: its current state is a baseline,
                // not a transition. A unit first seen `failed` is marked open
                // so its eventual recovery is reported.
                units.insert(
                    r.unit.clone(),
                    UnitObs {
                        active_state: r.active_state.clone(),
                        result: r.result.clone(),
                        state_changed_at: r.state_changed_at.clone(),
                        n_restarts: r.n_restarts,
                        cgroup_oom_kill: w.cgroup_oom_kill,
                        failed_open: cur_state == Some("failed"),
                        control_group: w.control_group.clone(),
                        oom_counted_until: None,
                    },
                );
                continue;
            };
            let prev_state = p.active_state.as_deref();
            let transition_at = r.state_changed_at.clone().unwrap_or(now_s.clone());
            let changed =
                p.state_changed_at != r.state_changed_at || p.active_state != r.active_state;
            let control_group = w.control_group.clone().or_else(|| p.control_group.clone());
            let mut oom_counted_until = p.oom_counted_until;

            if let Some((count, how)) = unit_oom_victim(p, w, rebooted) {
                oom_counted_until = input.slices.map(|s| s.read_at).or(oom_counted_until);
                let (at, key) = if how == "unit_result" {
                    (transition_at.clone(), transition_at.clone())
                } else {
                    (now_s.clone(), w.cgroup_oom_kill.unwrap_or(0).to_string())
                };
                attributed = attributed.saturating_add(count);
                unit_events.push(events.len());
                unit_kills.push(slice_oom::UnitKill {
                    unit: r.unit.clone(),
                    count,
                    control_group: control_group.clone(),
                });
                events.push(ComputerEvent {
                    client_event_id: event_id("oom_kill", &[boot, &r.unit, how, &key]),
                    kind: "oom_kill".into(),
                    observed_at: at,
                    detail: json!({
                        "victim_unit": r.unit,
                        "unit_kind": r.kind,
                        "count": count,
                        "attribution": how,
                        "oom_kill_total": input.oom_kill_total,
                        "oom_policy": r.oom_policy,
                        "memory_peak": r.memory_peak,
                        "runner_name": r.runner_name,
                    }),
                });
            }

            let mut failed_open = p.failed_open;
            let base_detail = |kind: &str| {
                json!({
                    "unit": r.unit,
                    "unit_kind": r.kind,
                    "from": prev_state,
                    "to": cur_state,
                    "sub_state": r.sub_state,
                    "result": r.result,
                    "restart_policy": r.restart_policy,
                    "oom_policy": r.oom_policy,
                    "n_restarts": r.n_restarts,
                    "runner_name": r.runner_name,
                    "event": kind,
                })
            };
            if is_down(cur_state)
                && !failed_open
                && changed
                && (cur_state == Some("failed") || is_up(prev_state))
            {
                events.push(ComputerEvent {
                    client_event_id: event_id("service_failed", &[boot, &r.unit, &transition_at]),
                    kind: "service_failed".into(),
                    observed_at: transition_at.clone(),
                    detail: base_detail("service_failed"),
                });
                failed_open = true;
            } else if cur_state == Some("active") && failed_open {
                events.push(ComputerEvent {
                    client_event_id: event_id(
                        "service_recovered",
                        &[boot, &r.unit, &transition_at],
                    ),
                    kind: "service_recovered".into(),
                    observed_at: transition_at.clone(),
                    detail: base_detail("service_recovered"),
                });
                failed_open = false;
            } else if cur_state == Some("active")
                && prev_state == Some("active")
                && matches!((p.n_restarts, r.n_restarts), (Some(a), Some(b)) if b > a)
            {
                // Died and was auto-restarted between two ticks: `NRestarts`
                // counts only automatic restarts, so this is a crash the
                // state words alone never show.
                let n = r.n_restarts.unwrap_or(0).to_string();
                let mut d = base_detail("service_failed");
                d["auto_restarted"] = json!(true);
                events.push(ComputerEvent {
                    client_event_id: event_id("service_failed", &[boot, &r.unit, "n_restarts", &n]),
                    kind: "service_failed".into(),
                    observed_at: transition_at.clone(),
                    detail: d,
                });
                let mut d = base_detail("service_recovered");
                d["auto_restarted"] = json!(true);
                events.push(ComputerEvent {
                    client_event_id: event_id(
                        "service_recovered",
                        &[boot, &r.unit, "n_restarts", &n],
                    ),
                    kind: "service_recovered".into(),
                    observed_at: transition_at.clone(),
                    detail: d,
                });
            }

            units.insert(
                r.unit.clone(),
                UnitObs {
                    active_state: r.active_state.clone(),
                    result: r.result.clone(),
                    state_changed_at: r.state_changed_at.clone(),
                    n_restarts: r.n_restarts,
                    cgroup_oom_kill: w.cgroup_oom_kill,
                    failed_open,
                    control_group,
                    oom_counted_until,
                },
            );
        }
    }

    // ---- kills inside the watched slices (`slice_oom`) --------------------
    // Consumed only on a tick whose vmstat delta is computable, so a kill is
    // never counted by a slice now and again by the residual next tick; the
    // slice events together never exceed what vmstat says is left after the
    // watched units.
    let v_window = vmstat_window(prev_opt, rebooted, input);
    let watched: Vec<&str> = input
        .services
        .unwrap_or(&[])
        .iter()
        .map(|w| w.row.unit.as_str())
        .collect();
    let sliced = slice_oom::attribute(&slice_oom::SliceInput {
        prev: &prev.slices,
        read: input.slices,
        journal: input.journal,
        kernel: input.kernel,
        unit_kills: &unit_kills,
        watched: &watched,
        rebooted,
        budget: v_window.map(|(a, b)| b.saturating_sub(a).saturating_sub(attributed)),
        boot,
        now_s: &now_s,
        oom_kill_total: input.oom_kill_total,
    });
    for (i, kill) in unit_events.iter().zip(&unit_kills) {
        let d = &mut events[*i].detail;
        d["victim_slice"] = json!(sliced.slice_of(kill.control_group.as_deref()));
        d["slices"] = json!(sliced.status);
        // `null` = no ControlGroup was ever known for the unit.
        d["victim_cgroup"] = json!(kill.control_group);
    }
    attributed = attributed.saturating_add(sliced.attributed);
    events.extend(sliced.events);

    // ---- machine-wide OOM kills nothing above accounts for ---------------
    // Named from the kernel's own record where it has one, else counted
    // without a victim.
    let mut residual_records = if rebooted {
        Vec::new()
    } else {
        prev.residual_records.clone()
    };
    if let Some((a, b)) = v_window {
        let residual = b.saturating_sub(a).saturating_sub(attributed);
        let placed = slice_oom::place_residual(&slice_oom::ResidualInput {
            kernel: input.kernel,
            read: input.slices,
            since: vmstat_baseline_at(prev),
            boot,
            // Last tick's units too: a counted unit may be gone by now.
            units: prev.units.values().chain(units.values()).collect(),
            used: &residual_records,
            need: residual,
        });
        events.extend(slice_oom::residual_events(
            &placed,
            boot,
            &now_s,
            sliced.status,
            (a, b),
        ));
        let unnamed = residual.saturating_sub(placed.len() as u64);
        if unnamed > 0 {
            let how = if rebooted {
                "vmstat_since_boot"
            } else {
                "vmstat_delta"
            };
            let mut detail = json!({
                "victim_unit": null,
                "victim_slice": null,
                "slices": sliced.status,
                "count": unnamed,
                "attribution": how,
                "oom_kill_total": b,
                "previous_oom_kill_total": a,
            });
            // Absent = the kernel log was not asked. `read` = it held no
            // unclaimed record for these kills, not that the kernel logged
            // nothing (reports are rate-limited, and a group kill writes one
            // line for several kills).
            if let Some(k) = input.kernel {
                detail["kernel_log"] = json!(match k {
                    super::journal_oom::KernelRead::Read(_) => "read",
                    super::journal_oom::KernelRead::Unreadable => "unreadable",
                });
            }
            events.push(ComputerEvent {
                client_event_id: event_id("oom_kill", &[boot, "", &b.to_string()]),
                kind: "oom_kill".into(),
                observed_at: now_s.clone(),
                detail,
            });
        }
        residual_records.extend(placed.iter().map(slice_oom::ResidualRecord::from));
        // The next window starts at this tick's `now`: an older record cannot
        // come back.
        residual_records.retain(|r| r.realtime_usec >= slice_oom::micros(now));
    }

    // The total and the time it was read move together.
    let (oom_kill_total, oom_total_read_at) = match input.oom_kill_total {
        Some(v) => (Some(v), Some(now)),
        None if rebooted || !input.carry_oom_baseline => (None, None),
        None => (
            prev.oom_kill_total,
            prev.oom_kill_total.and(vmstat_baseline_at(prev)),
        ),
    };
    let next = ComputerObs {
        boot_id: input.boot_id.map(str::to_string).or(prev.boot_id.clone()),
        oom_kill_total,
        units,
        booted_at: input
            .booted_at
            .map(str::to_string)
            .or(prev.booted_at.clone()),
        last_seen_at: Some(now_s),
        kind: prev.kind.clone(),
        slices: sliced.next,
        oom_total_read_at,
        residual_records,
    };
    (events, next)
}

/// Forget computers (and their queues) not observed for
/// [`PRUNE_AFTER_SECS`], except `keep` (the host). Returns how many went.
pub(crate) fn prune(state: &mut ObserverState, keep: &str, now: DateTime<Utc>) -> usize {
    let stale: Vec<String> = state
        .computers
        .iter()
        .filter(|(id, c)| {
            id.as_str() != keep
                && c.last_seen_at
                    .as_deref()
                    .and_then(parse_ts)
                    .is_some_and(|t| (now - t).num_seconds() > PRUNE_AFTER_SECS)
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in &stale {
        state.computers.remove(id);
        state.pending.remove(id);
    }
    stale.len()
}

/// A `telemetry_gap` when the gated loop's previous tick is more than 3× the
/// configured cadence ago — the sampler itself starved (a fleet host on
/// 2026-09-30: a 33-minute hole spanning the OOM kill), or the runner was not
/// running at all. `None` on the first tick ever and on a normal cadence.
pub(crate) fn telemetry_gap(
    last_tick_at: Option<&str>,
    last_tick_boot_id: Option<&str>,
    now: DateTime<Utc>,
    expected_secs: u64,
    boot_id: Option<&str>,
    load_1m_at_resume: Option<f64>,
) -> Option<ComputerEvent> {
    let last_s = last_tick_at?;
    let last = DateTime::parse_from_rfc3339(last_s)
        .ok()?
        .with_timezone(&Utc);
    let gap_secs = (now - last).num_seconds();
    let threshold = expected_secs.saturating_mul(3);
    if gap_secs <= i64::try_from(threshold).unwrap_or(i64::MAX) {
        return None;
    }
    let across_reboot = matches!((last_tick_boot_id, boot_id), (Some(a), Some(b)) if a != b);
    Some(ComputerEvent {
        client_event_id: event_id("telemetry_gap", &[boot_id.unwrap_or(""), last_s]),
        kind: "telemetry_gap".into(),
        observed_at: rfc3339(now),
        detail: json!({
            "gap_secs": gap_secs,
            "expected_secs": expected_secs,
            "threshold_secs": threshold,
            "last_tick_at": last_s,
            "resumed_at": rfc3339(now),
            "load_1m_at_resume": load_1m_at_resume,
            "across_reboot": across_reboot,
        }),
    })
}

/// Queue events for a computer: dedupe by id, then bound the queue, replacing
/// what overflowed with one `telemetry_gap` marker counting it.
pub(crate) fn push_pending(state: &mut ObserverState, identity: &str, new: Vec<ComputerEvent>) {
    let q = state.pending.entry(identity.to_string()).or_default();
    for e in new {
        if !q.iter().any(|x| x.client_event_id == e.client_event_id) {
            q.push(e);
        }
    }
    if q.len() > MAX_PENDING_PER_COMPUTER {
        let overflow = q.len() - (MAX_PENDING_PER_COMPUTER - 1);
        let dropped: Vec<ComputerEvent> = q.drain(..overflow).collect();
        // A previous marker folded into this one keeps the running total.
        let dropped_total: u64 = dropped
            .iter()
            .map(|e| {
                // Both marker kinds carry a running total: an earlier
                // buffer-full marker and a `rejected_by_coord` marker.
                if matches!(
                    e.detail.get("reason").and_then(|r| r.as_str()),
                    Some("pending_event_buffer_full" | "rejected_by_coord")
                ) {
                    e.detail
                        .get("dropped_events")
                        .and_then(|n| n.as_u64())
                        .unwrap_or(0)
                } else {
                    1
                }
            })
            .sum();
        let first_id = dropped
            .first()
            .map(|e| e.client_event_id.as_str())
            .unwrap_or("");
        let marker = ComputerEvent {
            client_event_id: event_id(
                "telemetry_gap",
                &["dropped", first_id, &dropped_total.to_string()],
            ),
            kind: "telemetry_gap".into(),
            observed_at: dropped
                .first()
                .map(|e| e.observed_at.clone())
                .unwrap_or_default(),
            detail: json!({
                "reason": "pending_event_buffer_full",
                "dropped_events": dropped_total,
            }),
        };
        q.insert(0, marker);
    }
}

/// Load the observer state; a missing file is a fresh state (first
/// observation — baselines, no events).
///
/// A file that exists but does not parse is NOT silently replaced: it is
/// copied aside to `*.json.corrupt` (the queued events in it are evidence)
/// and logged, and the reporter starts fresh. Temp files earlier saves left
/// behind are swept first ([`sweep_orphan_temps`]).
pub(crate) fn load(path: &Path) -> ObserverState {
    sweep_orphan_temps(path);
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ObserverState::default(),
        Err(e) => {
            // Exists but unreadable (permissions, I/O, a directory): keep
            // whatever can be copied and say so — never silently fresh.
            let aside = path.with_extension("json.corrupt");
            let kept = std::fs::copy(path, &aside).is_ok();
            tracing::warn!(
                "fleet::computer: observer state {} could not be read ({e}); starting fresh{}",
                path.display(),
                if kept {
                    " (a copy is kept as .json.corrupt)"
                } else {
                    ""
                }
            );
            return ObserverState::default();
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(s) => s,
        Err(e) => {
            let aside = path.with_extension("json.corrupt");
            let kept = std::fs::copy(path, &aside).is_ok();
            tracing::warn!(
                "fleet::computer: observer state {} does not parse ({e}); starting fresh{}",
                path.display(),
                if kept {
                    format!(", the unreadable file is kept at {}", aside.display())
                } else {
                    String::new()
                }
            );
            ObserverState::default()
        }
    }
}

/// A temp path for one [`save`], unique per process and per write: two saves
/// in flight at once (a cancelled reporter's blocking write still finishing
/// beside its rebuilt successor's) must never write the same temp file, or
/// one could rename the other's half-written bytes into place.
pub(crate) fn temp_path(path: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("json.{}.{n}.tmp", std::process::id()))
}

/// Atomic, durable write: a temp file of its own ([`temp_path`]), `fsync`,
/// rename. Best-effort: a failure costs this tick's persistence, which the
/// content-derived ids make safe, and removes the temp file it left.
pub(crate) fn save(path: &Path, state: &ObserverState) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = temp_path(path);
    let written = write_synced_then_rename(&tmp, path, state);
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn write_synced_then_rename(tmp: &Path, path: &Path, state: &ObserverState) -> std::io::Result<()> {
    use std::io::Write;
    {
        let mut f = std::fs::File::create(tmp)?;
        f.write_all(&serde_json::to_vec(state)?)?;
        f.sync_all()?;
    }
    std::fs::rename(tmp, path)?;
    // The rename is durable only once the directory entry is: best-effort.
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::File::open(dir).and_then(|d| d.sync_all()) {
            tracing::debug!(
                "fleet::computer: could not fsync {} after the state rename: {e}",
                dir.display()
            );
        }
    }
    Ok(())
}

/// Remove the temp files earlier saves left behind beside `path` — another
/// process's (a previous runner's, killed mid-save), the pre-unique
/// `<file>.tmp` name, or this process's own older than an hour. A temp file
/// of this process younger than that may belong to a save still in flight,
/// so it is left alone. Best-effort: nothing here can fail a load.
fn sweep_orphan_temps(path: &Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let prefix = format!("{name}.");
    let own_pid = std::process::id();
    for entry in entries.flatten() {
        let file = entry.file_name();
        // `<file>.<pid>.<n>.tmp`, or the pre-unique `<file>.tmp` (no pid).
        let Some(middle) = file
            .to_str()
            .and_then(|f| f.strip_prefix(&prefix))
            .and_then(|f| f.strip_suffix(".tmp").or((f == "tmp").then_some("")))
        else {
            continue;
        };
        let ours = middle.split('.').next().and_then(|p| p.parse::<u32>().ok()) == Some(own_pid);
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= std::time::Duration::from_secs(3_600));
        if !ours || old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::services::{parse_systemctl_show, row_from_props, tests as svc};
    use super::*;

    /// Review round 5, A2: a state file written before the over-bound state
    /// was persisted loads, with nothing over.
    #[test]
    fn an_old_state_file_without_over_bound_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("computer-observer.json");
        std::fs::write(
            &path,
            r#"{"computers":{},"pending":{},"last_tick_at":"2026-11-14T00:00:00Z","last_tick_boot_id":null}"#,
        )
        .unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.last_tick_at.as_deref(), Some("2026-11-14T00:00:00Z"));
        assert!(loaded.over_bound.is_empty());
        assert!(!dir.path().join("computer-observer.json.corrupt").exists());
    }

    /// Review round 4, A5: the first load sweeps temp files earlier saves
    /// left behind — another process's and the pre-unique name — but keeps
    /// this process's fresh one (a save may still be in flight) and every
    /// unrelated file.
    #[test]
    fn load_sweeps_orphaned_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("computer-observer.json");
        save(&path, &ObserverState::default()).unwrap();
        let plant = |name: &str| {
            std::fs::write(dir.path().join(name), b"{half").unwrap();
        };
        let foreign = "computer-observer.json.4294967295.7.tmp";
        let legacy = "computer-observer.json.tmp";
        let own = format!("computer-observer.json.{}.999.tmp", std::process::id());
        let unrelated = "computer-observer.json.corrupt";
        for name in [foreign, legacy, own.as_str(), unrelated] {
            plant(name);
        }
        assert_eq!(load(&path), ObserverState::default());
        let left: std::collections::BTreeSet<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            left,
            ["computer-observer.json", unrelated, own.as_str()]
                .into_iter()
                .map(str::to_string)
                .collect()
        );
    }

    /// Review round 3, A6: every save writes a temp file of its own.
    #[test]
    fn every_save_gets_its_own_temp_file() {
        let path = Path::new("/state/computer-observer.json");
        let a = temp_path(path);
        let b = temp_path(path);
        assert_ne!(a, b);
        assert_eq!(a.parent(), path.parent());
        assert!(a.to_string_lossy().ends_with(".tmp"), "{a:?}");
    }

    /// Review round 3, A6: two saves racing on one path (a cancelled
    /// reporter's write finishing beside its successor's) always leave a
    /// file that parses as one of the two states, and no temp file behind.
    #[test]
    fn concurrent_saves_never_leave_an_unparseable_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("computer-observer.json");
        let state = |tick: &str| ObserverState {
            last_tick_at: Some(tick.into()),
            ..ObserverState::default()
        };
        let (a, b) = (state("2026-11-14T00:00:00Z"), state("2026-11-14T00:00:30Z"));
        let writers: Vec<_> = [a.clone(), b.clone()]
            .into_iter()
            .map(|s| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        save(&path, &s).unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        let loaded = load(&path);
        assert!(loaded == a || loaded == b, "{loaded:?}");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .filter(|n| n != "computer-observer.json")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    const BOOT: &str = "0f0e0d0c-0b0a-4908-8706-050403020100";

    fn watched(show: &str, cgroup: Option<u64>) -> Vec<WatchedUnit> {
        parse_systemctl_show(show)
            .iter()
            .map(|p| WatchedUnit {
                row: row_from_props(p, None),
                cgroup_oom_kill: cgroup,
                control_group: p.control_group.clone(),
            })
            .collect()
    }

    fn input<'a>(units: &'a [WatchedUnit], oom: Option<u64>) -> ObsInput<'a> {
        ObsInput {
            boot_id: Some(BOOT),
            booted_at: Some("2026-09-21T14:13:20Z"),
            oom_kill_total: oom,
            services: Some(units),
            complete_kinds: &["gh_actions_runner", "qontinui_runner"],
            carry_oom_baseline: true,
            slices: None,
            journal: None,
            kernel: None,
        }
    }

    const ACTIVE_BEFORE: &str = "\
Id=actions.runner.example-org-example-repo.fleetbox.service
ActiveState=active
SubState=running
Result=success
Restart=no
OOMPolicy=stop
NRestarts=0
StateChangeTimestamp=Tue 2026-09-29 09:12:40 UTC
ControlGroup=/system.slice/actions.runner.example-org-example-repo.fleetbox.service
";

    /// The incident, replayed: active (vmstat oom_kill=5) → the unit is
    /// OOM-killed and stays down (vmstat 6, cgroup gone). Expect exactly one
    /// attributed `oom_kill` and one `service_failed`, no unattributed kill.
    #[test]
    fn the_incident_yields_an_attributed_oom_kill_and_a_service_failure() {
        let before = watched(ACTIVE_BEFORE, Some(0));
        let (ev0, obs0) = derive(None, &input(&before, Some(5)), t("2026-09-30T01:40:00Z"));
        assert!(ev0.is_empty(), "first observation is a baseline");

        let after = watched(svc::INCIDENT_SHOW, None);
        let (ev, obs1) = derive(
            Some(&obs0),
            &input(&after, Some(6)),
            t("2026-09-30T01:48:40Z"),
        );
        let kinds: Vec<&str> = ev.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, vec!["oom_kill", "service_failed"]);

        let oom = &ev[0];
        assert_eq!(oom.observed_at, "2026-09-30T01:48:16Z");
        assert_eq!(
            oom.detail["victim_unit"],
            "actions.runner.example-org-example-repo.fleetbox.service"
        );
        assert_eq!(oom.detail["attribution"], "unit_result");
        assert_eq!(oom.detail["count"], 1);
        assert_eq!(oom.detail["oom_kill_total"], 6);
        assert_eq!(oom.detail["oom_policy"], "stop");

        let failed = &ev[1];
        assert_eq!(failed.detail["from"], "active");
        assert_eq!(failed.detail["to"], "failed");
        assert_eq!(failed.detail["result"], "oom-kill");
        assert_eq!(failed.detail["restart_policy"], "no");

        // Idempotent: the same observation again derives nothing new.
        let (again, _) = derive(
            Some(&obs1),
            &input(&after, Some(6)),
            t("2026-09-30T01:49:10Z"),
        );
        assert!(again.is_empty(), "{again:?}");

        // Stable ids: a re-derivation from the same prior state (a lost
        // state write) yields byte-identical ids.
        let (ev_redo, _) = derive(
            Some(&obs0),
            &input(&after, Some(6)),
            t("2026-09-30T01:49:30Z"),
        );
        let ids = |v: &[ComputerEvent]| {
            v.iter()
                .map(|e| e.client_event_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&ev), ids(&ev_redo));
    }

    #[test]
    fn a_cgroup_delta_attributes_and_the_remainder_is_unattributed() {
        let before = watched(ACTIVE_BEFORE, Some(2));
        let (_, obs0) = derive(None, &input(&before, Some(10)), t("2026-09-30T01:00:00Z"));
        // The runner's cgroup killed one process (cgroup 2 → 3) but the unit
        // survived (OOMPolicy=continue); the machine killed two more elsewhere.
        let after = watched(ACTIVE_BEFORE, Some(3));
        let (ev, _) = derive(
            Some(&obs0),
            &input(&after, Some(13)),
            t("2026-09-30T01:00:30Z"),
        );
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].detail["attribution"], "cgroup_memory_events");
        assert_eq!(ev[0].detail["count"], 1);
        assert_eq!(ev[1].detail["attribution"], "vmstat_delta");
        assert_eq!(ev[1].detail["victim_unit"], serde_json::Value::Null);
        assert_eq!(ev[1].detail["count"], 2);
        assert_eq!(ev[1].detail["previous_oom_kill_total"], 10);
    }

    #[test]
    fn recovery_closes_a_failure_exactly_once() {
        let failed = watched(svc::INCIDENT_SHOW, None);
        let (_, obs0) = derive(None, &input(&failed, Some(6)), t("2026-09-30T02:00:00Z"));
        let back = watched(
            &ACTIVE_BEFORE.replace("Tue 2026-09-29 09:12:40 UTC", "Wed 2026-09-30 18:28:57 UTC"),
            Some(0),
        );
        let (ev, obs1) = derive(
            Some(&obs0),
            &input(&back, Some(6)),
            t("2026-09-30T18:29:10Z"),
        );
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].kind, "service_recovered");
        assert_eq!(ev[0].observed_at, "2026-09-30T18:28:57Z");
        let (ev2, _) = derive(
            Some(&obs1),
            &input(&back, Some(6)),
            t("2026-09-30T18:29:40Z"),
        );
        assert!(ev2.is_empty());
    }

    #[test]
    fn an_auto_restart_between_ticks_is_a_failure_and_a_recovery() {
        let before = watched(ACTIVE_BEFORE, None);
        let (_, obs0) = derive(None, &input(&before, None), t("2026-09-30T01:00:00Z"));
        let after = watched(
            &ACTIVE_BEFORE
                .replace("NRestarts=0", "NRestarts=1")
                .replace("Tue 2026-09-29 09:12:40 UTC", "Wed 2026-09-30 01:00:12 UTC"),
            None,
        );
        let (ev, _) = derive(Some(&obs0), &input(&after, None), t("2026-09-30T01:00:30Z"));
        let kinds: Vec<&str> = ev.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, vec!["service_failed", "service_recovered"]);
        assert_eq!(ev[0].detail["auto_restarted"], true);
    }

    #[test]
    fn a_boot_id_change_is_a_reboot_and_resets_the_oom_baseline() {
        let units = watched(ACTIVE_BEFORE, None);
        let (_, obs0) = derive(None, &input(&units, Some(40)), t("2026-09-30T01:00:00Z"));
        let new_boot = "11111111-2222-4333-8444-555555555555";
        let inp = ObsInput {
            boot_id: Some(new_boot),
            booted_at: Some("2026-09-30T03:00:00Z"),
            oom_kill_total: Some(1),
            services: Some(&units),
            complete_kinds: &["gh_actions_runner", "qontinui_runner"],
            carry_oom_baseline: true,
            slices: None,
            journal: None,
            kernel: None,
        };
        let (ev, obs1) = derive(Some(&obs0), &inp, t("2026-09-30T03:01:00Z"));
        // The reboot, plus the one kill counted since that boot (baseline 0).
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert_eq!(ev[0].kind, "reboot");
        assert_eq!(ev[1].detail["attribution"], "vmstat_since_boot");
        assert_eq!(ev[0].observed_at, "2026-09-30T03:00:00Z");
        assert_eq!(ev[0].detail["previous_boot_id"], BOOT);
        assert_eq!(ev[0].client_event_id, event_id("reboot", &[new_boot]));
        assert_eq!(obs1.boot_id.as_deref(), Some(new_boot));
        assert_eq!(obs1.oom_kill_total, Some(1));
    }

    /// Kills between boot and the first tick are reported, attributed to
    /// nothing, against a baseline of 0 — not absorbed into the new baseline.
    #[test]
    fn after_a_reboot_the_oom_baseline_is_zero() {
        let units = watched(ACTIVE_BEFORE, None);
        let (_, obs0) = derive(None, &input(&units, Some(40)), t("2026-09-30T01:00:00Z"));
        let new_boot = "11111111-2222-4333-8444-555555555555";
        let inp = ObsInput {
            boot_id: Some(new_boot),
            booted_at: Some("2026-09-30T03:00:00Z"),
            oom_kill_total: Some(2),
            services: Some(&units),
            complete_kinds: &["gh_actions_runner", "qontinui_runner"],
            carry_oom_baseline: true,
            slices: None,
            journal: None,
            kernel: None,
        };
        let (ev, _) = derive(Some(&obs0), &inp, t("2026-09-30T03:01:00Z"));
        let kinds: Vec<&str> = ev.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, vec!["reboot", "oom_kill"]);
        assert_eq!(ev[1].detail["count"], 2);
        assert_eq!(ev[1].detail["attribution"], "vmstat_since_boot");
        assert_eq!(ev[1].detail["previous_oom_kill_total"], 0);
    }

    /// Windows: no boot id, so a reboot is a `booted_at` that moved by more
    /// than the uptime jitter; a jitter-sized move is not one.
    #[test]
    fn without_a_boot_id_a_moved_booted_at_is_a_reboot() {
        let mk = |booted: &'static str| ObsInput {
            boot_id: None,
            booted_at: Some(booted),
            oom_kill_total: None,
            services: None,
            complete_kinds: &[],
            carry_oom_baseline: true,
            slices: None,
            journal: None,
            kernel: None,
        };
        let (_, o0) = derive(None, &mk("2026-09-29T08:00:00Z"), t("2026-09-30T01:00:00Z"));
        let (jitter, o1) = derive(
            Some(&o0),
            &mk("2026-09-29T08:00:02Z"),
            t("2026-09-30T01:00:30Z"),
        );
        assert!(jitter.is_empty());
        let (ev, _) = derive(
            Some(&o1),
            &mk("2026-09-30T02:00:00Z"),
            t("2026-09-30T02:05:00Z"),
        );
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].kind, "reboot");
        assert_eq!(ev[0].observed_at, "2026-09-30T02:00:00Z");
        // The id is keyed on the 120 s bucket (1790733600 = 02:00:00Z), so a
        // second reader of the same boot a second later mints the SAME id.
        assert_eq!(
            ev[0].client_event_id,
            event_id("reboot", &["booted_at", "1790733600"])
        );
        let (ev2, _) = derive(
            Some(&o1),
            &mk("2026-09-30T02:00:01Z"),
            t("2026-09-30T02:05:00Z"),
        );
        assert_eq!(ev2[0].client_event_id, ev[0].client_event_id);
    }

    /// A guest that loses VM-wide OOM ownership clears its baseline; a host
    /// keeps its baseline through a tick with no reading.
    #[test]
    fn a_guest_that_loses_oom_ownership_clears_its_baseline() {
        let units = watched(ACTIVE_BEFORE, None);
        let (_, o0) = derive(None, &input(&units, Some(7)), t("2026-09-30T01:00:00Z"));
        let lost = ObsInput {
            oom_kill_total: None,
            carry_oom_baseline: false,
            ..input(&units, None)
        };
        let (_, o1) = derive(Some(&o0), &lost, t("2026-09-30T01:00:30Z"));
        assert_eq!(o1.oom_kill_total, None);
        let host_gap = ObsInput {
            oom_kill_total: None,
            ..input(&units, None)
        };
        let (_, h1) = derive(Some(&o0), &host_gap, t("2026-09-30T01:00:30Z"));
        assert_eq!(h1.oom_kill_total, Some(7));
        // Regaining ownership with the VM counter at 9: no bogus 7→9 delta,
        // the reading is a fresh baseline.
        let (ev, o2) = derive(
            Some(&o1),
            &input(&units, Some(9)),
            t("2026-09-30T01:01:00Z"),
        );
        assert!(ev.is_empty(), "{ev:?}");
        assert_eq!(o2.oom_kill_total, Some(9));
    }

    #[test]
    fn vanished_guests_are_pruned_but_the_host_never_is() {
        let mut st = ObserverState::default();
        let old = ComputerObs {
            last_seen_at: Some("2026-09-01T00:00:00Z".into()),
            ..ComputerObs::default()
        };
        let fresh = ComputerObs {
            last_seen_at: Some("2026-09-29T00:00:00Z".into()),
            ..ComputerObs::default()
        };
        st.computers.insert("host".into(), old.clone());
        st.computers.insert("gone-guest".into(), old);
        st.computers.insert("live-guest".into(), fresh);
        st.pending.insert("gone-guest".into(), vec![]);
        assert_eq!(prune(&mut st, "host", t("2026-09-30T00:00:00Z")), 1);
        let left: Vec<&str> = st.computers.keys().map(String::as_str).collect();
        assert_eq!(left, vec!["host", "live-guest"]);
        assert!(!st.pending.contains_key("gone-guest"));
    }

    #[test]
    fn a_corrupt_state_file_is_kept_aside_not_overwritten_silently() {
        let dir = std::env::temp_dir().join(format!(
            "qontinui-computer-observer-corrupt-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("computer-observer.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(load(&path), ObserverState::default());
        assert_eq!(
            std::fs::read(dir.join("computer-observer.json.corrupt")).unwrap(),
            b"{not json"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Amendment A2: a remembered unit absent from this scan is forgotten
    /// only when ITS kind was scanned completely.
    #[test]
    fn units_are_forgotten_only_for_completely_scanned_kinds() {
        const BOTH: &str = "\
Id=actions.runner.example-org-example-repo.fleetbox.service
ActiveState=active

Id=qontinui-runner.service
ActiveState=active
";
        const GH_ONLY: &str = "\
Id=actions.runner.example-org-example-repo.fleetbox.service
ActiveState=active
";
        let both = watched(BOTH, None);
        let (_, o0) = derive(None, &input(&both, None), t("2026-09-30T01:00:00Z"));
        assert_eq!(o0.units.len(), 2);
        let gh = watched(GH_ONLY, None);
        // Session bus failed: only gh complete → the user unit is kept.
        let partial = ObsInput {
            complete_kinds: &["gh_actions_runner"],
            ..input(&gh, None)
        };
        let (_, o1) = derive(Some(&o0), &partial, t("2026-09-30T01:00:30Z"));
        assert!(o1.units.contains_key("qontinui-runner.service"));
        // Both kinds complete → it is really gone.
        let (_, o2) = derive(Some(&o0), &input(&gh, None), t("2026-09-30T01:01:00Z"));
        assert!(!o2.units.contains_key("qontinui-runner.service"));
        assert_eq!(o2.units.len(), 1);
    }

    #[test]
    fn no_service_information_keeps_the_previous_units() {
        let units = watched(ACTIVE_BEFORE, None);
        let (_, obs0) = derive(None, &input(&units, Some(1)), t("2026-09-30T01:00:00Z"));
        let inp = ObsInput {
            services: None,
            complete_kinds: &[],
            ..input(&units, Some(1))
        };
        let (ev, obs1) = derive(Some(&obs0), &inp, t("2026-09-30T01:00:30Z"));
        assert!(ev.is_empty());
        assert_eq!(obs1.units, obs0.units);
    }

    /// The Phase 0 census shape: the sampler starved for 33 minutes across
    /// the OOM kill (01:14:53 → 01:48:16).
    #[test]
    fn a_starved_loop_emits_a_telemetry_gap() {
        let ev = telemetry_gap(
            Some("2026-09-30T01:14:53Z"),
            Some(BOOT),
            t("2026-09-30T01:48:16Z"),
            30,
            Some(BOOT),
            Some(41.2),
        )
        .unwrap();
        assert_eq!(ev.kind, "telemetry_gap");
        assert_eq!(ev.observed_at, "2026-09-30T01:48:16Z");
        assert_eq!(
            ev.detail,
            json!({
                "gap_secs": 2003,
                "expected_secs": 30,
                "threshold_secs": 90,
                "last_tick_at": "2026-09-30T01:14:53Z",
                "resumed_at": "2026-09-30T01:48:16Z",
                "load_1m_at_resume": 41.2,
                "across_reboot": false,
            })
        );
        assert_eq!(
            ev.client_event_id,
            event_id("telemetry_gap", &[BOOT, "2026-09-30T01:14:53Z"])
        );
        // On cadence (even with jitter) and at the exact threshold: nothing.
        assert!(telemetry_gap(
            Some("2026-09-30T01:14:53Z"),
            None,
            t("2026-09-30T01:15:29Z"),
            30,
            None,
            None
        )
        .is_none());
        assert!(telemetry_gap(
            Some("2026-09-30T01:14:53Z"),
            None,
            t("2026-09-30T01:16:23Z"),
            30,
            None,
            None
        )
        .is_none());
        assert!(telemetry_gap(None, None, t("2026-09-30T01:16:23Z"), 30, None, None).is_none());
    }

    /// The in-guest runner owns the VM-wide counter, with full cgroup
    /// attribution: a kill inside `qontinui-runner.service`'s cgroup is ONE
    /// attributed event, with no unattributed remainder beside it; a kill
    /// elsewhere in the VM is the remainder, under the shared VM-wide id
    /// `oom_kill:[boot, "", total]` that the Windows host's probe would also
    /// use (so a race between the two dedupes in coord).
    #[test]
    fn a_kill_in_the_runners_own_cgroup_is_counted_once() {
        const RUNNER: &str = "\
Id=qontinui-runner.service
ActiveState=active
SubState=running
Result=success
OOMPolicy=continue
NRestarts=0
StateChangeTimestamp=Wed 2026-09-30 01:00:00 UTC
ControlGroup=/user.slice/user-1000.slice/user@1000.service/app.slice/qontinui-runner.service
";
        let before = watched(RUNNER, Some(0));
        let (_, o0) = derive(None, &input(&before, Some(5)), t("2026-09-30T01:40:00Z"));
        let after = watched(RUNNER, Some(1));
        let (ev, o1) = derive(
            Some(&o0),
            &input(&after, Some(6)),
            t("2026-09-30T01:40:30Z"),
        );
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert_eq!(ev[0].detail["attribution"], "cgroup_memory_events");
        assert_eq!(ev[0].detail["victim_unit"], "qontinui-runner.service");

        // A kill elsewhere in the VM: the remainder, under the shared id.
        let (ev, _) = derive(
            Some(&o1),
            &input(&after, Some(7)),
            t("2026-09-30T01:41:00Z"),
        );
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].detail["attribution"], "vmstat_delta");
        assert_eq!(
            ev[0].client_event_id,
            event_id("oom_kill", &[BOOT, "", "7"])
        );
    }

    #[test]
    fn overflow_carries_a_rejection_markers_total_forward() {
        let mut st = ObserverState::default();
        let marker = ComputerEvent {
            client_event_id: "telemetry_gap:rejected".into(),
            kind: "telemetry_gap".into(),
            observed_at: "t".into(),
            detail: json!({"reason": "rejected_by_coord", "dropped_events": 7}),
        };
        let mk = |i: usize| ComputerEvent {
            client_event_id: format!("e{i}"),
            kind: "oom_kill".into(),
            observed_at: format!("t{i}"),
            detail: json!({}),
        };
        let mut evs = vec![marker];
        evs.extend((0..MAX_PENDING_PER_COMPUTER).map(mk));
        push_pending(&mut st, "h", evs);
        let q = &st.pending["h"];
        assert_eq!(q.len(), MAX_PENDING_PER_COMPUTER);
        // Dropped: the rejection marker (7) + e0 (1) = 8.
        assert_eq!(q[0].detail["reason"], "pending_event_buffer_full");
        assert_eq!(q[0].detail["dropped_events"], 8);
    }

    #[test]
    fn the_pending_queue_is_bounded_and_says_what_it_dropped() {
        let mut st = ObserverState::default();
        let mk = |i: usize| ComputerEvent {
            client_event_id: format!("e{i}"),
            kind: "oom_kill".into(),
            observed_at: format!("t{i}"),
            detail: json!({}),
        };
        push_pending(
            &mut st,
            "h",
            (0..MAX_PENDING_PER_COMPUTER).map(mk).collect(),
        );
        assert_eq!(st.pending["h"].len(), MAX_PENDING_PER_COMPUTER);
        // Duplicates are not re-queued.
        push_pending(&mut st, "h", vec![mk(3)]);
        assert_eq!(st.pending["h"].len(), MAX_PENDING_PER_COMPUTER);
        push_pending(&mut st, "h", (1000..1005).map(mk).collect());
        let q = &st.pending["h"];
        assert_eq!(q.len(), MAX_PENDING_PER_COMPUTER);
        assert_eq!(q[0].kind, "telemetry_gap");
        assert_eq!(q[0].detail["dropped_events"], 6);
        assert_eq!(q.last().unwrap().client_event_id, "e1004");
    }

    #[test]
    fn observer_state_round_trips_through_disk() {
        let dir = std::env::temp_dir().join(format!(
            "qontinui-computer-observer-test-{}",
            std::process::id()
        ));
        let path = dir.join("computer-observer.json");
        let mut st = ObserverState {
            last_tick_at: Some("2026-09-30T01:14:53Z".into()),
            ..ObserverState::default()
        };
        push_pending(
            &mut st,
            "h",
            vec![ComputerEvent {
                client_event_id: "x".into(),
                kind: "reboot".into(),
                observed_at: "2026-09-30T01:14:53Z".into(),
                detail: json!({"a": 1}),
            }],
        );
        save(&path, &st).unwrap();
        assert_eq!(load(&path), st);
        assert_eq!(load(&dir.join("absent.json")), ObserverState::default());
        let _ = std::fs::remove_dir_all(dir);
    }
}
