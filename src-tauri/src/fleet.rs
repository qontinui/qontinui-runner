//! Fleet topology publisher (Row 2 Phase 1, runner side).
//!
//! See `plans/2026-05-14-fleet-topology-and-build-pool-design.md` §3.2.
//! On every runner boot, this module:
//!
//! 1. Reads the local device identity from `~/.qontinui/machine.json`
//!    (already minted by `qontinui_profile device init`).
//! 2. Detects local resources (cpu_cores, memory_gb, disk_total_gb)
//!    via `sysinfo`.
//! 3. Reads what this host's CI may take ([`CiReservation`]). The runner
//!    publishes the hardware and that reservation, never an agent count of its
//!    own: coord derives the legacy agent cap from them on ingest, and the
//!    capacity model sizes sessions from them (plan
//!    `2026-11-05-one-free-resource-model-places-sessions-builds-and-ci`
//!    Phase 12 deleted the runner's mirror of coord's formula).
//! 4. POSTs the budget columns it OWNS — not `role`, which the supervisor
//!    owns; see [`DeviceBudgetRequest`] — to
//!    `POST /coord/devices/{device_id}/budget` via coord HTTP. Phase 3
//!    (Unified Devices Registry) replaces the direct-PG UPSERT path so the
//!    runner no longer needs PG credentials to coord's database.
//!
//! ## Runner-bootable-when-coord-down property
//!
//! The original direct-PG path was chosen specifically to keep the
//! runner bootable when qontinui-coord HTTP is down. We preserve that
//! property in the HTTP variant via:
//!
//! - **Exponential backoff retry** (2s → 60s, capped at 60s, ~6 attempts
//!   then we give up for this boot cycle and return Ok(()).
//! - **Last-budget cache** at `~/.qontinui/last_budget.json` so an operator
//!   can inspect the most-recent payload even when coord is unreachable.
//! - **Best-effort semantics**: terminal failures log a warning and
//!   return Ok(()), so `publish_on_startup` never blocks the runner.
//!
//! Phase 1 is visibility-only — the row appears in `GET /coord/fleet`
//! but the coord doesn't enforce caps yet (Phase 5). Failures here log
//! a warning and are swallowed; the runner still boots.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, warn};

/// The runner's connected-vs-isolated decision, imported (not re-wrapped) from
/// its single definition. The heartbeat runs iff the runner is connected.
use qontinui_runner_lib::profiles::connected_coord_base;

use crate::database::pg::PgDb;

/// The `svc:imagegen` host probe: a cached, bounded `GET /v1/models` of the
/// local llama-swap, advertising the token only when an entry DECLARES image
/// output (plan `2026-10-13-image-generation-and-visual-judgment`, Phase 25).
/// Appended in [`host_capabilities`].
pub(crate) mod imagegen_probe;

/// The `device:android` token, derived from the `usb.adb_scanner` worker's last
/// pass: advertised only while that pass is fresh and saw a device in state
/// `device` (plan
/// `2026-12-09-a-phone-bound-verification-is-dispatched-to-boxes-with-no-android-device`,
/// Phase 1). Appended in [`host_capabilities`].
pub(crate) mod android_device_probe;

/// The `cred` family's regional half: fetches coord's probe catalogue, treats it
/// as untrusted input, and runs what may run through the family's probe machinery
/// (plan `2026-10-09-coord-knows-which-box-holds-which-credential`, Phase 3).
mod cred_probe_specs;

/// The periodic coord heartbeat loop: drives [`heartbeat_to_coord`] under a
/// per-tick timeout, warns on stalls, and logs a 10-minute summary (plan
/// `2026-10-29-a-drained-device-is-alerted-as-no-runner-online`, Phase 3).
pub(crate) mod heartbeat_loop;
pub use heartbeat_loop::spawn_heartbeat;

/// Per-machine resource samples (plan §A1/§A2). Driven from
/// [`spawn_budget_republisher`] so it inherits that function's
/// shared-machine-state ownership gate instead of restating it — see the
/// module docs.
pub(crate) mod resource_sample;

/// The DYNAMIC per-GPU axes (utilisation, VRAM in use, power, temperature) on
/// [`resource_sample`]'s host lane, plus the per-process VRAM map the workload
/// census takes (plan
/// `2026-10-01-fleet-capacity-page-finds-the-bottleneck-and-the-idle-hardware`,
/// Decision 3). Runs `nvidia-smi` through [`computer`]'s GPU runner; a host
/// with no NVIDIA tooling says `not_supported`, never 0.
pub(crate) mod gpu_sample;

/// TCP socket-state census for one port, split by which side owns the fd
/// (plan `2026-08-31-devops-runner-9876-accept-path-starved-by-close-wait-sockets`,
/// Phase 1). Consumed by [`resource_sample`]'s host lane; see its module docs
/// for why the local/remote split is load-bearing and why an unmeasured census
/// is `None` rather than a row of zeroes.
pub(crate) mod socket_census;

/// Per-slice cgroup v2 memory and PSI telemetry (plan
/// `2026-10-19-ci-nodes-run-the-tauri-runner-always-on-as-ci-node-role`,
/// Phase 0b). Consumed by [`resource_sample`]'s host lane; off Linux it reports
/// `not_supported` rather than zeroes.
pub(crate) mod slice_telemetry;

/// Kernel pressure axes for the host lane — load 1/5/15, PSI, the `oom_kill`
/// counter and `boot_id`, each with a `measured` manifest (plan
/// `2026-09-30-the-fleet-machine-is-not-a-first-class-coord-entity-and-coord-has-no-resource-model`
/// §3.4). Consumed by [`resource_sample`] and [`computer`].
pub(crate) mod host_axes;

/// The fleet computer as a first-class entity: identity, static capacity,
/// watched services, events and `POST /coord/computers/report` (same plan,
/// Phase 2 + the runner half of Phase 6). Ticked from
/// [`spawn_budget_republisher`] so it inherits that function's shared-state
/// ownership gate, exactly like [`resource_sample`].
pub(crate) mod computer;
/// Top commit consumers — the per-process attribution for a machine-total
/// commit spike (plan
/// `2026-11-05-devops-a-host-commit-climb-to-99-7-percent-names-no-consumer-and-reads-ok-two-minutes-out`,
/// D1). Consumed by [`resource_sample`]'s host lane; never spawns a child.
pub(crate) mod top_consumers;

/// The one door a runner report takes to `coord.device_status.details`:
/// primary-only, a connected coord only, the paired device bearer, and never
/// a `null` (plan `2026-11-27-devops-runner-database-degraded-is-invisible-to-coord`
/// D2). Every NEW publisher of a coord runner-report key posts through it. The
/// one exception is the older `coord_credential` publisher
/// (`mcp/device_jwt_refresher.rs` `publish_coord_credential_status`), which
/// posts on its own, ungated by the primary guard.
pub(crate) mod status_report;

/// The `runner_database` report: `/health`'s database block, published to
/// coord every 60 s from the primary, so a runner running without its database
/// is visible off the box (same plan, D1/D2).
pub(crate) mod database_report;

/// Workload class census — which closed class of workload the CPU and memory
/// on each lane is spent on (plan
/// `2026-10-01-fleet-capacity-page-finds-the-bottleneck-and-the-idle-hardware`,
/// Phase 2). Consumed by [`resource_sample`]'s host and `wsl` lanes; argv,
/// environment and cwd are never read — see its module docs.
pub(crate) mod workload_census;

/// §3.2 declared role. Mirrors `qontinui-coord::fleet::MachineRole`.
/// The runner publishes itself as `Agent`; the supervisor publishes
/// as `Build`. Dev workstations collapse both onto one machine_id
/// (last-writer wins for Phase 1).
#[derive(Debug, Clone, Copy)]
pub enum MachineRole {
    Agent,
    Build,
}

impl MachineRole {
    fn as_str(&self) -> &'static str {
        match self {
            MachineRole::Agent => "agent",
            MachineRole::Build => "build",
        }
    }
}

/// Local-host resource fingerprint. All numbers in CPU-core / GiB units.
#[derive(Debug, Clone, Copy)]
pub struct Resources {
    pub cpu_cores: u32,
    pub memory_gb: u32,
    pub disk_total_gb: u64,
}

/// GiB one CI job slot is charged off Linux, where no cgroup bound can be read:
/// the 16 GB size of the hosted runner the CI jobs are written for (coord's
/// `fleet_placement::costs::C1_SLOT_MEM_GIB` seed).
const CI_JOB_MEM_GIB: u32 = 16;

/// What this host's cgroup tree says CI may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CiReservation {
    /// The sum of each `ci.slice/*.slice` bound, rounded UP to a GiB; `0` when
    /// the host has no `ci.slice`.
    Bounded(u32),
    /// A CI slice exists with neither `memory.high` nor `memory.max` set, so
    /// CI may take the whole box: the reservation is UNKNOWN, never zero.
    Unbounded,
    /// No unified cgroup v2 tree to read (Windows, macOS, cgroup v1).
    NoCgroup,
}

/// A slice's memory bound in bytes: `memory.high` when numeric, else
/// `memory.max` when numeric. cgroup v2 spells "no limit" as `max`.
fn slice_bound_bytes(dir: &std::path::Path) -> Option<u64> {
    ["memory.high", "memory.max"].iter().find_map(|f| {
        std::fs::read_to_string(dir.join(f))
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    })
}

/// [`CiReservation`] read from a cgroup v2 root (`/sys/fs/cgroup` in
/// production; a fixture directory in tests).
pub(crate) fn ci_reservation_from_root(root: &std::path::Path) -> CiReservation {
    if !root.join("cgroup.controllers").exists() {
        return CiReservation::NoCgroup;
    }
    let ci = root.join("ci.slice");
    if !ci.is_dir() {
        return CiReservation::Bounded(0);
    }
    let mut children: Vec<std::path::PathBuf> = std::fs::read_dir(&ci)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir() && p.extension().is_some_and(|x| x == "slice"))
                .collect()
        })
        .unwrap_or_default();
    children.sort();
    // The parent's own bound caps everything under it. With no child slices,
    // CI runs (if at all) directly in `ci.slice`, so only its own bound can
    // answer: an unbounded `ci.slice` is UNKNOWN, never zero — zero is only
    // the answer for a host with no `ci.slice` at all.
    let parent = slice_bound_bytes(&ci);
    let children_total: Option<u64> = if children.is_empty() {
        None
    } else {
        children
            .iter()
            .map(|c| slice_bound_bytes(c))
            .try_fold(0u64, |acc, b| b.map(|b| acc.saturating_add(b)))
    };
    let total = match (parent, children_total) {
        (Some(p), Some(c)) => Some(p.min(c)),
        (Some(p), None) => Some(p),
        (None, c) => c,
    };
    match total {
        Some(bytes) => {
            let gib = bytes.div_ceil(1024 * 1024 * 1024);
            CiReservation::Bounded(gib.min(u64::from(u32::MAX)) as u32)
        }
        None => CiReservation::Unbounded,
    }
}

/// This host's [`CiReservation`].
fn probe_ci_reservation() -> CiReservation {
    if cfg!(target_os = "linux") {
        ci_reservation_from_root(std::path::Path::new("/sys/fs/cgroup"))
    } else {
        CiReservation::NoCgroup
    }
}

/// The `ci_reserved_gib` this runner publishes: the cgroup bound on Linux,
/// the CI job slots × [`CI_JOB_MEM_GIB`] where no cgroup can be read, and
/// `None` (omitted, so coord keeps its last stored agent count) when a CI
/// slice is unbounded. The slots are the node's configured or STATIC
/// partition, never the capacity model's current answer: the plan makes the
/// reservation one of the model's inputs (Phase 5), and feeding the model's
/// output back into it would move the reservation, and the agent cap derived
/// from it, inversely to load.
fn published_ci_reserved_gib(reservation: CiReservation, ci_jobs: u32) -> Option<u32> {
    match reservation {
        CiReservation::Bounded(gib) => Some(gib),
        CiReservation::Unbounded => None,
        CiReservation::NoCgroup => Some(ci_jobs.saturating_mul(CI_JOB_MEM_GIB)),
    }
}

/// Detect cpu_cores / memory_gb / disk_total_gb on the current host.
///
/// `cpu_cores` uses [`std::thread::available_parallelism`] which
/// respects cgroup CPU limits on Linux — closer to "what we actually
/// get to use" than physical core count. Falls back to sysinfo's
/// reported physical core count on platforms where `available_parallelism`
/// returns 0 (none observed but defensive).
pub fn detect_resources() -> Resources {
    use sysinfo::{Disks, System};

    let cpu_cores: u32 = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or_else(|_| {
            let sys = System::new_all();
            sys.cpus().len() as u32
        })
        .max(1);

    let mut sys = System::new();
    sys.refresh_memory();
    // sysinfo reports bytes. GiB = bytes / 2^30. Saturating math keeps
    // exotic platforms from panicking on overflow.
    let memory_gb: u32 = (sys.total_memory() / (1024 * 1024 * 1024)).min(u32::MAX as u64) as u32;

    // Disk: sum of all unique mountpoints. Per §3.4 the budget tracks
    // *available local* disk; on Windows that's typically C:\. We
    // dedupe by mount_point so RAID arrays exposed as one volume don't
    // double-count.
    let mut seen_mounts = std::collections::HashSet::<PathBuf>::new();
    let disks = Disks::new_with_refreshed_list();
    let mut disk_total_bytes: u64 = 0;
    for d in disks.list() {
        let mount: PathBuf = d.mount_point().to_path_buf();
        if seen_mounts.insert(mount) {
            disk_total_bytes = disk_total_bytes.saturating_add(d.total_space());
        }
    }
    let disk_total_gb: u64 = disk_total_bytes / (1024 * 1024 * 1024);

    Resources {
        cpu_cores,
        memory_gb,
        disk_total_gb,
    }
}

/// `~/.qontinui/machine.json` shape — mirrors
/// `bin/qontinui_profile.rs::DeviceFile` so we don't need to expose
/// it from the binary crate.
///
/// `device_id` is serde-aliased to `machine_id` so a pre-Phase-3
/// machine.json (which used the old field name) still deserializes
/// without manual migration.
#[derive(Debug, Clone)]
pub(crate) struct DeviceFile {
    pub(crate) device_id: String,
    hostname: String,
}

/// This machine's `machine.json`, through the ambient seam. `None` when the
/// file is missing or malformed.
pub(crate) fn load_machine_json() -> Option<qontinui_runner_lib::ambient::MachineJson> {
    let machine = qontinui_runner_lib::ambient::read_machine_json();
    machine.readable.then_some(machine)
}

/// [`load_machine_json`] narrowed to the shape the heartbeat, budget and tree
/// publishers require: BOTH `device_id` and `hostname` present (a blank
/// hostname counts as absent). They skip, with a warn, on `None`.
pub(crate) fn load_device_file() -> Option<DeviceFile> {
    let machine = load_machine_json()?;
    Some(DeviceFile {
        device_id: machine.device_id?,
        hostname: machine.hostname?,
    })
}

/// Canonical hostname: read from `~/.qontinui/machine.json`, falling
/// back to the OS hostname. All device-registration and heartbeat
/// surfaces should use this single source so the dashboard never shows
/// a stale or mismatched hostname for temp runners that share the
/// primary's `settings.json`.
pub fn canonical_hostname() -> Option<String> {
    load_device_file().map(|d| d.hostname).or_else(|| {
        hostname::get()
            .ok()
            .map(|h| h.to_string_lossy().to_string())
    })
}

/// The device's locally-held tenant bindings, as resolved for coord-side
/// requests. Phase 8a (plan 2026-07-02, D3/D4): the register heartbeat
/// sends the WHOLE set (`tenant_ids`) while the legacy single `tenant_id`
/// field keeps carrying the DEFAULT binding for older coords.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalBindingSet {
    /// The default binding — what the legacy `access_token` slot holds a
    /// JWT for, and what device-level single-tenant surfaces use.
    pub(crate) default_tenant: uuid::Uuid,
    /// Every locally-held binding (deduped; always contains
    /// `default_tenant`).
    pub(crate) tenant_ids: Vec<uuid::Uuid>,
    /// Which source answered — it decides which credential a request made on
    /// the strength of this set can present ([`Self::bearer_scope`]).
    pub(crate) source: BindingSource,
}

/// Where [`resolve_binding_set`] found the binding set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindingSource {
    /// `paired_user.json`.
    PairedUserFile,
    /// The legacy `access_token` slot's `tenant_id` claim.
    LegacySlotClaim,
    /// The per-tenant `device_jwt:<tenant>` slots' own claims — the
    /// last-resort source when the file is gone and the legacy slot is dead.
    TenantSlotClaims,
}

impl LocalBindingSet {
    /// The credential scope a device-level request resolved from this set
    /// presents. `Device` (the legacy slot) everywhere it can answer; when the
    /// set came from the per-tenant slots the legacy slot is by construction
    /// dead or empty, so `Device` would send the request unauthenticated —
    /// `Owned(default)` presents the default's own usable slot instead.
    pub(crate) fn bearer_scope(&self) -> crate::auth::TenantScope {
        match self.source {
            BindingSource::TenantSlotClaims => crate::auth::TenantScope::Owned(self.default_tenant),
            BindingSource::PairedUserFile | BindingSource::LegacySlotClaim => {
                crate::auth::TenantScope::Device
            }
        }
    }
}

/// Resolve the device's binding set for coord-side requests. Returns the
/// first hit:
///
/// 1. `paired_user.json` — the v2-migrated binding set (legacy files
///    yield their one synthesized entry); the default is
///    `default_tenant_id`/`tenant_id`.
/// 2. The legacy `access_token` JWT's `tenant_id` claim
///    ([`qontinui_runner_lib::pair::tenant_id_from_oauth_claim`]) — a usable
///    token's first, a present-but-dead one's otherwise (the historical
///    branch); the set is that single tenant. (The pre-8a opportunistic disk
///    backfill is gone — the register response's `tenant_ids`
///    reconciliation is the file's healer now, and per-tick resolution works
///    without the write-back.)
/// 3. `None` — no source has a tenant. Callers must skip the request.
///
/// Deliberately NO per-tenant-slot branch: every [`resolve_tenant_id`]
/// caller (slot leases and spawns, session attribution, coord registration)
/// stamps the answer on a write, and an arbitrary slot tenant — possibly one
/// coord has unbound — is the wrong thing to stamp (review round 2,
/// MEDIUM 2). The register heartbeat alone has that fallback:
/// [`resolve_heartbeat_binding_set`].
pub(crate) fn resolve_binding_set() -> Option<LocalBindingSet> {
    resolve_binding_set_with(&BindingSources::production())
}

/// [`resolve_binding_set`] over injected sources. Takes the SAME source set
/// the heartbeat does and deliberately never reads `slots`, `bound` or
/// `active` — so a test handing it panicking slot sources pins that the
/// non-heartbeat path cannot regain the slot fallback (review round 3).
pub(crate) fn resolve_binding_set_with(src: &BindingSources<'_>) -> Option<LocalBindingSet> {
    choose_binding_set(src.file, src.legacy, || None)
}

/// The register heartbeat's binding set: [`resolve_binding_set`]'s sources,
/// then — after a usable legacy claim and before a dead one — the per-tenant
/// slots' own claims ([`heartbeat_slot_fallback`]). Plan
/// `2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential`
/// review finding 1: with the file gone and the legacy slot dead, the
/// heartbeat was never sent, so `coord_bound_tenants.json` was never
/// re-stamped, the bound set aged to UNKNOWN, and the heal's Guard 1 refused
/// forever. The heartbeat presents the chosen default's own slot JWT
/// ([`LocalBindingSet::bearer_scope`]), the same tenant it sends as
/// `tenant_id`.
pub(crate) fn resolve_heartbeat_binding_set() -> Option<LocalBindingSet> {
    resolve_heartbeat_binding_set_with(&BindingSources::production())
}

/// [`resolve_heartbeat_binding_set`] over injected sources: the slot
/// candidates, coord's bound set and the active tenant are read only when
/// the file and a usable legacy claim both missed, and are fed to
/// [`heartbeat_slot_fallback`].
pub(crate) fn resolve_heartbeat_binding_set_with(
    src: &BindingSources<'_>,
) -> Option<LocalBindingSet> {
    choose_binding_set(src.file, src.legacy, || {
        let candidates = (src.slots)()?;
        heartbeat_slot_fallback(candidates, &(src.bound)(), (src.active)())
    })
}

/// Every source the two binding-set resolvers read, injectable so their
/// WIRING — which sources each consults, and what the heartbeat hands its
/// fallback — is testable without a credential store (review round 3).
/// [`BindingSources::production`] is the real set.
pub(crate) struct BindingSources<'a> {
    /// Branch 1: `paired_user.json`'s default + binding set.
    pub(crate) file: &'a dyn Fn() -> Option<(uuid::Uuid, Vec<uuid::Uuid>)>,
    /// Branch 2: the legacy slot's claim tenant and whether it is USABLE.
    pub(crate) legacy: &'a dyn Fn() -> Option<(uuid::Uuid, bool)>,
    /// Heartbeat only: tenants whose per-tenant slot holds a usable,
    /// self-naming JWT.
    pub(crate) slots: &'a dyn Fn() -> Option<Vec<uuid::Uuid>>,
    /// Heartbeat only: coord's recorded bound set.
    pub(crate) bound: &'a dyn Fn() -> qontinui_runner_lib::pair::CoordBoundTenantsRead,
    /// Heartbeat only: `machine.json`'s `active_tenant_id`.
    pub(crate) active: &'a dyn Fn() -> Option<uuid::Uuid>,
}

impl BindingSources<'static> {
    /// The real sources.
    pub(crate) fn production() -> Self {
        Self {
            file: &read_file_binding_source,
            legacy: &read_legacy_binding_source,
            slots: &read_slot_claim_candidates,
            bound: &qontinui_runner_lib::pair::coord_bound_tenants,
            active: &read_active_tenant,
        }
    }
}

/// Heartbeat source: the per-tenant slots' usable, self-naming tenants.
fn read_slot_claim_candidates() -> Option<Vec<uuid::Uuid>> {
    qontinui_runner_lib::pair::usable_slot_claim_tenants().map(|(_, candidates)| candidates)
}

/// Heartbeat source: `machine.json`'s `active_tenant_id`. A DIRECT pin read,
/// so it is classified in `commands::tenant::PIN_SURFACES`
/// (`register_heartbeat_slot_fallback_default`, live): `read_machine_json` is a
/// fresh file read, and this runs on every heartbeat that reaches the slot
/// fallback.
fn read_active_tenant() -> Option<uuid::Uuid> {
    qontinui_runner_lib::ambient::read_machine_json().active_tenant_uuid()
}

/// Branch 1 source: `paired_user.json`'s default + binding set.
fn read_file_binding_source() -> Option<(uuid::Uuid, Vec<uuid::Uuid>)> {
    let s = qontinui_runner_lib::pair::read_paired_tenant_id_from_disk()?;
    let default_tenant = uuid::Uuid::parse_str(s.trim()).ok()?;
    Some((
        default_tenant,
        qontinui_runner_lib::pair::read_paired_binding_tenant_ids(),
    ))
}

/// Branch 2 source: the legacy slot's claim tenant, and whether its token is
/// USABLE.
fn read_legacy_binding_source() -> Option<(uuid::Uuid, bool)> {
    let token = crate::auth::AuthManager::new()
        .get_access_token()
        .ok()
        .unwrap_or_default();
    if token.is_empty() {
        return None;
    }
    let claim = qontinui_runner_lib::pair::tenant_id_from_oauth_claim(&token)?;
    let tenant = uuid::Uuid::parse_str(claim.trim()).ok()?;
    Some((tenant, crate::auth::slot_jwt_is_usable(&token)))
}

/// The heartbeat's per-tenant-slot fallback over its inputs: `candidates`
/// are the tenants whose slot holds a usable, self-naming JWT.
///
/// - When coord's recorded bound set is `Known`, only candidates in it
///   survive — a slot for a tenant coord unbound is never heartbeated as.
///   When it is `Unknown`, every candidate is allowed: the heartbeat is the
///   very thing that re-stamps the set, so filtering on an unknown set would
///   rebuild the lockout this fallback ends.
/// - The default is `machine.json`'s `active_tenant_id` when it is among the
///   survivors, else the greatest id (deterministic).
///
/// `None` when no candidate survives.
pub(crate) fn heartbeat_slot_fallback(
    mut candidates: Vec<uuid::Uuid>,
    bound: &qontinui_runner_lib::pair::CoordBoundTenantsRead,
    active_tenant: Option<uuid::Uuid>,
) -> Option<(uuid::Uuid, Vec<uuid::Uuid>)> {
    if let qontinui_runner_lib::pair::CoordBoundTenantsRead::Known(set) = bound {
        candidates.retain(|t| set.contains(t));
    }
    candidates.sort();
    candidates.dedup();
    let default = active_tenant
        .filter(|a| candidates.contains(a))
        .or_else(|| candidates.last().copied())?;
    Some((default, candidates))
}

/// Pure-over-injected-sources core of [`resolve_binding_set`] and
/// [`resolve_heartbeat_binding_set`], so the branch order is testable
/// without a credential store. `file` is branch 1; `legacy` yields the
/// legacy slot's claim tenant and whether that token is USABLE; `slots` is
/// the heartbeat-only per-tenant-slot fallback (`|| None` everywhere else),
/// consulted after a usable legacy claim and before a dead one. Each source
/// is read only when every earlier branch missed.
pub(crate) fn choose_binding_set(
    file: impl FnOnce() -> Option<(uuid::Uuid, Vec<uuid::Uuid>)>,
    legacy: impl FnOnce() -> Option<(uuid::Uuid, bool)>,
    slots: impl FnOnce() -> Option<(uuid::Uuid, Vec<uuid::Uuid>)>,
) -> Option<LocalBindingSet> {
    if let Some((default_tenant, mut tenant_ids)) = file() {
        if !tenant_ids.contains(&default_tenant) {
            tenant_ids.insert(0, default_tenant);
        }
        return Some(LocalBindingSet {
            default_tenant,
            tenant_ids,
            source: BindingSource::PairedUserFile,
        });
    }
    let legacy = legacy();
    let single = |t: uuid::Uuid| LocalBindingSet {
        default_tenant: t,
        tenant_ids: vec![t],
        source: BindingSource::LegacySlotClaim,
    };
    if let Some((t, true)) = legacy {
        return Some(single(t));
    }
    if let Some((default_tenant, tenant_ids)) = slots() {
        return Some(LocalBindingSet {
            default_tenant,
            tenant_ids,
            source: BindingSource::TenantSlotClaims,
        });
    }
    legacy.map(|(t, _)| single(t))
}

/// Single-tenant convenience over [`resolve_binding_set`]: the DEFAULT
/// binding, for callers that stamp one tenant on a device-scoped write
/// (e.g. the git-ops fleet feed, the tree publisher's explicit
/// `tenant_id`, the WIP-attribution walker). Session-scoped callers get
/// their tenant from the owning session instead (Phase 8b).
pub(crate) fn resolve_tenant_id() -> Option<uuid::Uuid> {
    resolve_binding_set().map(|b| b.default_tenant)
}

/// Parse the authoritative `tenant_id` out of a successful
/// `POST /coord/devices/register` response body (the serialized
/// `DeviceStateRow`). Returns `None` when the body isn't JSON, has no
/// `tenant_id`, or it isn't a valid UUID — all of which the caller
/// treats as "nothing to heal this tick". Pure (no IO) so the heal's
/// extraction is unit-testable without an HTTP mock.
fn response_tenant_id(body: &str) -> Option<uuid::Uuid> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .as_ref()
        .and_then(|j| j.get("tenant_id"))
        .and_then(|v| v.as_str())
        .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok())
}

/// Dedupe the "coord reports a binding this runner holds no JWT for"
/// warning per tenant per process — the heartbeat ticks every 30s and
/// the heal (pair for that tenant) is operator-paced.
static COORD_ONLY_BINDINGS_WARNED: std::sync::OnceLock<
    std::sync::Mutex<std::collections::BTreeSet<uuid::Uuid>>,
> = std::sync::OnceLock::new();

/// Act on one heartbeat reconcile pass: log and `notify` when it changed local
/// binding state, then flag each binding only coord holds. The reconcile drops
/// bindings with no user action, so without the notify the tenant list and its
/// credential notes keep showing a binding the device has lost until the app
/// restarts. `notify` is a parameter so a test can count it; the heartbeat
/// passes [`crate::commands::web_integration::notify_tenant_bindings_changed`].
fn apply_binding_reconcile_report(
    report: qontinui_runner_lib::pair::BindingReconcileReport,
    notify: impl FnOnce(),
) {
    if report.changed() {
        info!(
            "fleet::heartbeat: reconciled bindings against coord \
             (dropped={:?} dropped_slots={:?} default_repointed={:?})",
            report.dropped, report.dropped_slots, report.default_repointed
        );
        notify();
    }
    for (t, slot) in report.coord_only {
        warn_coord_only_binding_once(t, slot);
    }
}

fn warn_coord_only_binding_once(tenant: uuid::Uuid, slot: qontinui_runner_lib::auth::SlotState) {
    let set = COORD_ONLY_BINDINGS_WARNED
        .get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let fresh = set.lock().map(|mut g| g.insert(tenant)).unwrap_or(false);
    if fresh {
        // The slot state is the whole of the operator's next move, and the
        // two are different moves (plan
        // `2026-09-17-device-holds-one-credential-slot-so-a-session-cannot-work-a-bound-tenant`
        // P0): an ABSENT slot was never issued, a PRESENT-BUT-DEAD one rotted.
        let heal = match slot {
            qontinui_runner_lib::auth::SlotState::PresentButDead => {
                "its device-JWT slot holds an expired or opaque token — the device-JWT \
                 refresher clears and re-derives it, or re-pair for that tenant"
            }
            qontinui_runner_lib::auth::SlotState::Unreadable => {
                "its device-JWT slot could not be READ — this is UNKNOWN, not a missing \
                 credential; check the credential store before re-pairing"
            }
            qontinui_runner_lib::auth::SlotState::Absent => {
                "the runner holds no device-JWT for it — pair for that tenant to enable \
                 its sessions"
            }
            // A USABLE slot only reaches this flag when the local binding
            // ENTRY is missing: the credential is fine, paired_user.json is
            // not. Saying "no device-JWT" there would send the operator after
            // the wrong thing.
            qontinui_runner_lib::auth::SlotState::Usable => {
                "paired_user.json carries no binding entry for it — the device-JWT slot \
                 is usable, so the next pairing for that tenant restores the entry"
            }
        };
        warn!(
            "fleet::heartbeat: coord reports this device bound to tenant {tenant} but {heal} \
             (slot={}). Logging once per tenant per process.",
            slot.label()
        );
    }
}

/// Dedupe the "tenant_id unresolvable" startup warning — the heartbeat
/// ticks every 30s so logging on every miss would flood the journal.
/// Fires exactly once per process lifetime; subsequent skips are silent
/// (the operator already saw the recovery hint).
static TENANT_ID_UNRESOLVABLE_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn warn_tenant_id_unresolvable_once() {
    if !TENANT_ID_UNRESOLVABLE_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        warn!(
            "fleet::heartbeat: tenant_id unresolvable (no paired_user.json::tenant_id, \
             no claim in cached device-token JWT); skipping all heartbeats until next runner \
             restart. Re-run `qontinui_profile device pair --tenant-id <uuid>` to recover."
        );
    }
}

/// Dedupe the "coord rejected our tenant_id as unknown" heartbeat warning.
/// coord returns HTTP 400 `{"error":"unknown_tenant", ...}` when our
/// tenant_id is not present in `coord.tenants`; the heartbeat ticks every 30s
/// so a stale `paired_user.json` would otherwise flood the journal forever.
/// Fires exactly once per process lifetime.
static UNKNOWN_TENANT_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Atomic gate behind [`warn_unknown_tenant_once`]: returns `true` exactly
/// once per process (the first caller), `false` thereafter. Factored out so
/// the once-per-process semantics are unit-testable without asserting on the
/// `warn!` side effect.
fn should_warn_unknown_tenant() -> bool {
    !UNKNOWN_TENANT_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
}

fn warn_unknown_tenant_once() {
    if should_warn_unknown_tenant() {
        warn!(
            "fleet::heartbeat: coord rejected this device's tenant_id as unknown \
             (not present in coord.tenants); heartbeats will keep being rejected \
             until paired_user.json carries a valid tenant_id. Re-run \
             `qontinui_profile device pair --tenant-id <uuid>` to recover. \
             Logging once per process."
        );
    }
}

/// Cache file for the last successful budget payload. Inspectable when
/// coord is unreachable; lets operators verify "what was advertised" from
/// the runner side without coord access. Path: `~/.qontinui/last_budget.json`.
fn last_budget_cache_path() -> Option<PathBuf> {
    qontinui_runner_lib::ambient::qontinui_dir().map(|d| d.join("last_budget.json"))
}

/// Wire shape of `POST /coord/devices/{device_id}/budget`.
///
/// Mirrors `qontinui_profile::register_with_coord`; both go through coord
/// HTTP, replacing the prior split between direct-PG fleet writes and
/// HTTP identity registration.
///
/// ## Ownership split: omission means "not mine"
///
/// `coord.devices` is ONE row per machine with TWO publishers writing it —
/// this runner and `qontinui-supervisor`, from separate processes. Each must
/// omit the columns it does not own:
///
/// | Column | Owner | This struct |
/// |--------|-------|-------------|
/// | `role` | supervisor (publishes `build`) | **absent — see below** |
/// | `max_concurrent_builds` | supervisor | **absent — see the capacity split below** |
/// | `max_concurrent_ci_jobs` | runner | always sent |
/// | `max_concurrent_agents` | runner | omitted for the Agent role (coord derives it); an explicit `0` for the Build role |
/// | `cpu_cores`, `memory_gb`, `disk_*` | neither — they describe the BOX | always sent by both |
///
/// Scoped to THIS payload. `ci_runner_labels` is also supervisor-owned but
/// travels on [`HeartbeatPayload`] to a different route with its own write
/// semantics, so it is governed elsewhere, not by this table.
///
/// The machine-resource fields are deliberately NOT omitted: both publishers
/// observe the same hardware and mean the same thing by it, so there is
/// nothing to disagree about. Omit only where the two writers disagree about a
/// field's *meaning*.
///
/// Omission is the only way to say "not mine", once coord's `upsert_budget`
/// writes `COALESCE($n, column)`: a value present on the wire overwrites, a
/// field ABSENT from the wire leaves the column alone. Sending a placeholder
/// `0` for a column you do not own is not "leave it alone" — it is a write of
/// zero, and that is exactly the 2026-07-28 outage mechanism (a `test-*`
/// runner published `max_concurrent_builds = 0` meaning "I have no opinion"
/// and un-elected the machine from the shadow lane for six days). The
/// supervisor carries the mirror-image bug on `max_concurrent_agents`.
///
/// ## Why `role` is not a field here at all
///
/// `coord.devices.role` is a single scalar, and on a dev workstation the
/// runner (`agent`) and the supervisor (`build`) alternate on it,
/// last-writer-wins — coord's own `fleet.rs` module doc records exactly this
/// collapse. Whenever the runner's `agent` is the most recent write, coord's
/// `build_dispatcher` (`WHERE role = 'build'`, two query sites) cannot see
/// this box as a build machine. Scoped precisely: this does NOT affect
/// `ci_dispatch`, which elects on capabilities + `max_concurrent_builds`, not
/// on `role`.
///
/// So the runner stops asserting `role` into the shared row. It is DELETED
/// rather than made `Option`-always-`None`, because a field with one reachable
/// value is dead weight that a future edit can silently re-arm. The local
/// [`MachineRole`] argument stays — it still decides whether the publish
/// asserts `max_concurrent_agents = 0` (Build) or leaves the count to coord
/// (Agent) — it simply no longer reaches the wire. Nothing in coord selects devices by
/// `role = 'agent'` (verified against `qontinui-coord` `ca46b12d`: the only
/// role predicates are `build_dispatcher`'s two `= 'build'` sites, and
/// `FLEET_COLUMNS` renders a NULL role as `'unknown'` for display), so the
/// runner gives up no capability by going silent here.
///
/// ## ⚠ Ordering constraint — this payload is AHEAD of coord
///
/// At `qontinui-coord` `ca46b12d`, `BudgetPublishRequest` declares **both**
/// `role: MachineRole` and `max_concurrent_builds: u32` as MANDATORY (its
/// `hostname` is the sole `#[serde(default)] Option`), and `upsert_budget`'s
/// SET clause `COALESCE`s only `hostname`. An axum `Json<T>` extractor
/// rejects a payload missing a mandatory field with **HTTP 422 before the
/// handler runs** — so against today's coord this struct 422s on every
/// publish, [`post_budget_with_retry`] burns all six attempts, and the device
/// falls out of the budget path entirely.
///
/// The coord-side prerequisite is therefore **two fields, not one**: `role`
/// AND `max_concurrent_builds` must each become optional-with-default and
/// `COALESCE($n, column)`. Making only `max_concurrent_builds` nullable still
/// 422s on the missing `role`. That change lands FIRST; this PR carries the
/// `coord:downstream-of` edge. Plan
/// `2026-08-03-per-instance-device-identity` §4 Phase 2. The coord side is
/// `qontinui-coord#1489`, which Option-izes every field of
/// `BudgetPublishRequest` and `COALESCE`s every corresponding `SET`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DeviceBudgetRequest {
    hostname: String,
    cpu_cores: i32,
    memory_gb: i32,
    disk_total_gb: i64,
    disk_reserved_gb: i64,
    /// `Some(0)` for the Build role ("no agents here"); OMITTED for the Agent
    /// role. coord derives the stored agent count from this publish's
    /// `memory_gb`, `cpu_cores` and `ci_reserved_gib` whether or not a count is
    /// sent, so the runner keeps no copy of coord's formula (plan
    /// `2026-11-05-one-free-resource-model-places-sessions-builds-and-ci`
    /// Phase 12; coord's half is `fleet::stored_max_concurrent_agents`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    max_concurrent_agents: Option<i32>,
    /// GiB of host memory this host's CI may take ([`published_ci_reserved_gib`]).
    /// coord derives the stored `max_concurrent_agents` from it, and OMITTED
    /// (an unbounded CI slice) means "unknown": coord then keeps its last
    /// stored value rather than reading CI as zero.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    ci_reserved_gib: Option<u32>,
    /// CI job slots — the column this runner unambiguously owns, read only by
    /// coord's `ci_dispatch` for devices advertising the `ci_node` capability.
    ///
    /// Always sent, never omitted, because this publisher is the column's SOLE
    /// authority and therefore has an opinion in both directions. When
    /// `ci_node` is disabled that opinion is an explicit `0`.
    ///
    /// That `0` is a RECORD, not a control, and the distinction is worth
    /// keeping straight: coord floors its capacity read at 1
    /// (`GREATEST(COALESCE(…), 1)`, the 2026-07-28 mitigation), so a zero does
    /// not itself remove this box from CI dispatch — the heartbeat-carried
    /// `ci_node` capability does that, and it is the live signal by design.
    /// What the `0` buys is legibility: an operator reading `GET /coord/fleet`
    /// can tell "the runner shipped and asserts zero" from "the runner has not
    /// shipped yet", which a NULL cannot express.
    ///
    /// No `skip_serializing_if`, deliberately: omission is the vocabulary of
    /// NON-ownership, which does not apply to a column this process owns.
    max_concurrent_ci_jobs: i32,
}

/// The 2026-06-03 fleet-heartbeat outage was undiagnosable from the WARN logs
/// because every failed tick printed the same opaque `reqwest` `Display` line.
/// The fix — walk the `source()` chain — is now shared rather than private
/// here: see [`crate::util::error_chain`] for the full history and for why
/// three copies of it was two too many.
use crate::util::error_chain::error_chain;

/// How a budget publish is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BudgetDelivery {
    /// The boot publish and the periodic re-assert: retried with backoff.
    Retry,
    /// A change-triggered publish on the sample loop: one attempt, so a
    /// failing budget route can never hold that loop for minutes.
    Once,
}

/// POST the budget payload — under [`BudgetDelivery::Retry`] with exponential
/// backoff (2s, 4s, 8s, 16s, 32s, 60s), under [`BudgetDelivery::Once`] one
/// attempt. Returns Ok on first success; returns Err with the last error if
/// every attempt fails. The caller decides whether to surface or swallow.
///
/// Per the runner-bootable-when-coord-down property, this is the ONLY
/// place we busy-wait on coord HTTP; the caller wraps this in
/// `publish_budget` which logs+swallows on failure.
async fn post_budget_with_retry(
    coord_base: &str,
    device_id: &str,
    body: &DeviceBudgetRequest,
    delivery: BudgetDelivery,
) -> Result<(), String> {
    let url = format!("{}/coord/devices/{}/budget", coord_base, device_id);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("reqwest client build: {e}"))?;
    let mut last_err = String::new();
    let backoff_ms: &[u64] = match delivery {
        BudgetDelivery::Retry => &[2_000, 4_000, 8_000, 16_000, 32_000, 60_000],
        BudgetDelivery::Once => &[0],
    };
    for (attempt, delay_ms) in backoff_ms.iter().enumerate() {
        // coord-tenant-scope(device): device_id (:481) is the only identity in scope; the budget row is device-keyed and coord's handler reads no tenant at all.
        match crate::auth::attach_device_auth(client.post(&url).json(body))
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(());
                }
                let body_text = resp
                    .text()
                    .await
                    .unwrap_or_else(|_| "<unable to read response body>".to_string());
                // Truncated like every sibling coord call site. A rejected
                // payload (e.g. a 422 from a coord that still declares a field
                // this runner now omits — see `DeviceBudgetRequest`) returns a
                // verbose body, and this error is re-logged on all six retry
                // attempts.
                let body_text: String = body_text.chars().take(200).collect();
                last_err = format!("POST {url} -> HTTP {status}: {body_text}");
            }
            Err(e) => {
                last_err = format!("POST {url} failed: {}", error_chain(&e));
            }
        }
        // Don't sleep after the final attempt.
        if attempt + 1 < backoff_ms.len() {
            warn!(
                "fleet::publish_budget: attempt {} failed ({}); retrying in {}s",
                attempt + 1,
                last_err,
                delay_ms / 1000
            );
            tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
        }
    }
    Err(last_err)
}

fn write_last_budget_cache(body: &DeviceBudgetRequest, device_id: &str) {
    let Some(path) = last_budget_cache_path() else {
        return;
    };
    let payload = serde_json::json!({
        "device_id": device_id,
        "captured_at": chrono::Utc::now().to_rfc3339(),
        "payload": body,
    });
    let pretty = match serde_json::to_vec_pretty(&payload) {
        Ok(b) => b,
        Err(e) => {
            tracing::debug!("fleet::publish_budget: cache serialize failed: {e}");
            return;
        }
    };
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::debug!("fleet::publish_budget: cache mkdir failed: {e}");
            return;
        }
    }
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, &pretty) {
        tracing::debug!("fleet::publish_budget: cache write failed: {e}");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        tracing::debug!("fleet::publish_budget: cache rename failed: {e}");
    }
}

/// May this runner instance publish the device budget?
///
/// `coord.devices` is keyed by the `device_id` in `~/.qontinui/machine.json`,
/// and every runner on the machine — primary, `test-*`, `named-*` — shares that
/// one file. Instance *settings* are path-isolated per instance
/// ([`crate::instance::scope_path`]); device *identity* is not. So a secondary's
/// budget publish does not describe a second device, it OVERWRITES the row
/// describing the machine, and coord's `upsert_budget` does
/// `SET max_concurrent_builds = $8` unconditionally — no COALESCE, no guard.
///
/// A pending coord change makes that column `COALESCE($n, column)`, which is
/// why [`DeviceBudgetRequest::max_concurrent_builds`] is an `Option` here (see
/// that struct's ordering constraint — it has NOT landed yet). **It will not
/// retire this guard.** COALESCE only protects a column a publisher
/// OMITS; a secondary still sends real values for every column it believes it
/// owns (`cpu_cores`, the `ci_reserved_gib` coord derives `max_concurrent_agents`
/// from, and — if `ci_node` is
/// enabled in its own instance settings — `max_concurrent_builds` too). The
/// two defences are complementary: omission says "not my column", the guard
/// says "not my row".
///
/// That is not hypothetical. On 2026-07-28T08:31:18Z a `test-9877` runner,
/// spawned for a verification job, read `ci_node.enabled` as false in its own
/// instance settings, published `max_concurrent_builds = 0` over the primary's
/// row, and exited. Coord's shadow-lane dispatcher requires capacity > 0, so it
/// elected no device for six days while the primary sat there heartbeating
/// `healthy`. ~/.qontinui/last_budget.json — also machine-wide, also not
/// instance-scoped — was overwritten with the same zero, so the operator's
/// offline lifeline agreed with the wrong value.
///
/// [`spawn_budget_republisher`] bounded that damage to one interval, but bounding
/// is not preventing: a long-lived secondary now RE-publishes its wrong value
/// every interval, flapping the column against the primary's republisher instead
/// of clobbering it once. This is the other half of the fix — the source of the
/// wrong value, which
/// `qontinui-dev-notes/investigation-results/2026-08-01-merge-train-anomalies-a-e.md`
/// item A lists as its second fix-surface bullet ("test/verification runners must
/// not publish the shared machine identity's budget").
///
/// Deliberately keyed on [`crate::instance::owns_shared_root_state`] rather than
/// [`crate::instance::is_secondary`]: `is_secondary` reads only
/// `QONTINUI_INSTANCE_NAME`, so a secondary the supervisor spawned without that
/// env var would read as PRIMARY and be allowed to write — the exact fail-open
/// the ownership helper exists to close. It is the same "may I own shared,
/// machine-wide state" question the umbrella-root `.mcp.json` writer asks, and
/// the device row is that kind of state.
///
/// Pure so the decision is testable without touching process-global env, which
/// races the parallel test harness.
///
/// ## Scope: every machine-scoped writer, not only the budget
///
/// The budget was the writer that caused the 2026-07-28 outage, but it is not
/// the only one addressing the shared `coord.devices` row. Three more send
/// machine-scoped state and are gated on this same predicate:
///
/// * the device **heartbeat** — machine-scoped end to end. `served_git_sha` is
///   the sharpest field on it: coord's `runner_served_sha` gate predicate reads
///   that column, so a secondary built from a different ref makes coord believe
///   the MACHINE serves that build. `claude_code_available` gates auditor spawn
///   routing, and the capture/monitor counters are per-process.
/// * the **tree publisher** — `coord.primary_trees` rows keyed by this device,
///   describing repos walked from `QONTINUI_ROOT`.
/// * the **worktree census** — `POST /coord/worktree-census/{device_id}`,
///   device-keyed by its own module doc. A secondary's walk would overwrite the
///   machine's inventory with its own view, and reclaim/reaper decisions act on
///   whichever landed last. Nothing is lost by gating: the primary's walk sees
///   the same filesystem, including worktrees a secondary created.
/// * the **fs backstop** — `POST /coord/fs/observations` tagged
///   `source=canonical_drift`, device-keyed. It scans the SHARED canonical
///   checkouts (the same governed set the census walks), so every instance on
///   the box observes identical drift and a secondary can only duplicate an
///   alarm already attributed to the machine.
/// * the **runner reports** sent through [`status_report`]: the
///   `POST /coord/status` keys that coord turns into alerts
///   (`runner_database`, once coord Phase 2 lists it). A secondary's report
///   would raise or clear an alert on the primary's device, so a secondary
///   omits the key. It never posts a `null`, which coord reads as a
///   deletion. NOT gated yet: `coord_credential`, also a
///   runner-report key coord alerts on. Its publisher
///   (`mcp/device_jwt_refresher.rs` `publish_coord_credential_status`)
///   predates [`status_report`] and consults no guard.
///
/// Deliberately ONE predicate rather than one per writer. The lesson of the
/// outage it fixes is that a rule keyed in a single place gets missed by the
/// next mechanism that needs it.
///
/// For the same reason, each writer is gated at the point its state leaves the
/// process, not merely where its periodic task is spawned. The census makes the
/// distinction concrete: `spawn_census` is not its only trigger, so its guard
/// also sits in `ChunkPoster::resolve_dest` — see that function for why a
/// spawn-only guard was routable-around via the survey's `?refresh=1`.
pub(crate) fn machine_state_publish_allowed(owns_shared_root_state: bool) -> bool {
    owns_shared_root_state
}

/// Build the budget payload from explicit inputs.
///
/// Pure over its arguments — no env, no settings read, no clock — so the
/// ownership split it encodes is assertable on `serde_json::to_value` without
/// a live request. That matters here specifically: the field this decides is
/// the one whose wrong value caused the 2026-07-28 six-day shadow-lane outage,
/// and an env-driven assertion would flake against the parallel harness (see
/// `instance::primary_keeps_the_unscoped_path`).
///
/// The one decision it makes: **`ci_node` disabled ⇒ `max_concurrent_ci_jobs`
/// is `0`.** That is an assertion of zero CI slots, not a placeholder, and it
/// is sent — this runner is the sole authority on that column, so silence would
/// leave a stale non-zero standing.
///
/// Note the asymmetry with `max_concurrent_builds`, which this payload no
/// longer carries at all: omission is the vocabulary of NON-ownership. A
/// publisher that owns a column speaks in both directions; one that does not
/// own it stays silent, because under `COALESCE($n, column)` a value on the
/// wire overwrites and a `0` is a write of zero — the 2026-07-28 mechanism.
///
/// `role` is consumed here (Build asserts `max_concurrent_agents = 0`, Agent
/// leaves the count to coord) but deliberately never
/// reaches the payload — see [`DeviceBudgetRequest`] for why the supervisor
/// owns that column.
///
/// `suggested` is the CI node's suggestion for an unset capacity, resolved by
/// the caller ([`crate::ci_node::host_sizing::suggested_concurrent_builds_now`]:
/// the capacity model's Lane B total when it answers, else the static formula)
/// so this function stays pure; `host` gives the static partition the
/// reservation is sized from.
#[allow(clippy::too_many_arguments)]
fn build_budget_request(
    hostname: &str,
    role: MachineRole,
    resources: Resources,
    disk_reserved_gb: u64,
    ci: &crate::settings::CiNodeSettings,
    host: crate::ci_node::host_sizing::HostCapacity,
    suggested: u32,
    ci_reservation: CiReservation,
) -> DeviceBudgetRequest {
    let (ci_jobs, reserved_jobs) = if ci.enabled {
        (
            ci.configured_or(suggested),
            ci.configured_or(crate::ci_node::host_sizing::suggested_concurrent_builds(
                host,
            )),
        )
    } else {
        (0, 0)
    };
    let ci_reserved_gib = published_ci_reserved_gib(ci_reservation, reserved_jobs);
    DeviceBudgetRequest {
        hostname: hostname.to_string(),
        cpu_cores: resources.cpu_cores.min(i32::MAX as u32) as i32,
        memory_gb: resources.memory_gb.min(i32::MAX as u32) as i32,
        disk_total_gb: resources.disk_total_gb.min(i64::MAX as u64) as i64,
        disk_reserved_gb: disk_reserved_gb.min(i64::MAX as u64) as i64,
        max_concurrent_agents: match role {
            // coord derives the count from the sizes and `ci_reserved_gib`
            // (and keeps its last stored value when the reservation is
            // omitted), so the Agent role sends none.
            MachineRole::Agent => None,
            MachineRole::Build => Some(0),
        },
        ci_reserved_gib,
        // `ci.max_concurrent_builds` is the RUNNER-LOCAL settings key
        // (`ci_node.max_concurrent_builds`; unset ⇒ `suggested`) — resolved
        // through the same accessor `ci_node/admission.rs` admits against
        // (`CiNodeSettings::configured_or`). The capacity model's answer moves
        // between budget periods, so the republisher re-publishes whenever this
        // number changes (`spawn_budget_republisher`): the advertised number
        // trails the admitted one by at most one sample interval. It is
        // deliberately not renamed. It is operator-visible, and the split is
        // about which coord COLUMN carries the number, not about what the node
        // calls its own capacity. `host` and `suggested` are passed in rather
        // than probed here so this function stays pure over its arguments.
        max_concurrent_ci_jobs: ci_jobs.min(i32::MAX as u32) as i32,
    }
}

/// Publish this runner's owned budget columns to `coord.devices` via `POST
/// /coord/devices/{device_id}/budget`. The `role` argument decides whether
/// the publish asserts `max_concurrent_agents = 0` but is NOT published — see [`DeviceBudgetRequest`].
///
/// Best-effort: failures log a warning and return Ok(()) so they don't break
/// startup.
///
/// `disk_reserved_gb` defaults to 0 in Phase 1 — Phase 5 of the
/// fleet plan will add per-device overrides for system + non-fleet
/// reservation. Callers can pass a non-zero value if their config
/// already knows the reservation.
///
/// Phase 3 (Unified Devices Registry): this replaces the prior direct-PG
/// UPSERT on `coord.machines` with a coord HTTP call. The exponential-backoff
/// retry + last-budget cache (see module docs) preserve the
/// runner-bootable-when-coord-down property of the old direct-PG path.
///
/// Takes no `PgDb`. The pool argument was vestigial from the direct-PG era and
/// unread since Phase 3 moved the write to coord HTTP; this is the "follow-up
/// cleanup PR" its doc comment promised. Dropping it also removes the reason
/// [`spawn_budget_republisher`] needed a separate pool-free entry point — it
/// runs on the `fleet-heartbeat` thread, which holds no `PgDb`.
///
/// **Only the instance that owns shared machine-wide state publishes.** See
/// [`machine_state_publish_allowed`] for why a secondary must not.
pub async fn publish_budget(
    role: MachineRole,
    resources: Resources,
    disk_reserved_gb: u64,
) -> Result<(), String> {
    publish_budget_with(role, resources, disk_reserved_gb, BudgetDelivery::Retry).await
}

/// [`publish_budget`] with its delivery chosen ([`BudgetDelivery`]).
async fn publish_budget_with(
    role: MachineRole,
    resources: Resources,
    disk_reserved_gb: u64,
    delivery: BudgetDelivery,
) -> Result<(), String> {
    if !machine_state_publish_allowed(crate::instance::owns_shared_root_state()) {
        info!(
            instance = ?crate::instance::instance_name(),
            "fleet::publish_budget: this runner is a SECONDARY instance — skipping budget publish \
             so it cannot clobber the shared device row (see `machine_state_publish_allowed`)."
        );
        return Ok(());
    }

    let device = match load_device_file() {
        Some(d) => d,
        None => {
            warn!(
                "fleet::publish_budget: ~/.qontinui/machine.json missing — \
                 run `qontinui_profile device init` to register identity. Skipping budget publish."
            );
            note_ci_jobs_unpublishable();
            return Ok(());
        }
    };

    let device_id_uuid = match uuid::Uuid::parse_str(&device.device_id) {
        Ok(id) => id,
        Err(e) => {
            warn!(
                "fleet::publish_budget: machine.json device_id is not a valid UUID ({e}). Skipping."
            );
            note_ci_jobs_unpublishable();
            return Ok(());
        }
    };
    let device_id_str = device_id_uuid.to_string();

    let ci = crate::settings::get_ci_node_settings();
    let host = crate::ci_node::host_sizing::probe();
    // The capacity model is read only when its answer is used: a CI node
    // with no explicit capacity (`configured_or_suggested_builds` reads
    // nothing for an explicit one). A disabled node publishes 0 CI jobs and
    // `build_budget_request` ignores `suggested`, so it reads no model and logs
    // no D9 records for a consumer that is off on this box.
    let suggested = if ci.enabled {
        ci.configured_or_suggested_builds(host)
    } else {
        0
    };
    let body = build_budget_request(
        &device.hostname,
        role,
        resources,
        disk_reserved_gb,
        &ci,
        host,
        suggested,
        probe_ci_reservation(),
    );

    // Cache the payload regardless of whether the POST succeeds — this is
    // the operator's lifeline when coord is unreachable.
    write_last_budget_cache(&body, &device_id_str);

    let coord_base = match connected_coord_base() {
        Some(b) => b,
        None => {
            warn!(
                "fleet::publish_budget: active profile has no coord_url; skipping budget publish (cache written)"
            );
            note_ci_jobs_unpublishable();
            return Ok(());
        }
    };

    match post_budget_with_retry(&coord_base, &device_id_str, &body, delivery).await {
        Ok(()) => {
            // Recorded only once coord took it: a failed publish leaves the
            // old value, so `advertised_ci_jobs_changed` retries on the next
            // sample tick with one attempt (`BudgetDelivery::Once`).
            record_advertised_ci_jobs(body.max_concurrent_ci_jobs);
            // Columns this runner does NOT own are named as `not published`,
            // so the ownership split is visible in the log rather than
            // inferable only from the wire. Silence about which fields were
            // sent is what made 2026-07-28 opaque.
            info!(
                "fleet::publish_budget: device_id={device_id_str} hostname={} \
                 local_role={}(not published) cpu_cores={} memory_gb={} disk_total_gb={} \
                 max_concurrent_agents={} max_concurrent_ci_jobs={} \
                 max_concurrent_builds=(not published, supervisor-owned)",
                device.hostname,
                role.as_str(),
                body.cpu_cores,
                body.memory_gb,
                body.disk_total_gb,
                body.max_concurrent_agents
                    .map_or_else(|| "(coord derives)".to_string(), |n| n.to_string()),
                body.max_concurrent_ci_jobs
            );
            Ok(())
        }
        // A one-attempt change publish fails again on every sample tick until
        // coord takes it (its value stays unrecorded), so it logs at debug:
        // warning per tick would flood the log while coord is down. The
        // retried boot publish and the periodic re-assert keep the warning.
        Err(e) if delivery == BudgetDelivery::Once => {
            tracing::debug!(
                "fleet::publish_budget: one-attempt change publish failed ({e}); \
                 next sample tick retries, payload cached at ~/.qontinui/last_budget.json"
            );
            Ok(())
        }
        Err(e) => {
            warn!(
                "fleet::publish_budget: terminal failure after retries ({e}); \
                 runner continues, payload cached at ~/.qontinui/last_budget.json"
            );
            // Return Ok so callers don't treat HTTP unreachability as fatal.
            // The boot-when-coord-down property is the load-bearing contract.
            Ok(())
        }
    }
}

/// Convenience: detect + publish in one call with default reservations.
/// Used from `main.rs::run_app()`.
pub async fn publish_on_startup(role: MachineRole) {
    let resources = detect_resources();
    if let Err(e) = publish_budget(role, resources, 0).await {
        warn!("fleet::publish_on_startup failed (non-fatal — runner still boots): {e}");
    }
}

/// Re-publish cadence for [`spawn_budget_republisher`], in seconds.
/// Overridable via `COORD_BUDGET_REPUBLISH_SECS`, floored at 60s.
pub(crate) const BUDGET_REPUBLISH_DEFAULT_SECS: u64 = 600;

/// Resolve the re-publish interval, applying the 60s floor.
fn budget_republish_secs() -> u64 {
    std::env::var("COORD_BUDGET_REPUBLISH_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(BUDGET_REPUBLISH_DEFAULT_SECS)
        .max(60)
}

/// The `max_concurrent_ci_jobs` the last SUCCESSFUL budget publish carried;
/// [`CI_JOBS_NEVER_PUBLISHED`] = none yet in this process,
/// [`CI_JOBS_UNPUBLISHABLE`] = none, because a publish found nothing to
/// publish to.
static ADVERTISED_CI_JOBS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(CI_JOBS_NEVER_PUBLISHED);
const CI_JOBS_NEVER_PUBLISHED: i64 = -1;
const CI_JOBS_UNPUBLISHABLE: i64 = -2;

fn record_advertised_ci_jobs(jobs: i32) {
    ADVERTISED_CI_JOBS.store(i64::from(jobs), std::sync::atomic::Ordering::Relaxed);
}

/// A publish returned without POSTing (no device identity, no coord base):
/// mark "never published" as unpublishable, so [`ci_jobs_publish_owed`] does
/// not re-run a publish that has nowhere to go on every sample tick. A value a
/// successful publish recorded is left alone.
fn note_ci_jobs_unpublishable() {
    let _ = ADVERTISED_CI_JOBS.compare_exchange(
        CI_JOBS_NEVER_PUBLISHED,
        CI_JOBS_UNPUBLISHABLE,
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Has the CI node's capacity moved off what the last successful budget
/// publish advertised? With the capacity model (plan
/// `2026-11-05-one-free-resource-model-places-sessions-builds-and-ci` Phase 7)
/// an unset capacity changes with the box's load, and coord's `ci_dispatch`
/// places against the advertised column, so a change is re-published on the
/// next sample tick rather than at the next budget period. Takes `ci_state`'s
/// lock through the model's read; the republisher holds no lock.
fn advertised_ci_jobs_changed() -> bool {
    let ci = crate::settings::get_ci_node_settings();
    let now = if ci.enabled {
        ci.configured_or_suggested_builds(crate::ci_node::host_sizing::probe())
    } else {
        0
    };
    let advertised = ADVERTISED_CI_JOBS.load(std::sync::atomic::Ordering::Relaxed);
    ci_jobs_publish_owed(advertised, now, ci.enabled)
}

/// Is a CI-capacity publish owed, given what the last successful publish
/// advertised ([`ADVERTISED_CI_JOBS`]), the capacity `now`, and whether the
/// node is enabled? A changed capacity is owed. So is an enabled node's
/// capacity that NO publish has carried yet: a failed boot publish leaves
/// nothing recorded, and without this its CI capacity waited a full budget
/// period for the re-assert (review round 5 on qontinui-runner#2921). A
/// disabled node with nothing recorded owes nothing here, and neither does a
/// box with nowhere to publish to: the periodic re-assert covers both. If the
/// boot publish is still on its retry ladder, the tick's one attempt overlaps
/// it, and should the older boot body land last, the recorded value differs
/// from `now` and the next tick corrects it. PURE.
fn ci_jobs_publish_owed(advertised: i64, now: u32, ci_enabled: bool) -> bool {
    if advertised == CI_JOBS_NEVER_PUBLISHED {
        return ci_enabled;
    }
    if advertised < 0 {
        return false;
    }
    advertised != i64::from(now.min(i32::MAX as u32))
}

/// Periodically re-assert this device's budget, so a clobbered or stale
/// `coord.devices` row self-heals instead of persisting until the next reboot.
///
/// ## Why this exists
///
/// The budget publish used to be a one-shot at boot, and the heartbeat never
/// touches the budget columns — so whatever `coord.devices` held after startup
/// was frozen for the process's lifetime. Two properties made that fragile:
/// coord's `upsert_budget` does `SET max_concurrent_builds = $8`
/// unconditionally (no COALESCE, no guard — a pending coord change makes it
/// `COALESCE`d, but only against OMISSION, see [`DeviceBudgetRequest`]), and
/// every runner instance on this machine — including the `test-*`/`named-*`
/// ones the supervisor spawns — shares one `~/.qontinui/machine.json`, hence
/// one `device_id`.
///
/// On 2026-07-28T08:31:18Z those combined: a test runner spawned for a
/// verification job read `ci_node.enabled` as false in its own instance
/// settings, published `max_concurrent_builds = 0` over the primary's row, and
/// exited. Coord's shadow-lane dispatcher requires capacity > 0, so it elected
/// no device for the next six days while the primary sat there heartbeating
/// `healthy`. Nothing recovered it because nothing re-published.
///
/// A periodic re-assert bounds that damage to one interval. The other half —
/// stopping a sibling instance from writing the wrong value in the first place —
/// is [`machine_state_publish_allowed`], which is also why this is a no-op on a
/// secondary: re-asserting on a 10-minute timer from an instance that must not
/// write at all would just flap the column against the primary's republisher.
///
/// Runs on the caller's runtime; `main.rs` puts it on the dedicated
/// `fleet-heartbeat` thread rather than `fleet-publishers`, so the sweep tasks
/// that block that runtime for minutes at a time (the 2026-06-03 heartbeat
/// starvation) cannot stall the re-assert either.
///
/// ## It also drives the resource sampler (plan §A1/§A2)
///
/// [`resource_sample::publish_once`] rides this loop rather than getting a
/// timer of its own, for two reasons that point the same way:
///
/// 1. **The gate.** Every runner on the box shares one `machine.json`, hence
///    one `device_id`, so a `test-*` runner's samples would be
///    indistinguishable from the primary's while describing a different
///    workload — and coord's allocator reads them. The early return above is
///    the same shared-machine-state ownership check that protects the budget
///    column; hanging the sampler off it inherits that rather than restating it.
/// 2. **One periodic publisher.** A second timer is a second thing to reason
///    about at 3 a.m.
///
/// The two payloads keep **separate cadences**: the loop ticks on the sample
/// interval (30s, jittered) and re-asserts the budget only once its own,
/// much slower deadline has passed. The budget is an *authoritative column*
/// coord's dispatchers read as declared capacity; a sample is an *observation*
/// that ages out. Re-asserting an authoritative value fast buys nothing and
/// multiplies the blast radius of a wrong one. The budget's effective cadence
/// therefore has up to one sample interval of granularity error (600s becomes
/// 600–630s), which is immaterial for a self-heal loop and is the price of not
/// running two timers.
///
/// One exception, and it is a CHANGE, not a re-assert: when the CI node's
/// capacity moves off what the last successful publish advertised (the
/// capacity model's answer follows the box's load —
/// [`advertised_ci_jobs_changed`]), the budget is published on that tick with
/// ONE attempt ([`BudgetDelivery::Once`]), so a failing budget route costs a
/// tick at most one request timeout and never the retry ladder; a failure
/// leaves the advertised value unrecorded, so the next tick tries again. An
/// enabled CI node whose boot publish failed counts as changed too
/// ([`ci_jobs_publish_owed`]), so its capacity reaches coord on the next tick.
pub fn spawn_budget_republisher(role: MachineRole) {
    if !machine_state_publish_allowed(crate::instance::owns_shared_root_state()) {
        info!(
            instance = ?crate::instance::instance_name(),
            "fleet::budget_republisher: SECONDARY instance — not starting. Only the instance that \
             owns shared machine-wide state re-asserts the device budget."
        );
        return;
    }
    let budget_secs = budget_republish_secs();
    let sample_secs = resource_sample::sample_interval_secs();
    info!(
        "fleet::budget_republisher: starting, budget_interval={budget_secs}s \
         resource_sample_interval={sample_secs}s"
    );
    // Supervised (plan 2026-09-03-…-supervisor Phase 4). The SECONDARY gate
    // above runs once, before the spawn, so a rebuilt loop can never start on
    // an instance the gate refused; `next_budget` is rebuilt per run.
    crate::worker_supervisor::spawn_supervised_with_heartbeat(
        "fleet.budget_republisher",
        move |hb| async move {
            // Sleep-per-iteration rather than `tokio::time::interval`, because the
            // sample cadence is jittered. It keeps `MissedTickBehavior::Skip`
            // semantics for free: a tick that ran long simply delays the next one,
            // never a catch-up burst of POSTs against a coord that was slow.
            //
            // The boot publish already ran on the publishers thread, so neither
            // payload fires immediately — the first sample lands one sample
            // interval in, the first re-assert one full budget period in.
            let mut next_budget = tokio::time::Instant::now() + Duration::from_secs(budget_secs);
            // The computer reporter (identity, services, events) rides this
            // same gated loop — no timer or gate of its own. Rebuilt per
            // supervised run; its durable state lives on disk.
            let mut reporter = computer::Reporter::new();
            // Pressure stops are NOT delivered here: they are per-instance, so
            // `pressure_stop::spawn_flusher` runs on every instance, ungated.
            loop {
                tokio::time::sleep(resource_sample::jittered_sleep(sample_secs)).await;
                hb.tick();

                // Observation lane: best-effort, never retried, never fatal.
                // A kill tick adds at most 3 s + 5 s here: the reporter waits
                // out its journal lookahead, then reads under a 5 s deadline
                // (`slice_oom::collect_from`).
                let _ = resource_sample::publish_once().await;
                reporter.tick().await;

                // The CI node sizes its concurrency from coord's capacity
                // model (plan 2026-11-05-one-free-resource-model-places-
                // sessions-builds-and-ci Phase 7) and reads the cached row
                // synchronously; this keeps it warm on the one periodic
                // publisher rather than a timer of its own (coord is asked
                // only when the kept read is stale — `fleet_capacity`).
                if crate::settings::get_ci_node_settings().enabled {
                    crate::ci_node::host_sizing::refresh_model().await;
                    // A cap the model raised re-admits what it deferred.
                    crate::ci_node::admission::drain_deferred_on_cap_rise();
                }

                let due = tokio::time::Instant::now() >= next_budget;
                let delivery = if due {
                    BudgetDelivery::Retry
                } else if advertised_ci_jobs_changed() {
                    BudgetDelivery::Once
                } else {
                    continue;
                };
                // Authoritative lane. Resources are re-detected each time: disk
                // fills, and the ci_node settings this derives
                // `max_concurrent_builds` from can change while the runner is up
                // (the setting is designed to need no restart —
                // `ci_node/subscription.rs` re-reads it every loop).
                let resources = detect_resources();
                match publish_budget_with(role, resources, 0, delivery).await {
                    Err(e) if due => {
                        warn!("fleet::budget_republisher: re-publish failed (will retry): {e}")
                    }
                    // A change publish that failed is retried on the next
                    // tick (its value stays unrecorded), so it logs quietly.
                    Err(e) => tracing::debug!(
                        "fleet::budget_republisher: CI capacity change publish failed \
                         (next tick retries): {e}"
                    ),
                    Ok(()) => {}
                }
                if due {
                    next_budget = tokio::time::Instant::now() + Duration::from_secs(budget_secs);
                }
            }
        },
    );
}

// =============================================================================
// HTTP heartbeat to coord (plan 2026-05-18-push-aware-fleet-liveness.md §5).
//
// The HTTP `publish_budget` path above covers the budget columns only, and
// only from the instance that owns shared machine-wide state. To keep
// `coord.devices.last_seen_at` fresh under coord's new push-aware liveness
// model, the runner periodically POSTs `{device_id, hostname}` to coord's
// `/coord/devices/register` endpoint. The handler's UPSERT refreshes
// `last_seen_at` and `COALESCE`s a previously-advertised `health_url`, so
// heartbeating from the runner side is a clean, side-effect-free refresh.
//
// The HTTP heartbeat path is intentionally additive: it tolerates missing
// identity, missing profile, or network failure with `info!`/`warn!` and a
// retry on the next tick.
//
// Phase 3 (Unified Devices Registry) renames: the heartbeat now uses the
// `DeviceFile` struct + `load_device_file` helper from §3.2 above, and the
// URL flipped from `/coord/machine/register` to `/coord/devices/register`
// to match `register_with_coord` in `bin/qontinui_profile.rs`.
// =============================================================================

// =============================================================================
// Capture-backend telemetry bridge (plan 2026-06-07-fleet-capture-backend-
// telemetry.md, work item 1).
//
// The capture-backend counters live on `ApiState`
// (`vision_capture_preview_count` / `vision_monitor_crop_count` /
// `vision_last_fallback`, `mcp/types.rs:282/285/292`), constructed in
// `mcp_api::start_server` deep inside the Tauri setup. The 30s device
// heartbeat (`heartbeat_to_coord`) is a free fn on its own dedicated OS
// thread (`main.rs`), spawned BEFORE `ApiState` exists — so it can't hold
// an `Arc<ApiState>`. Mirror the `CLAUDE_PROBE_CACHE` static pattern: publish
// clones of just the three telemetry handles into a process-global `OnceLock`
// when `ApiState` is built; the heartbeat reads them per-tick. Clones of
// `Arc<Atomic*>`/`Arc<Mutex<_>>` share the live counters the capture path
// bumps, so the heartbeat always reports the current cumulative values.
// =============================================================================

/// Process-global clones of the capture-backend telemetry handles, published
/// by [`publish_capture_telemetry_handles`] when `ApiState` is constructed.
/// `None` until then (e.g. early boot, or unit tests that never build the MCP
/// state) — the heartbeat then reports zero/absent, which is the honest
/// "no captures observed" value.
static CAPTURE_TELEMETRY: std::sync::OnceLock<CaptureTelemetryHandles> = std::sync::OnceLock::new();

/// Read-only clones of the three `ApiState` capture-backend telemetry handles
/// the device heartbeat reports. Shares the live `Arc`s the capture path bumps.
#[derive(Clone)]
pub struct CaptureTelemetryHandles {
    /// Cumulative WebView2 CapturePreview frames since process start.
    pub capture_preview_count: Arc<std::sync::atomic::AtomicU64>,
    /// Cumulative monitor-crop fallback frames since process start.
    pub monitor_crop_count: Arc<std::sync::atomic::AtomicU64>,
    /// Reason + timestamp of the most recent fallback this session, or `None`.
    pub last_fallback: Arc<std::sync::Mutex<Option<(String, chrono::DateTime<chrono::Utc>)>>>,
}

/// Publish the capture-backend telemetry handles for the device heartbeat to
/// read. Called once from `ApiState` construction (`mcp_api::start_server`).
/// Idempotent: a second call (e.g. a re-init) is silently ignored — the first
/// set of live handles wins, which is correct since `ApiState` is built once.
pub fn publish_capture_telemetry_handles(handles: CaptureTelemetryHandles) {
    let _ = CAPTURE_TELEMETRY.set(handles);
}

/// Snapshot the current capture-backend telemetry for one heartbeat tick.
/// Returns `(preview_count, crop_count, last_fallback_at)`; all zero/`None`
/// before `ApiState` publishes its handles. `last_fallback_at` is the RFC3339
/// timestamp of the most recent fallback (the reason string stays runner-local
/// — only the timestamp rides the wire, per the privacy posture: no content).
fn capture_telemetry_snapshot() -> (u64, u64, Option<chrono::DateTime<chrono::Utc>>) {
    use std::sync::atomic::Ordering;
    match CAPTURE_TELEMETRY.get() {
        Some(h) => {
            let preview = h.capture_preview_count.load(Ordering::Relaxed);
            let crop = h.monitor_crop_count.load(Ordering::Relaxed);
            let last = h
                .last_fallback
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|(_, at)| *at));
            (preview, crop, last)
        }
        None => (0, 0, None),
    }
}

// =============================================================================
// Renderer-memory telemetry (plan
// `2026-06-09-runner-renderer-memory-watchdog-and-twin-slo`, Phase 3.1).
//
// Exactly the `CAPTURE_TELEMETRY` shape above, and for exactly the same reason:
// the producer (`crate::renderer_watchdog`, spawned from the Tauri `setup`
// hook) and the publisher (`ApiState` construction inside
// `mcp_api::start_server`, spawned from that same hook) appear in either order,
// and the 30s device heartbeat runs on its own OS thread that predates both. So
// the handles are `Arc`s the watchdog owns, cloned into a process-global
// `OnceLock` here and read per-tick.
// =============================================================================

/// Process-global clones of the renderer-memory watchdog's telemetry handles,
/// published by [`publish_renderer_memory_handles`] when `ApiState` is
/// constructed. `None` until then (early boot, or a unit test that never builds
/// the MCP state) — the heartbeat then reports an honest zero baseline, which
/// coord's `NOT NULL DEFAULT 0` columns make observable as "nothing sampled
/// yet", never as "the renderer shrank to zero".
static RENDERER_MEMORY: std::sync::OnceLock<RendererMemoryHandles> = std::sync::OnceLock::new();

/// Read-only clones of the renderer-memory watchdog's live handles. Shares the
/// `Arc`s the watchdog stores each sample into, so the heartbeat always reports
/// the most recent sample rather than a copy taken at publish time.
///
/// The field set is the watchdog's, not this module's — the value is built by
/// [`crate::renderer_watchdog::heartbeat_handles`], which owns the underlying
/// state.
#[derive(Clone)]
pub struct RendererMemoryHandles {
    /// Total WebView2 working set — the whole `msedgewebview2.exe` descendant
    /// subtree, and NOT this process — as of the watchdog's most recent sample.
    /// The runner's own working set is [`Self::own_process_bytes`]; it is
    /// deliberately outside this total, because a reload cannot reclaim it and a
    /// detector that counted it was measuring the wrong quantity.
    pub latest_ws_bytes: Arc<std::sync::atomic::AtomicU64>,
    /// Cumulative completed self-heals (a reload or recreate the recovery
    /// ladder actually verified) since this process started.
    pub reload_total: Arc<std::sync::atomic::AtomicU64>,
    /// Latched when the reload budget is spent and memory is still breaching —
    /// "a leak the reload can't outrun" (plan §6 Q3/Q7).
    pub storming: Arc<std::sync::atomic::AtomicBool>,
    /// The most recent per-process breakdown. Pids, a coarse process kind, byte
    /// counts and a first-seen stamp — **no path, no command line, no window
    /// title** (plan §6 Q6: no content on the wire).
    pub processes: Arc<Mutex<Vec<crate::renderer_watchdog::ProcessSample>>>,
    /// Unix ms at which the values above were last published from a READABLE
    /// sample; 0 before the first one. Three bare numbers with no age cannot
    /// distinguish a watchdog that died an hour ago from a live one reading a
    /// healthy plateau — the same reason `last_capture_fallback_at` exists.
    pub sampled_at_unix_ms: Arc<std::sync::atomic::AtomicU64>,
    /// The runner's own working set at that sample. DIAGNOSTIC: reported so an
    /// operator can see the quantity `latest_ws_bytes` excludes, never summed
    /// into it.
    pub own_process_bytes: Arc<std::sync::atomic::AtomicU64>,
    /// How many WebView2 descendants the last sample could NOT read. A partial
    /// sample understates `latest_ws_bytes`, so the count travels with it rather
    /// than being dropped on the floor.
    pub unreadable_processes: Arc<std::sync::atomic::AtomicU64>,
}

/// Publish the renderer-memory handles for the device heartbeat to read. Called
/// once from `ApiState` construction (`mcp_api::start_server`), beside
/// [`publish_capture_telemetry_handles`]. Idempotent: the first set of live
/// handles wins, exactly as for the capture pair.
pub fn publish_renderer_memory_handles(handles: RendererMemoryHandles) {
    let _ = RENDERER_MEMORY.set(handles);
}

/// One heartbeat tick's worth of renderer-memory telemetry.
///
/// A struct rather than the tuple this used to be: the plan's own §3.2 records
/// what a run of same-typed positional values costs (21 positional parameters on
/// coord's `register_device`, six `Option<i64>`/`Option<bool>` in a row, where a
/// transposition compiles silently and writes one device's memory into another
/// column). Two `u64`s and an `Option<u64>` here are the same hazard in
/// miniature.
#[derive(Debug, Clone, PartialEq)]
struct RendererMemorySample {
    /// Total WebView2 subtree working set. NOT including the runner itself.
    total_ws_bytes: u64,
    reload_total: u64,
    storming: bool,
    processes: Vec<crate::renderer_watchdog::ProcessSample>,
    /// When the three above were last sampled. `None` = never — UNKNOWN, spelled
    /// as an absence rather than as an epoch.
    sampled_at_unix_ms: Option<u64>,
    /// The runner's own working set, diagnostic only.
    own_process_bytes: u64,
    /// Descendants the sample could not read — the amount by which
    /// `total_ws_bytes` may understate reality.
    unreadable_processes: u64,
}

/// Snapshot the current renderer-memory telemetry for one heartbeat tick.
///
/// All zero/false/empty/`None` before the handles are published, and equally
/// before the watchdog's first sample lands. That zero is a BASELINE, not a
/// measurement — the same posture as [`capture_telemetry_snapshot`], and the
/// reason the watchdog itself treats an unreadable sample as UNKNOWN and neither
/// publishes it nor pushes it into the detector ring. `sampled_at_unix_ms` is
/// what lets a reader tell the two apart.
fn renderer_memory_snapshot() -> RendererMemorySample {
    renderer_memory_snapshot_from(RENDERER_MEMORY.get())
}

/// Pure half of [`renderer_memory_snapshot`], so BOTH arms — published handles
/// and the pre-publish baseline — are testable deterministically. A test that
/// could observe only whichever arm the process happened to be in would start
/// passing for the wrong reason the first time anything else published handles.
fn renderer_memory_snapshot_from(handles: Option<&RendererMemoryHandles>) -> RendererMemorySample {
    use std::sync::atomic::Ordering;
    match handles {
        Some(h) => {
            // Owned by the heal path rather than by a sample, so they are read
            // outside the group below: a fresh reload count beside the sample
            // before it is correct, not torn.
            let reloads = h.reload_total.load(Ordering::Relaxed);
            let storming = h.storming.load(Ordering::Relaxed);
            // The five SAMPLE fields are read as a GROUP, under the same lock
            // `renderer_watchdog::publish_sample` writes them under, so the
            // total, the breakdown, the own-WS figure, the unreadable count and
            // the stamp all come from ONE sample or none. Read as bare atomics
            // beside a separately-locked vector, a heartbeat landing mid-publish
            // could pair a new total with the PREVIOUS breakdown — a
            // `renderer_memory_bytes` that does not reconcile with
            // `renderer_processes`, which is an invariant this payload promises.
            //
            // A poisoned lock must not cost the whole heartbeat: `into_inner`,
            // exactly as the writer does.
            let (processes, bytes, own_process_bytes, unreadable_processes, stamp) = {
                let g = match h.processes.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                (
                    g.clone(),
                    h.latest_ws_bytes.load(Ordering::Relaxed),
                    h.own_process_bytes.load(Ordering::Relaxed),
                    h.unreadable_processes.load(Ordering::Relaxed),
                    h.sampled_at_unix_ms.load(Ordering::Relaxed),
                )
            };
            RendererMemorySample {
                total_ws_bytes: bytes,
                reload_total: reloads,
                storming,
                processes,
                // 0 is "never sampled", and it is reported as an absence rather
                // than as 1970.
                sampled_at_unix_ms: (stamp > 0).then_some(stamp),
                own_process_bytes,
                unreadable_processes,
            }
        }
        None => RendererMemorySample {
            total_ws_bytes: 0,
            reload_total: 0,
            storming: false,
            processes: Vec::new(),
            sampled_at_unix_ms: None,
            own_process_bytes: 0,
            unreadable_processes: 0,
        },
    }
}

// =============================================================================
// CI-node label detection (plan 2026-07-15-runner-as-ci-node-migration,
// Phase 0). Labels advertise warmth + platform so coord's Phase-3 selection
// can prefer a device with the repo already checked out:
//   repo:<basename>  — one per git repo directory under QONTINUI_ROOT
//   os:<windows|linux|macos>
//   rust:<channel>   — from the first rust-toolchain.toml among those repos
//   node:<major>     — from `node --version`
// Cached for 5 minutes: the scan walks QONTINUI_ROOT and shells out to
// `node --version`, which is wasteful on the 30s heartbeat cadence (same
// posture as CLAUDE_PROBE_CACHE above).
// =============================================================================

static CI_NODE_LABEL_CACHE: Mutex<Option<(Vec<String>, std::time::Instant)>> = Mutex::new(None);

/// TTL shared by every host-fact probe cache on the heartbeat path
/// (`CI_NODE_LABEL_CACHE` and `HOST_CAPABILITY_CACHE`): the probes walk
/// `QONTINUI_ROOT`, stat PATH entries and shell out, which is wasteful on the
/// 30s heartbeat cadence. 300s is well inside coord's 5-minute liveness
/// window, so a retracted capability (plan
/// `2026-09-01-gate-continuation-dispatch-is-capability-blind`) is withdrawn
/// from `coord.devices.capabilities` within one TTL.
const HOST_PROBE_TTL: Duration = Duration::from_secs(300);

/// Cached CI-node label set for the heartbeat. Detection failures degrade to
/// fewer labels, never an error — a device with no node on PATH simply lacks
/// the `node:` label.
fn ci_node_labels() -> Vec<String> {
    {
        if let Ok(g) = CI_NODE_LABEL_CACHE.lock() {
            if let Some((labels, taken)) = g.as_ref() {
                if taken.elapsed() < HOST_PROBE_TTL {
                    return labels.clone();
                }
            }
        }
    }
    let labels = detect_ci_node_labels_now();
    if let Ok(mut g) = CI_NODE_LABEL_CACHE.lock() {
        *g = Some((labels.clone(), std::time::Instant::now()));
    }
    labels
}

fn detect_ci_node_labels_now() -> Vec<String> {
    let repos = crate::agent_runtime::qontinui_root_dir()
        .map(|root| scan_git_repo_basenames(&root))
        .unwrap_or_default();
    let rust_channel = crate::agent_runtime::qontinui_root_dir()
        .and_then(|root| first_rust_toolchain_channel(&root, &repos));
    build_ci_node_labels(
        &repos,
        current_os_label(),
        rust_channel,
        node_major_version(),
    )
}

/// Pure label assembly (unit-tested without disk or subprocesses).
fn build_ci_node_labels(
    repo_basenames: &[String],
    os: &str,
    rust_channel: Option<String>,
    node_major: Option<u32>,
) -> Vec<String> {
    let mut labels: Vec<String> = repo_basenames.iter().map(|r| format!("repo:{r}")).collect();
    labels.push(format!("os:{os}"));
    if let Some(ch) = rust_channel {
        labels.push(format!("rust:{ch}"));
    }
    if let Some(major) = node_major {
        labels.push(format!("node:{major}"));
    }
    labels
}

fn current_os_label() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// Sorted basenames of every direct child of `root` that is a git repo
/// (contains `.git` as a dir or file — worktrees use a `.git` FILE).
/// Dot-prefixed dirs (`.ci-worktrees`, `.wt-target-*`, …) are skipped.
fn scan_git_repo_basenames(root: &std::path::Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if path.join(".git").exists() {
            out.push(name.to_string());
        }
    }
    out.sort();
    out
}

/// The `channel` value of the first `rust-toolchain.toml` found among the
/// given repos (sorted order ⇒ deterministic). `None` when no repo pins one.
fn first_rust_toolchain_channel(root: &std::path::Path, repos: &[String]) -> Option<String> {
    for repo in repos {
        let path = root.join(repo).join("rust-toolchain.toml");
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(ch) = parse_rust_toolchain_channel(&text) {
            return Some(ch);
        }
    }
    None
}

/// Extract `toolchain.channel` from a rust-toolchain.toml body.
fn parse_rust_toolchain_channel(text: &str) -> Option<String> {
    let value: toml::Value = toml::from_str(text).ok()?;
    value
        .get("toolchain")?
        .get("channel")?
        .as_str()
        .map(|s| s.to_string())
}

// ── Bounded subprocess execution ─────────────────────────────────────────────
//
// Everything in this file that shells out does so from a periodic driver — the
// 30s heartbeat, the 60s tree publisher, the 300s auto-fresh engine — through
// `spawn_blocking`. Before the 2026-08-30 fix these were bare
// `Command::output()` calls, so one wedged `git` (an `index.lock`, a
// credential prompt, an unreachable remote) removed a blocking-pool thread
// from the pool PERMANENTLY, on every tick, until `spawn_blocking` stopped
// scheduling and the runner wedged. `git_out` / `git_out_net` are the bounded
// replacements: same `io::Result<Output>` shape, so every caller's existing
// arms are unchanged, but a child that overruns is killed, reaped, and
// reported as `Err(ErrorKind::TimedOut)`.

/// Budget for a LOCAL git command (`rev-parse`, `status`, `symbolic-ref`,
/// `rev-list`, `ls-files`, `log`, `switch`, `merge --ff-only`, `branch -D`).
///
/// A healthy call is milliseconds even on a large repo; the hang class is an
/// `index.lock` held by a concurrent git, which clears in seconds if at all.
/// 60s absorbs a genuinely busy tree.
///
/// **It does NOT "stay inside the 60s publisher tick"** — an earlier version of
/// this comment claimed that, and it is arithmetically false. [`publish_tree_state`]
/// walks every governed repo SEQUENTIALLY, issuing ~8 [`git_out`] calls plus one
/// [`git_out_net`] each, so one tick's worst case is
/// `repos x (8 x 60s + 300s)` — well over an hour on this fleet, not 60s. A
/// SINGLE hung local git already consumes the entire tick on its own.
///
/// What makes that survivable is not the budget, it is the driver: the publisher's
/// interval uses [`tokio::time::MissedTickBehavior::Skip`], so an overrunning tick
/// coalesces the missed ones instead of queueing them, and the work sits on the
/// blocking pool rather than a reactor worker. So the failure mode of a wedged
/// repo is a STALE tree-state report, not a re-wedge — but size any new budget
/// here against `repos x budget`, never against the tick.
const FLEET_GIT_LOCAL_TIMEOUT: Duration = Duration::from_secs(60);

/// Budget for a git command that crosses the NETWORK (`fetch`, `pull`).
///
/// Larger than [`FLEET_GIT_LOCAL_TIMEOUT`] because a legitimate fetch on a
/// stale repo over a slow link can take minutes and killing a healthy one
/// would make the publisher never converge. It is still a bound: an
/// unreachable remote or a wedged transport can no longer hold the thread.
const FLEET_GIT_NETWORK_TIMEOUT: Duration = Duration::from_secs(300);

/// Budget for a non-git external tool probe (`node --version`).
const FLEET_TOOL_TIMEOUT: Duration = Duration::from_secs(20);

/// Budget for an operator-configured auto-fresh shell command — see
/// [`run_build_command`] for why this one is measured in minutes.
///
/// It means two different things on the two doors, and both are bounds on the
/// CALLING THREAD, never on the child: for a `build_command` it is how long the
/// build may run before it is declared wedged and its tree reaped; for a
/// `start_command` ([`start_app_command`]) nothing is ever killed, so it is only
/// how long we watch to see whether the server exits on its own before
/// reporting it as running.
const AUTO_FRESH_SHELL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Bounded stand-in for `no_window("git").args(args).output()`, for LOCAL
/// commands. See the module note above.
fn git_out(args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(args);
    crate::process_helpers::output_with_timeout(cmd, FLEET_GIT_LOCAL_TIMEOUT)
}

/// [`git_out`] for commands that talk to a remote — [`FLEET_GIT_NETWORK_TIMEOUT`].
fn git_out_net(args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(args);
    crate::process_helpers::output_with_timeout(cmd, FLEET_GIT_NETWORK_TIMEOUT)
}

/// `node --version` → major version (e.g. `v20.11.1` → 20). `None` when
/// node is not on PATH or the output is unparseable.
fn node_major_version() -> Option<u32> {
    let mut cmd = crate::process_helpers::no_window("node");
    cmd.arg("--version");
    // Bounded: reached from the 30s heartbeat (behind a 300s TTL cache). A
    // wedged `node` shim used to park the heartbeat's blocking thread for good.
    let out = crate::process_helpers::output_with_timeout(cmd, FLEET_TOOL_TIMEOUT).ok()?;
    if !out.status.success() {
        return None;
    }
    parse_node_major(&String::from_utf8_lossy(&out.stdout))
}

/// Parse a `node --version` string (`v20.11.1`) to its major component.
fn parse_node_major(raw: &str) -> Option<u32> {
    raw.trim()
        .trim_start_matches('v')
        .split('.')
        .next()?
        .parse()
        .ok()
}

// =============================================================================
// Host capability advertisement (plan
// `2026-09-01-gate-continuation-dispatch-is-capability-blind`, Phase 3).
//
// Coord picks the device for a gate continuation out of
// `coord.devices.capabilities`, and that column is written by NOTHING but this
// heartbeat. Until this phase it carried at most the bare `ci_node` token, so
// the pick was capability-blind: a PowerShell verification job was dispatched
// to a Debian box with no `pwsh`, reported `spawned`, and did nothing.
//
// Vocabulary is the `key:value` grammar `build_ci_node_labels` already emits —
// `os:linux`, `shell:powershell`, `runtime:docker`, `runtime:webview`. The bare
// `ci_node` token stays bare on purpose: eight shipped
// `capabilities @> '["ci_node"]'::jsonb` filters in coord's `ci_dispatch.rs`
// read it, and `ci:node` would break all of them for zero capability gain.
//
// The memory tiers `mem_ge_<N>` (N in `MEMORY_TIERS_GIB`: 8..256 GiB,
// cumulative) are the second exception to that grammar, after bare `ci_node`,
// and deliberately so: plan
// `2026-10-02-fleet-machine-roles-workhorse-bench-ci-node` A6 fixes the
// spelling as the wire contract `canonical_repos.ci_node_required_capabilities`
// seeds name, and coord's `@>` containment needs no grammar. Total memory is
// read once per process (`resource_guard::host_capacity`), not behind
// `HOST_PROBE_TTL`.
//
// `runtime:webview` was added by plan
// `2026-09-09-continuation-dispatch-fails-silently-three-times-in-four` Phase 2.
// That plan named the root cause of its 21 `spawn_failed: no Tauri AppHandle`
// continuations as a MISSING VOCABULARY TERM: coord's
// `continuation.required_capabilities` matcher already existed, but nothing in
// this set distinguished a device that can open a VISIBLE terminal from one
// that cannot, so a headless runner was not mis-targeted by a bug — it was
// untargetable-away by construction.
//
// ⚠️ THIS HALF ADVERTISES; IT DOES NOT YET EXCLUDE, so none of those 21
// failures is fixed by this code alone. `required_capabilities` is entirely
// caller-supplied at gate registration, coord derives nothing from a
// continuation's `presentation`, and an empty slice is a tautology in
// `gates::device_has_capabilities` — so every continuation registered today
// still dispatches to a headless runner exactly as before. The exclusion
// arrives only when a registration names this token. Advertise-before-require
// is the correct ordering (a requirement naming a token no device advertises
// would strand every dispatch), not a claim that the defect is closed.
//
// Two properties this section exists to hold:
//
//   * The host facts are advertised WHETHER OR NOT CI-node mode is enabled.
//     Continuation dispatch has nothing to do with CI; gating them on
//     `ci.enabled` would leave the defect open on every non-CI device, which is
//     most of the fleet. Only `ci_node` itself stays conditional.
//   * A probe failure degrades to FEWER tokens, never an error — the same
//     posture as `ci_node_labels()`. A wedged `docker` costs the probe its
//     bounded budget and yields "no docker", not a failed heartbeat.
//
// The SLOW probes (PATH stat, `docker version`) are cached behind
// `HOST_PROBE_TTL` (300s) so the 30s tick never re-stats PATH or re-spawns
// `docker version`. The webview probe deliberately is NOT — see
// `webview_runtime_available`.
// =============================================================================

/// Results of the two SLOW host probes — the ones worth a 300s TTL because
/// they touch the filesystem or spawn a subprocess.
#[derive(Debug, Clone, Copy)]
struct SlowHostProbes {
    powershell: bool,
    docker: bool,
    /// `claude` resolves to a launchable executable ([`claude_launchable`]).
    claude: bool,
}

static SLOW_HOST_PROBE_CACHE: Mutex<Option<(SlowHostProbes, std::time::Instant)>> =
    Mutex::new(None);

/// Cached results of the slow host probes.
///
/// Separate cache slot from `CI_NODE_LABEL_CACHE` (same TTL) because the two
/// sets have different lifetimes on the wire: these ride every heartbeat, the
/// CI labels ride only while CI-node mode is on.
fn slow_host_probes() -> SlowHostProbes {
    {
        if let Ok(g) = SLOW_HOST_PROBE_CACHE.lock() {
            if let Some((probes, taken)) = g.as_ref() {
                if taken.elapsed() < HOST_PROBE_TTL {
                    return *probes;
                }
            }
        }
    }
    // Uncached one-shot: stats PATH and spawns `docker version`.
    let probes = SlowHostProbes {
        powershell: powershell_on_path(),
        docker: docker_daemon_answers(),
        claude: claude_launchable(),
    };
    if let Ok(mut g) = SLOW_HOST_PROBE_CACHE.lock() {
        *g = Some((probes, std::time::Instant::now()));
    }
    probes
}

/// The probed host-fact capability set — `os:*`, `runtime:*`, the webview
/// token, plus `svc:imagegen` when the local image upstream declares an
/// image-output model ([`imagegen_probe`]; plan
/// `2026-10-13-image-generation-and-visual-judgment`, Phase 25). Deliberately
/// WITHOUT the credential-presence family: that one is joined in
/// [`heartbeat_capabilities`] only, so a caller asking for host facts (tests
/// among them) can never start a live `gh` / `aws` probe.
///
/// Plus `gpu:cuda` / `gpu:vram:<GiB>` when a CUDA-capable NVIDIA GPU is
/// measured (plan `2026-09-30-the-fleet-machine-is-not-a-first-class-coord-entity-and-coord-has-no-resource-model`,
/// amendment 2026-10-01 item 4), from the same cached reading the computer
/// reporter publishes as `coord.computers.gpus`. While that reading is
/// UNKNOWN the tokens keep the last known one for one more reading period
/// (so a single slow `nvidia-smi` does not withdraw `gpu:cuda`), but never
/// while an `nvidia-smi` is wedged; with nothing known, nothing is
/// advertised.
///
/// The image probe is an HTTP request and the GPU probe a bounded
/// `nvidia-smi` run on a cache miss, so this function BLOCKS: the heartbeat
/// assembles its capability base ([`heartbeat_device_capabilities`], which
/// reaches this) on the blocking pool.
fn host_capabilities() -> Vec<String> {
    let mut caps = assemble_host_capabilities(
        current_os_label(),
        slow_host_probes(),
        webview_runtime_available(),
        host_mem_total_bytes(),
    );
    caps.extend(imagegen_probe::capability_tokens());
    caps.extend(android_device_probe::capability_tokens());
    caps.extend(computer::gpu::capability_tokens(
        computer::gpu::host_gpus_for_capabilities().as_deref(),
    ));
    caps.extend(acp_agent_capabilities(
        &crate::settings::get_ai_settings().acp_agents,
        |program| crate::acp_session::resolve_program(program).is_some(),
    ));
    caps
}

/// Prefix of the ACP-agent capability token: one `acp:<id>` per `acp_agents`
/// entry this runner can actually launch.
///
/// The spelling is frozen like [`WEBVIEW_RUNTIME_CAPABILITY`]: coord derives
/// `required_capabilities += ["acp:<id>"]` from a continuation's
/// `harness: {"acp": "<id>"}` and places it only on a device advertising that
/// token, so a respelling silently un-places every ACP continuation, with
/// nothing red on either side.
pub const ACP_AGENT_CAPABILITY_PREFIX: &str = "acp:";

/// `acp:<id>` for every `acp_agents` entry whose program `launchable` accepts
/// (plan `2026-11-13-acp-client-lane-for-acp-native-clis`, Design decision 3).
///
/// Pure over the settings map and the probe, like [`build_host_capabilities`];
/// kept out of that function only because it takes the whole map and the probe,
/// which would change twelve unrelated call sites. An id that cannot be spelled
/// as a capability token (empty, or carrying whitespace, `:` or a comma) is
/// never advertised — it could not be asked for either, since coord splits
/// `key:value` — and an entry whose program does not resolve is not advertised:
/// a device that cannot launch the agent must not be placed work for it.
fn acp_agent_capabilities(
    agents: &std::collections::BTreeMap<String, crate::settings::AcpAgentSettings>,
    launchable: impl Fn(&str) -> bool,
) -> Vec<String> {
    agents
        .iter()
        .filter(|(id, cfg)| {
            !id.is_empty()
                && !id
                    .chars()
                    .any(|c| c.is_whitespace() || c == ':' || c == ',' || c.is_control())
                && launchable(&cfg.program)
        })
        .map(|(id, _)| format!("{ACP_AGENT_CAPABILITY_PREFIX}{id}"))
        .collect()
}

/// [`host_capabilities`] minus the image probe, from the probes' results:
/// the [`build_host_capabilities`] set plus the condition-check token, which
/// two of the probes decide together. Pure, so a test can hand it every
/// combination a real host produces.
fn assemble_host_capabilities(
    os: &str,
    slow: SlowHostProbes,
    webview: bool,
    mem_total_bytes: Option<u64>,
) -> Vec<String> {
    let mut caps =
        build_host_capabilities(os, slow.powershell, slow.docker, webview, mem_total_bytes);
    caps.extend(condition_secret_substitution_capability(
        webview,
        slow.claude,
    ));
    caps
}

/// The heartbeat's host capability set: [`host_capabilities`] plus the
/// credential-presence family — `probes:cred`, `cred:gh`, `cred:aws-sts` and
/// the regional tokens coord's catalogue names — read from its own cache (see the section header above
/// [`CRED_PROBES_MARKER`]); that read never blocks on a probe. Called only by
/// `heartbeat_to_coord`, on the blocking pool. The other caller of
/// [`cred_capabilities`] is [`heartbeat_join_failure_capabilities`], which runs
/// on the async worker, so that read must stay non-blocking.
fn heartbeat_capabilities() -> Vec<String> {
    let mut caps = host_capabilities();
    caps.extend(cred_capabilities());
    caps
}

/// The host's TOTAL physical memory in bytes, or `None` when it could not be
/// read.
///
/// Reuses the shipped, once-per-process `resource_guard::host_capacity` probe
/// (`ci_node::host_sizing::probe` behind a `OnceLock`) rather than adding a
/// third sysinfo reader, so the heartbeat's tiers and the resource guard judge
/// the same `MemTotal`. Total memory does not change under a live process, so
/// the process-lifetime cache costs nothing a TTL would buy back.
///
/// `None` advertises NO `mem_ge_*` token — never a guess. That is the
/// fail-closed direction for a repo requiring a tier (plan
/// `2026-10-02-fleet-machine-roles-workhorse-bench-ci-node` A6): the device is
/// simply not electable for it.
fn host_mem_total_bytes() -> Option<u64> {
    let total = crate::resource_guard::host_capacity().mem_bytes;
    if total.is_none() {
        // debug!, the same posture as the other host probes' "not advertised"
        // arms: an unreadable MemTotal is a standing property of a locked-down
        // host, and the heartbeat asks every 30s.
        debug!("host_capabilities: total physical memory unreadable — no mem_ge_* tier advertised");
    }
    total
}

/// The memory tiers, in GiB (1 GiB = 1024^3 bytes), for which the heartbeat
/// advertises a `mem_ge_<N>` capability token (plan
/// `2026-10-02-fleet-machine-roles-workhorse-bench-ci-node` A6 / D10).
///
/// * **Cumulative.** A host advertises EVERY tier it meets, not just the
///   highest — a 48 GiB host sends `mem_ge_8`, `mem_ge_16` and `mem_ge_32` — so
///   a repo listing `mem_ge_32` in `canonical_repos.ci_node_required_capabilities`
///   matches it through coord's plain `capabilities @> required` containment
///   filter, with no numeric comparison anywhere in coord.
/// * **Coarse powers of two.** A small RAM change (a module added, a VM resized
///   by a few GiB) does not churn the capability vector, and adjacent tiers are
///   a factor of two apart, which is what makes the tolerance below safe.
/// * **The spelling is a wire contract.** Respelling a token, or removing a
///   tier, silently un-targets every repo that requires it, with nothing red on
///   either side.
const MEMORY_TIERS_GIB: [u64; 6] = [8, 16, 32, 64, 128, 256];

/// Prefix of the memory-tier capability token: `mem_ge_<N>` for N in
/// [`MEMORY_TIERS_GIB`].
const MEMORY_TIER_CAPABILITY_PREFIX: &str = "mem_ge_";

/// How far below a tier's nominal size the reported total may fall and still
/// meet it, in percent.
///
/// **Why a tolerance at all.** The OS never reports the nominal DIMM size: the
/// firmware, a hardware-reserved range and an integrated GPU's carve-out are
/// subtracted first. A "16 GB" laptop reports ~15.6 GiB (`MemTotal`
/// 16,375,488 KiB, the shape `resource_sample`'s fixtures carry), and a strict
/// `total >= 16 GiB` would place it in the 8 GiB tier alongside machines with
/// half its memory — the opposite of what the operator means by "a 16 GB
/// machine".
///
/// **Why 10%.** It absorbs the usual firmware/iGPU reservation (a few percent
/// of the nominal size) while staying far from the tier below: tiers are 2x
/// apart, so a host is placed in tier N only if its total is at least 90% of
/// N's nominal size — the "nominally that size" case the tolerance exists for.
/// Common non-power-of-two configurations (12, 24, 48, 96, 192 GiB) all sit
/// below the 90% line of the tier above them and stay in the tier below.
///
/// **A runner inside WSL2 or a VM** reports the VM's allocation (WSL2 defaults
/// to half the host), not the host's, and advertises that tier. That is the
/// intended answer: it is the memory a build there actually gets.
const MEMORY_TIER_TOLERANCE_PERCENT: u64 = 10;

/// The cumulative `mem_ge_<N>` tokens a host with `mem_total_bytes` of total
/// physical memory meets. Pure.
///
/// A host meets tier N iff `total >= N GiB * (100 - MEMORY_TIER_TOLERANCE_PERCENT) / 100`
/// (see [`MEMORY_TIER_TOLERANCE_PERCENT`] for why not a strict `>= N GiB`).
/// `None` (memory unreadable) yields no tokens.
fn memory_tier_capabilities(mem_total_bytes: Option<u64>) -> Vec<String> {
    const GIB: u128 = 1024 * 1024 * 1024;
    let Some(total) = mem_total_bytes else {
        return Vec::new();
    };
    // u128 so `total * 100` cannot overflow for any u64 total.
    let total_pct = u128::from(total) * 100;
    MEMORY_TIERS_GIB
        .iter()
        .filter(|&&tier| {
            total_pct >= u128::from(tier) * GIB * u128::from(100 - MEMORY_TIER_TOLERANCE_PERCENT)
        })
        .map(|tier| format!("{MEMORY_TIER_CAPABILITY_PREFIX}{tier}"))
        .collect()
}

/// The capability token asserting this device has a usable webview runtime and
/// can therefore open a VISIBLE terminal.
///
/// **Spelling, and why it is fixed.** `runtime:` is the namespace
/// `runtime:docker` already established for "a runtime this device can host
/// work on", and `webview` is the exact noun the failing call site uses —
/// `agent_runtime.rs`'s `run_continuation_terminal` reports
/// `no Tauri AppHandle (runner has no webview runtime)`. So the observed
/// diagnosis and the token a registration would have to name to exclude the
/// device are the same word, with no translation step between reading a
/// `spawn_failed` row and knowing which capability to require.
///
/// **The wire contract it is INTENDED for, which nothing exercises yet.** The
/// half that would exclude a headless device is a continuation registered with
/// `continuation.required_capabilities: ["runtime:webview"]`, which coord then
/// matches by containment against `coord.devices.capabilities` — the column
/// this heartbeat is the only writer of. That matcher is shipped and this
/// spelling is verbatim-compatible with it, but `required_capabilities` is
/// caller-supplied at registration, coord derives nothing from a continuation's
/// `presentation`, and no registration names this token today (see the
/// "ADVERTISES; DOES NOT YET EXCLUDE" note in the section header above). So
/// this is a contract offered, not a contract in force.
///
/// Treat the spelling as frozen anyway: the moment a registration DOES name it,
/// respelling here silently un-targets that registration, with nothing going
/// red on either side. Do not.
///
/// One token rather than a dispatcher special-case, deliberately: it
/// generalizes to every presentation-requiring continuation (and to device
/// classes this fleet does not have yet), where a carve-out in the dispatcher
/// would need re-deciding per continuation kind.
pub const WEBVIEW_RUNTIME_CAPABILITY: &str = "runtime:webview";

/// True when this process's Tauri runtime is ready to host a visible terminal:
/// the `AppHandle` is set AND `SessionRegistry` is managed
/// (`crate::tauri_app_handle::runtime_ready()`, marked in `setup()`).
///
/// **Probes the real thing.** The handle plus the managed registry are not a
/// proxy for the capability — they ARE what decides whether
/// `run_continuation_terminal` and `run_condition_check_terminal` can open a
/// visible terminal at all. It is deliberately not inferred from the OS: a
/// Linux box can have a display and a Windows box can be running headless, and
/// the 21 `spawn_failed: no Tauri AppHandle` continuations plan
/// `2026-09-09-continuation-dispatch-fails-silently-three-times-in-four`
/// measured are exactly the population an OS inference would have got wrong.
///
/// **Fail-closed.** Every way of not establishing the handle — a headless
/// systemd user service, a unit-test process, a runner still inside
/// `tauri::Builder::setup()` — yields `false` and costs the token. Advertising
/// it falsely is the failure mode with teeth: it re-creates the dispatch that
/// consumes a gate row and then cannot spawn. Under-advertising only moves the
/// work to another device.
///
/// **Not behind `HOST_PROBE_TTL`, unlike the PATH and Docker probes.** This is
/// a `OnceLock` read — no disk, no subprocess, nothing a TTL would save. And
/// caching it would be actively wrong: the heartbeat thread is started from
/// `main.rs` BEFORE `tauri_app_handle::set()` runs in the Tauri `setup()`
/// callback, and `tokio::time::interval` fires its first tick immediately, so a
/// cached first tick would pin `false` and under-advertise a perfectly capable
/// device for a whole 300s window on every runner start. The slot is a
/// set-once `OnceLock`, so the value only ever transitions `false -> true` and
/// never back.
fn webview_runtime_available() -> bool {
    // `runtime_ready`, not merely the AppHandle: `.setup()` stores the handle
    // before it manages `SessionRegistry`, and a terminal continuation routed
    // here inside that window fails `SessionRegistry state not managed`.
    let present = crate::tauri_app_handle::runtime_ready();
    if !present {
        // debug!, not warn!: on a headless runner this is a standing, correct
        // property of the device rather than a fault, and the heartbeat asks
        // every 30s. Same posture as `command_succeeds_within`'s
        // binary-not-present arm, which is also debug + "not advertised".
        debug!(
            "host_capabilities: {WEBVIEW_RUNTIME_CAPABILITY}: no Tauri AppHandle \
             (headless runner, or setup() has not run yet) — not advertised"
        );
    }
    present
}

/// Pure host-capability assembly (unit-tested without disk or subprocesses),
/// mirroring `build_ci_node_labels`. Every input is a settled probe verdict;
/// this function performs no probing of its own. `mem_total_bytes` is the
/// host's total physical memory (`None` = unreadable, which advertises no
/// memory tier); see [`memory_tier_capabilities`].
fn build_host_capabilities(
    os: &str,
    powershell: bool,
    docker: bool,
    webview: bool,
    mem_total_bytes: Option<u64>,
) -> Vec<String> {
    let mut caps = vec![format!("os:{os}")];
    if powershell {
        caps.push("shell:powershell".to_string());
    }
    if docker {
        caps.push("runtime:docker".to_string());
    }
    if webview {
        caps.push(WEBVIEW_RUNTIME_CAPABILITY.to_string());
    }
    caps.extend(memory_tier_capabilities(mem_total_bytes));
    caps
}

/// The capability token asserting this runner substitutes a condition check's
/// `{{secret:<ref>}}` placeholders inside its SDK `type` action
/// ([`crate::condition_secrets`]), and can launch the session that types them.
///
/// Plan
/// `2026-11-06-a-regression-test-run-is-judged-by-what-it-covered-and-a-silent-run-reads-unknown`
/// Phase 13, D-D7a: coord places a condition group whose `auth_setup` carries
/// a credential only on a device advertising this token, and otherwise reads
/// the run `unknown`, never a plaintext prompt. Coord's placement verdict reads
/// the token and NOT `claude_code_available`, so the token itself carries the
/// launch precondition ([`condition_secret_substitution_capability`]).
///
/// The spelling is frozen for the same reason as
/// [`WEBVIEW_RUNTIME_CAPABILITY`]: a respelling silently un-targets every
/// secret-bearing condition group, with nothing red on either side.
pub const CONDITION_SECRET_SUBSTITUTION_CAPABILITY: &str = "condition:secret_substitution";

/// `Some(token)` when this runner has what a condition-check session needs
/// from its host: a webview runtime to host its visible terminal (the first
/// thing `agent_runtime::run_condition_check_terminal` needs) AND a `claude`
/// that resolves to a launchable executable. Necessary, not sufficient: a
/// launch also needs spawn authorization, a signed-in account and a workspace
/// root, which this host fact does not see. Fail-closed like
/// [`webview_runtime_available`]: advertising falsely sends a run carrying
/// secrets to a device that then cannot spawn its session; not advertising
/// only moves the run elsewhere, or reads it `unknown`. Pure.
fn condition_secret_substitution_capability(webview: bool, claude: bool) -> Option<String> {
    (webview && claude).then(|| CONDITION_SECRET_SUBSTITUTION_CAPABILITY.to_string())
}

/// True when what a condition-check spawn execs is the absolute path of an
/// existing, executable file. The spawn execs `agent_runtime::resolve_claude_bin`
/// as it is (`run_condition_check_terminal`), so a miss there, a bare name, is
/// not a launch this runner can vouch for, and neither is an explicit
/// `QONTINUI_CLAUDE_BIN` naming a file without its execute bit. Stats PATH, so
/// it is cached behind `HOST_PROBE_TTL` with the other slow probes.
fn claude_launchable() -> bool {
    is_launchable_file(std::path::Path::new(
        &crate::agent_runtime::resolve_claude_bin(),
    ))
}

/// An absolute path to a regular file that, on unix, carries an execute bit.
fn is_launchable_file(path: &std::path::Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && has_execute_bit(&metadata))
}

#[cfg(unix)]
fn has_execute_bit(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

/// Windows has no execute bit: what launches is decided by the extension,
/// which `agent_runtime::resolve_claude_bin`'s PATH walk restricts.
#[cfg(not(unix))]
fn has_execute_bit(_metadata: &std::fs::Metadata) -> bool {
    true
}

/// Prefix of the per-repo CI allowlist token: one `ci_repo:<entry>` per
/// `ci_node.repo_allowlist` entry, so coord's device selection can filter on
/// the same allowlist the runner's admission enforces instead of electing a
/// device that will only answer `cancelled: repo … not in … repo_allowlist`.
///
/// A NEW token rather than a reuse of `repo:<basename>`: that one is a WARMTH
/// label ("a checkout is present", `ci_node_labels`), and it rides
/// `ci_runner_labels`, which is omitted-when-empty and COALESCE'd coord-side —
/// monotonic, so a removed allowlist entry could never be withdrawn. This token
/// rides the AUTHORITATIVE `capabilities` vector, which is always sent.
///
/// Entries are emitted VERBATIM (an entry is either an `owner/name` slug or a
/// bare basename, exactly as `ci_node::admission::repo_allowed` compares them),
/// and coord matches `ci_repo:<slug>` OR `ci_repo:<basename>` — so a repo is
/// electable exactly when admission would accept it. Normalising here (case,
/// whitespace) would make coord elect a device admission then refuses.
pub(crate) const CI_REPO_CAPABILITY_PREFIX: &str = "ci_repo:";

/// Upper bound on `ci_repo:` tokens per heartbeat. The allowlist is
/// operator-edited and rides every 30 s heartbeat into a JSONB column that
/// coord's selection SQL `@>`-scans, so its size must not be whatever a
/// settings file happens to hold. Entries past the cap are not advertised —
/// coord cannot elect this device for them (admission would still accept), and
/// the heartbeat logs that it truncated.
pub(crate) const MAX_CI_REPO_CAPABILITIES: usize = 64;

/// Set once the truncation above has been logged, so it is logged once.
static CI_REPO_CAP_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The base of the capability vector `heartbeat_to_coord` sends: CI tokens,
/// host facts and the credential family ([`heartbeat_capabilities`]). The
/// heartbeat then appends the skill tokens ([`skill_capability_tokens`]),
/// which depend on its bearer. Its own function so the heartbeat's exact
/// expression is what the seam test exercises.
///
/// BLOCKS on a host-probe cache miss (via [`host_capabilities`]), so the
/// heartbeat runs it on the blocking pool, never inline on its async worker.
fn heartbeat_device_capabilities(ci_node: bool, repo_allowlist: &[String]) -> Vec<String> {
    build_device_capabilities(ci_node, repo_allowlist, &heartbeat_capabilities())
}

/// The capability base when the blocking assembly panicked: CI tokens, the OS
/// fact (the one host token that needs no probe) and the credential family.
///
/// The vector is AUTHORITATIVE, so whatever is left out here is retracted from
/// `coord.devices.capabilities` by this heartbeat. A panic in an unrelated host
/// probe says nothing about this box's credentials, and leaving the family out
/// would also drop `probes:cred`, turning the device from "probed" into
/// "unprobed" for a tick. The read cannot block or probe: it is the same cache
/// [`cred_capabilities`] always answers from.
fn heartbeat_join_failure_capabilities(ci_node: bool, repo_allowlist: &[String]) -> Vec<String> {
    let mut host = vec![format!("os:{}", current_os_label())];
    host.extend(cred_capabilities());
    build_device_capabilities(ci_node, repo_allowlist, &host)
}

/// Pure assembly of the whole `capabilities` vector the heartbeat sends.
///
/// `ci_node` leads (it is the coarse fleet-role flag the CI filters read),
/// followed by one [`CI_REPO_CAPABILITY_PREFIX`] token per allowlist entry —
/// both ONLY when CI-node mode is on, so turning it off retracts them together
/// — and then the probed host facts. Empty and duplicate allowlist entries are
/// dropped (an empty entry matches no repo, so it could elect nothing), and at
/// most [`MAX_CI_REPO_CAPABILITIES`] tokens are emitted, in allowlist order.
/// Unit-tested without disk or subprocesses.
fn build_device_capabilities(
    ci_node: bool,
    repo_allowlist: &[String],
    host: &[String],
) -> Vec<String> {
    let mut caps = Vec::with_capacity(host.len() + 1 + repo_allowlist.len());
    if ci_node {
        caps.push("ci_node".to_string());
        let mut repo_tokens = 0usize;
        for entry in repo_allowlist.iter().filter(|e| !e.is_empty()) {
            let token = format!("{CI_REPO_CAPABILITY_PREFIX}{entry}");
            if caps.contains(&token) {
                continue;
            }
            if repo_tokens == MAX_CI_REPO_CAPABILITIES {
                // Once per process: the heartbeat re-assembles this every 30 s,
                // and the truncation is a standing property of the settings,
                // not a new event each tick.
                if !CI_REPO_CAP_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    warn!(
                        "fleet: ci_node.repo_allowlist has more than {MAX_CI_REPO_CAPABILITIES} \
                         distinct entries; advertising the first {MAX_CI_REPO_CAPABILITIES} only"
                    );
                }
                break;
            }
            caps.push(token);
            repo_tokens += 1;
        }
    }
    caps.extend(host.iter().cloned());
    caps
}

/// The capability token a device advertises when it can run the expedited-land
/// independence review (plan `2026-10-13-coord-expedited-land-lever-for-agents`,
/// S13 and Phase 3b). coord registers each sampled review gate with
/// `required_capabilities: ["skill:expedite-review"]`, so only a device that
/// advertises this is dispatched one.
///
/// Advertised ONLY when BOTH hold — the token therefore implies the review can
/// actually be delivered:
/// * the `expedite-review` skill is in the corpus this runner serves
///   ([`crate::fleet_skills::skill_is_served`]); and
/// * the runner holds a LIVE device JWT for the heartbeat's own bearer scope,
///   because the skill posts its verdict to a device-JWT coord route.
///
/// Spelling is frozen for the same reason as [`WEBVIEW_RUNTIME_CAPABILITY`]: a
/// registration names it verbatim.
pub const EXPEDITE_REVIEW_CAPABILITY: &str = "skill:expedite-review";

/// The skill the capability stands for, as named in the served corpus.
pub const EXPEDITE_REVIEW_SKILL: &str = "expedite-review";

/// The skill-capability tokens, from the two facts above. Pure.
fn skill_capabilities(expedite_review_served: bool, device_jwt_live: bool) -> Vec<String> {
    if expedite_review_served && device_jwt_live {
        vec![EXPEDITE_REVIEW_CAPABILITY.to_string()]
    } else {
        Vec::new()
    }
}

/// The heartbeat's skill-capability tokens: asks `served` about EXACTLY the
/// skill the token stands for. Split out so a test pins the name the heartbeat
/// looks up, not just the AND.
fn skill_capability_tokens(served: impl Fn(&str) -> bool, device_jwt_live: bool) -> Vec<String> {
    skill_capabilities(served(EXPEDITE_REVIEW_SKILL), device_jwt_live)
}

/// True when a PowerShell interpreter resolves on PATH — `pwsh` (PowerShell 7,
/// cross-platform) or `powershell` (Windows PowerShell, resolved through
/// `PATHEXT`). PATH resolution rather than a `-Command` round trip: pwsh's
/// startup is ~1s, and presence on PATH is exactly what a `dev-start.ps1`
/// invocation needs.
fn powershell_on_path() -> bool {
    binary_on_path("pwsh") || binary_on_path("powershell")
}

/// True when the Docker DAEMON answers — not merely when a client binary
/// exists. `docker version --format {{.Server.Version}}` exits non-zero when
/// the client cannot reach a server, which is the distinction a
/// `runtime:docker` claim has to make.
fn docker_daemon_answers() -> bool {
    command_succeeds_within(
        "docker",
        &["version", "--format", "{{.Server.Version}}"],
        Duration::from_secs(3),
        "runtime:docker",
    )
}

/// Bounded "does this command exit 0" probe. Spawns with all stdio nulled,
/// polls `try_wait` at 50ms up to `budget`, then kills. Every failure mode
/// (binary absent, spawn error, wedged child) returns `false` — a probe
/// failure must cost a capability token, never the heartbeat.
fn command_succeeds_within(program: &str, args: &[&str], budget: Duration, label: &str) -> bool {
    let started = std::time::Instant::now();
    let mut cmd = crate::process_helpers::no_window(program);
    for a in args {
        cmd.arg(a);
    }
    let child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            debug!(
                "host_capabilities: {label}: spawn of `{program}` failed ({e}) — not advertised"
            );
            return false;
        }
    };
    let deadline = started + budget;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let ok = status.success();
                debug!(
                    "host_capabilities: {label}: `{program}` exited status={:?} ok={ok} in {}ms",
                    status.code(),
                    started.elapsed().as_millis()
                );
                return ok;
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    warn!(
                        "host_capabilities: {label}: `{program}` exceeded {}s budget — not advertised",
                        budget.as_secs()
                    );
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                warn!("host_capabilities: {label}: try_wait failed ({e}) — not advertised");
                return false;
            }
        }
    }
}

/// True when `name` resolves to an executable file in some `PATH` entry.
/// On Windows every `PATHEXT` suffix is tried as well as the bare name.
fn binary_on_path(name: &str) -> bool {
    find_on_path(name).is_some()
}

/// The first executable file `name` resolves to across the `PATH` entries.
/// On Windows the `PATHEXT` rule applies — see [`resolve_in_dirs`].
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: Option<Vec<String>> = cfg!(target_os = "windows")
        .then(|| parse_pathext(std::env::var("PATHEXT").ok().as_deref()));
    resolve_in_dirs(name, std::env::split_paths(&path), exts.as_deref())
}

/// The default `PATHEXT` subset used when the variable is unset — or set but
/// yielding no extension at all (`PATHEXT=` / `PATHEXT=;;`), which would
/// otherwise make EVERY tool read as not-on-PATH: a silent false negative.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Split a `PATHEXT` value into its non-empty extensions, falling back to
/// [`DEFAULT_PATHEXT`] when the value is absent or filters down to nothing.
pub(crate) fn parse_pathext(raw: Option<&str>) -> Vec<String> {
    let split = |v: &str| -> Vec<String> {
        v.split(';')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect()
    };
    let exts = raw.map(split).unwrap_or_default();
    if exts.is_empty() {
        split(DEFAULT_PATHEXT)
    } else {
        exts
    }
}

/// PATH resolution over `dirs`. `pathext` is `Some` for Windows semantics and
/// `None` for Unix (a bare name, gated on an execute bit).
///
/// Windows: a name that ALREADY ends in a `PATHEXT` extension (`gh.exe`) is
/// tried as given and nothing else; any other name is tried ONLY with each
/// `PATHEXT` suffix appended, never bare. An extensionless file sitting beside
/// `gh.exe` (a Git Bash / MSYS shell script, a stray download) cannot be
/// spawned by `CreateProcess`, so resolving to it would turn an installed tool
/// into a spawn failure.
pub(crate) fn resolve_in_dirs(
    name: &str,
    dirs: impl IntoIterator<Item = PathBuf>,
    pathext: Option<&[String]>,
) -> Option<PathBuf> {
    let has_pathext_ext = |exts: &[String]| {
        let lower = name.to_ascii_lowercase();
        exts.iter()
            .any(|e| lower.ends_with(&e.to_ascii_lowercase()))
    };
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        match pathext {
            None => {
                let bare = dir.join(name);
                if is_executable_file(&bare) {
                    return Some(bare);
                }
            }
            Some(exts) if has_pathext_ext(exts) => {
                let bare = dir.join(name);
                if is_executable_file(&bare) {
                    return Some(bare);
                }
            }
            Some(exts) => {
                for ext in exts {
                    let candidate = dir.join(format!("{name}{ext}"));
                    if is_executable_file(&candidate) {
                        return Some(candidate);
                    }
                }
            }
        }
    }
    None
}

/// A regular file with at least one execute bit set.
#[cfg(unix)]
fn is_executable_file(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(p) {
        Ok(md) => md.is_file() && md.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// A regular file (Windows carries executability in the extension, which
/// [`resolve_in_dirs`] has already applied via `PATHEXT`).
#[cfg(not(unix))]
fn is_executable_file(p: &std::path::Path) -> bool {
    std::fs::metadata(p).map(|md| md.is_file()).unwrap_or(false)
}

// =============================================================================
// Credential-presence capability family — `cred:gh`, `cred:aws-sts` and the
// `probes:cred` marker (plan
// `2026-10-09-coord-knows-which-box-holds-which-credential`, Phase 2), plus the
// regional `cred:aws-ssm:<region>` / `cred:aws-ecs:<region>` tokens coord's
// probe catalogue names (Phase 3, `fleet/cred_probe_specs.rs`).
//
// Coord places credential-gated continuations by matching
// `required_capabilities` against `coord.devices.capabilities` (D1), so a
// credential this device holds is advertised as a plain token in the same
// AUTHORITATIVE vector as `os:*` / `runtime:*`. Retraction therefore needs no
// new mechanism: a token absent from the next heartbeat is absent from the
// column (`heartbeat_always_sends_capabilities_but_omits_empty_ci_labels`).
//
// Four properties this section exists to hold:
//
//   * VALUE-FREE. Each probe is classified by EXIT CODE ONLY (D2). The child's
//     stdin/stdout/stderr are all `Stdio::null()` — never a pipe, never a
//     buffer — so nothing the CLI prints (an account id, a login, a token) can
//     reach a log, the heartbeat or a panic message. The token variables are
//     withheld from the child (`CRED_PROBE_WITHHELD_ENV`, the census's set), so
//     a token exported into the runner's own environment cannot make a probe
//     pass: the probe measures what the MACHINE stores. Logs name the token and
//     its state, nothing else.
//   * TRI-STATE, and an absence is asserted only when it was measured. The
//     classification table is the one `credential-presence-census.sh` ships
//     (qontinui-claude-config `scripts/credential-presence-census.sh`
//     `probe_gh` / `probe_aws`), not a new one. "Not separable" outcomes —
//     a timeout, a configured-but-failing login, aws's 254/255 — are
//     `Unknown`, never `Absent`.
//   * MEMOIZE AN ANSWER, NEVER A FAILURE (D2 "Retraction"). `Present` and
//     `Absent` replace the memo; an `Absent` retracts on the next heartbeat.
//     An `Unknown` keeps the last ANSWER for one `HOST_PROBE_TTL`, then drops
//     the token — so a network blip does not strand placement, and a lasting
//     loss does not attract work forever.
//   * OFF THE HEARTBEAT'S CRITICAL PATH. The two CLIs can each take seconds
//     (gh and sts both reach the network), so a stale family is refreshed on a
//     detached, single-flight thread and the heartbeat reads whatever the cache
//     last settled. The first heartbeat after a runner start therefore carries
//     no `cred:` token and no `probes:cred` marker — honestly "not probed yet"
//     — and the next one (30 s later) carries the probed family.
// =============================================================================

/// The marker a runner that RUNS the `cred` family always advertises (D4):
/// "this build probes", not "something is present". Without it coord cannot
/// tell a device that probed and found nothing from one whose build predates
/// the probes, and `no_capable_device` would assert an absence nobody
/// measured. Present even when every probe answered `Unknown`.
pub(crate) const CRED_PROBES_MARKER: &str = "probes:cred";

/// The marker a runner advertises while its LAST regional cycle read an
/// ANSWERED catalogue and measured every token in it: no spec left unrun, no
/// unreadable or refused row, and no `Unknown` verdict. [`CRED_PROBES_MARKER`]
/// says only that the built-in probes ran, so without this coord cannot tell a
/// box that probed `cred:aws-ssm:<region>` and found nothing from one whose
/// catalogue fetch never answered (plan
/// `2026-11-20-regional-cred-absence-is-measured-only-where-the-regional-probe-ran`).
pub(crate) const CRED_REGIONAL_PROBES_MARKER: &str = "probes:cred-regional";

/// A stored GitHub CLI login for `github.com` whose ACTIVE account answers
/// `gh auth status --active`.
pub(crate) const CRED_GH_CAPABILITY: &str = "cred:gh";

/// Some AWS identity answers `aws sts get-caller-identity`. Proves an
/// identity exists, not which account it is: the account id the call prints
/// goes to the null device unread, and coord never holds it (D1).
pub(crate) const CRED_AWS_STS_CAPABILITY: &str = "cred:aws-sts";

/// Withheld from every credential probe's environment — the census's set. A
/// token exported into the runner process must not make a probe pass (the
/// probe asks what the machine STORES), and must not be handed to a child the
/// runner does not need to authenticate.
const CRED_PROBE_WITHHELD_ENV: [&str; 6] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
];

/// Per-probe budget. Both calls reach the network; a probe past this is
/// killed and reads `Unknown`. It runs on the detached refresh thread, so the
/// budget bounds staleness, never a heartbeat.
const CRED_PROBE_BUDGET: Duration = Duration::from_secs(10);

/// Upper bound on the bytes scanned from gh's `hosts.yml`. A real file is a
/// few hundred bytes; a file that fills the cap without a `github.com:` line
/// is read as `Unreadable` (cannot tell), never as "no login".
const GH_HOSTS_READ_CAP: usize = 256 * 1024;

/// One probe's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredState {
    /// The probe answered yes.
    Present,
    /// The probe answered no, definitively (D2's Absent arms).
    Absent,
    /// The probe could not answer (timeout, unreachable, not separable).
    Unknown,
}

impl CredState {
    fn as_str(self) -> &'static str {
        match self {
            CredState::Present => "present",
            CredState::Absent => "absent",
            CredState::Unknown => "unknown",
        }
    }
}

/// How a bounded credential-probe child ended. Carries the exit code because
/// D2 classifies by it — the one thing [`command_succeeds_within`] does not
/// return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeExit {
    /// Exited with this code.
    Code(i32),
    /// Exited without a code (killed by a signal on Unix).
    NoCode,
    /// The binary resolved but could not be spawned.
    SpawnFailed,
    /// Ran past its budget and was killed.
    TimedOut,
    /// `try_wait` itself failed.
    WaitFailed,
}

/// Whether gh's `hosts.yml` carries a `github.com` login — the census's
/// `gh_login_config`, which is the only thing that separates gh's exit 1
/// "not logged in" from "logged in, token check failed".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GhLogin {
    /// A `^github\.com:` key line is present.
    Configured,
    /// The file is absent, or present without that line.
    None,
    /// The file exists but cannot be read (or overflowed the read cap).
    Unreadable,
    /// gh's config location cannot be established (no APPDATA / HOME).
    Unlocatable,
}

/// Everything a credential probe reads from its surroundings, captured once
/// per refresh. Production builds it with [`CredProbeEnv::from_process`];
/// tests build it hermetically, so no test mutates the process environment.
///
/// Holds presence facts and LOCATIONS only — never a credential's value.
#[derive(Debug, Clone, Default)]
struct CredProbeEnv {
    /// `gh` resolved on PATH; `None` = not on PATH (an Absent arm).
    gh: Option<PathBuf>,
    /// `aws` resolved on PATH; `None` = not on PATH (an Absent arm).
    aws: Option<PathBuf>,
    gh_config_dir: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    appdata: Option<PathBuf>,
    home: Option<PathBuf>,
    /// `AWS_PROFILE` is set (its value is not kept).
    aws_profile_set: bool,
    /// `AWS_CONFIG_FILE` is set (its value is not kept).
    aws_config_file_set: bool,
    /// `AWS_SHARED_CREDENTIALS_FILE` is set (its value is not kept).
    aws_shared_credentials_file_set: bool,
    /// gh's Windows lookup arm (`%APPDATA%\GitHub CLI`) applies.
    windows: bool,
    budget: Duration,
}

/// A non-empty environment variable, as the census's `${VAR:-}` tests read it.
fn non_empty_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

impl CredProbeEnv {
    fn from_process() -> Self {
        CredProbeEnv {
            gh: find_on_path("gh"),
            aws: find_on_path("aws"),
            gh_config_dir: non_empty_env("GH_CONFIG_DIR").map(PathBuf::from),
            xdg_config_home: non_empty_env("XDG_CONFIG_HOME").map(PathBuf::from),
            appdata: non_empty_env("APPDATA").map(PathBuf::from),
            home: dirs::home_dir(),
            aws_profile_set: non_empty_env("AWS_PROFILE").is_some(),
            aws_config_file_set: non_empty_env("AWS_CONFIG_FILE").is_some(),
            aws_shared_credentials_file_set: non_empty_env("AWS_SHARED_CREDENTIALS_FILE").is_some(),
            windows: cfg!(target_os = "windows"),
            budget: CRED_PROBE_BUDGET,
        }
    }
}

/// gh's `hosts.yml`, located in gh's own order: `GH_CONFIG_DIR`, then
/// `XDG_CONFIG_HOME/gh`, then (Windows) `%APPDATA%\GitHub CLI`, then
/// `~/.config/gh`. `None` when the location cannot be established.
fn gh_hosts_file(env: &CredProbeEnv) -> Option<PathBuf> {
    let dir = if let Some(d) = &env.gh_config_dir {
        d.clone()
    } else if let Some(x) = &env.xdg_config_home {
        x.join("gh")
    } else if env.windows {
        env.appdata.as_ref()?.join("GitHub CLI")
    } else {
        env.home.as_ref()?.join(".config").join("gh")
    };
    Some(dir.join("hosts.yml"))
}

/// The key line the census matches (`grep -q '^github\.com:'`).
const GH_HOSTS_GITHUB_KEY: &[u8] = b"github.com:";

/// A streaming `^github\.com:` matcher. Its whole state is a match-progress
/// index into [`GH_HOSTS_GITHUB_KEY`] for the current line and the found bit —
/// it never stores a byte of the input, so a line carrying an `oauth_token`
/// passes through it without being kept anywhere.
#[derive(Debug, Clone, Copy)]
struct GithubKeyLineMatcher {
    /// `Some(i)`: the current line's first `i` bytes match the key so far.
    /// `None`: the current line has already diverged.
    progress: Option<usize>,
    found: bool,
}

impl GithubKeyLineMatcher {
    const fn new() -> Self {
        GithubKeyLineMatcher {
            progress: Some(0),
            found: false,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        for &b in chunk {
            if self.found {
                return;
            }
            if b == b'\n' {
                self.progress = Some(0);
                continue;
            }
            self.progress = match self.progress {
                Some(i) if GH_HOSTS_GITHUB_KEY[i] == b => {
                    if i + 1 == GH_HOSTS_GITHUB_KEY.len() {
                        self.found = true;
                    }
                    Some(i + 1)
                }
                _ => None,
            };
        }
    }
}

/// True when some line of `hosts` begins with the `github.com:` key — the
/// census's `grep -q '^github\.com:'`, and the only fact taken from the file.
fn hosts_yml_has_github_login(hosts: &[u8]) -> bool {
    let mut m = GithubKeyLineMatcher::new();
    m.feed(hosts);
    m.found
}

/// Scan gh's `hosts.yml` and keep ONE bit: whether a `github.com` login is
/// configured. The file can hold an `oauth_token`, so it is never read into a
/// buffer the probe owns: a [`std::io::BufReader`] streams it through its own
/// fixed-size internal buffer, each chunk goes through
/// [`GithubKeyLineMatcher`] (which stores no input byte), and the scan stops
/// at the first match. Nothing from the file is logged, and the verdict is the
/// only thing returned. (The BufReader's buffer is ordinary heap memory freed
/// unzeroed — the guarantee is "never retained or surfaced", not "scrubbed".)
fn gh_login_config(env: &CredProbeEnv) -> GhLogin {
    use std::io::{BufRead, Read};
    let Some(path) = gh_hosts_file(env) else {
        return GhLogin::Unlocatable;
    };
    let file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return GhLogin::None,
        // A config dir we cannot search hides the file rather than lacking it.
        Err(_) => return GhLogin::Unreadable,
    };
    let mut reader = std::io::BufReader::new(file.take(GH_HOSTS_READ_CAP as u64));
    let mut matcher = GithubKeyLineMatcher::new();
    let mut scanned = 0usize;
    loop {
        let n = match reader.fill_buf() {
            Ok([]) => break,
            Ok(chunk) => {
                matcher.feed(chunk);
                chunk.len()
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return GhLogin::Unreadable,
        };
        reader.consume(n);
        scanned += n;
        if matcher.found {
            return GhLogin::Configured;
        }
    }
    if scanned >= GH_HOSTS_READ_CAP {
        // Filled the cap without the line: the line may sit past it.
        GhLogin::Unreadable
    } else {
        GhLogin::None
    }
}

/// Presence test that never opens the file: `Ok` = present, `NotFound` =
/// absent, any other error (an unsearchable `~/.aws`) = cannot tell, which is
/// counted as present so it can only ever turn an Absent into an Unknown.
fn path_present_or_unstattable(p: &std::path::Path) -> bool {
    match std::fs::metadata(p) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Whether ANY aws configuration exists — the census's `has_config`: the
/// PRESENCE of `~/.aws/config` / `~/.aws/credentials`, or `AWS_PROFILE` /
/// `AWS_CONFIG_FILE` / `AWS_SHARED_CREDENTIALS_FILE` being set. Never their
/// content. The three key variables do NOT count: they are withheld from the
/// probe, so they cannot have made it fail. With no home directory the files
/// cannot be checked, which reads as "configured" (cannot tell).
fn aws_has_config(env: &CredProbeEnv) -> bool {
    if env.aws_profile_set || env.aws_config_file_set || env.aws_shared_credentials_file_set {
        return true;
    }
    let Some(home) = &env.home else {
        return true;
    };
    let dir = home.join(".aws");
    path_present_or_unstattable(&dir.join("config"))
        || path_present_or_unstattable(&dir.join("credentials"))
}

/// The one way a credential probe's child is built: all three stdio streams
/// null (never captured), the token variables withheld, and the two
/// interactive surfaces (aws's pager, gh's prompts and update notifier) off.
fn cred_probe_command(program: &std::path::Path, args: &[&str]) -> std::process::Command {
    let mut cmd = crate::process_helpers::no_window(program);
    cmd.args(args);
    for name in CRED_PROBE_WITHHELD_ENV {
        cmd.env_remove(name);
    }
    cmd.env("AWS_PAGER", "")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd
}

/// Bounded "how did this command exit" probe — the exit-code sibling of
/// [`command_succeeds_within`]: spawns the prepared command (whose stdio
/// [`cred_probe_command`] has nulled), polls `try_wait` at 25 ms up to
/// `budget`, then kills. Logs nothing: the caller logs the token and state.
///
/// The kill takes the WHOLE process tree, not just the child: `aws` on
/// Windows is an `aws.cmd` shim that runs the real CLI as a grandchild, and
/// `Child::kill` alone would leave that grandchild running. The tree is
/// addressed through [`crate::process_helpers::ChildTreeGuard`] (a
/// kill-on-close Job Object on Windows, an own process group + `killpg` on
/// Unix) — armed before the spawn, dropped (= killed) on overrun, and
/// released on a normal exit exactly as `run_with_timeout` does.
fn command_exit_within(mut cmd: std::process::Command, budget: Duration) -> ProbeExit {
    use crate::process_helpers::ChildTreeGuard;
    let started = std::time::Instant::now();
    ChildTreeGuard::arm(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return ProbeExit::SpawnFailed,
    };
    let tree = ChildTreeGuard::attach_armed(&child);
    let deadline = started + budget;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                tree.disarm();
                return status.code().map_or(ProbeExit::NoCode, ProbeExit::Code);
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    drop(tree);
                    let _ = child.wait();
                    return ProbeExit::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                drop(tree);
                let _ = child.wait();
                return ProbeExit::WaitFailed;
            }
        }
    }
}

/// D2's gh table (census `probe_gh`), applied to the exit of
/// `gh auth status --active --hostname github.com` ([`GH_AUTH_STATUS_ARGS`])
/// — or, on a gh too old to know `--active`, of the legacy
/// `gh auth status --hostname github.com` ([`GH_AUTH_STATUS_LEGACY_ARGS`]).
/// Which one ran is decided by [`gh_knows_active_flag`]'s value-free
/// `gh auth status --active --help` check, so an old gh is never asked a flag
/// it rejects (it would exit 1 on the unknown flag and read Unknown forever —
/// a silent false negative). Both forms are classified by this same table.
/// `--active` matters where it exists: without it gh exits 1 when ANY stored
/// account for the host has a problem — a stale, inactive second login
/// included — which would read a working active login as Unknown; on the
/// legacy path that imprecision is accepted, since a gh without `--active`
/// has no way to scope the check. `exit` is `None` when gh is not on PATH.
/// `login` is consulted only on exit 1/4, where gh reports both "not logged
/// in" and "logged in, token check failed" (invalid token OR GitHub
/// unreachable): only a definitively-absent login makes that an Absent.
fn classify_gh(exit: Option<ProbeExit>, login: impl FnOnce() -> GhLogin) -> CredState {
    match exit {
        None => CredState::Absent,
        Some(ProbeExit::Code(0)) => CredState::Present,
        Some(ProbeExit::Code(1 | 4)) => match login() {
            GhLogin::None => CredState::Absent,
            GhLogin::Configured | GhLogin::Unreadable | GhLogin::Unlocatable => CredState::Unknown,
        },
        Some(_) => CredState::Unknown,
    }
}

/// D2's aws table (census `probe_aws`). `exit` is `None` when aws is not on
/// PATH. 253 ("no credentials resolved") is an Absent only when nothing is
/// configured — a config naming an SSO or process source lands there too.
/// 254 (credentials rejected), 255 (aws's catch-all, which includes "network
/// unreachable") and a timeout are Unknown.
///
/// **Deliberate difference from the census:** here exit 0 alone is
/// `Present`. The census additionally checks that stdout is a 12-digit account
/// id; this probe cannot, because its stdout is the null device by design
/// (VALUE-FREE — the account id is never read into the runner at all). The
/// cost is that an aws that exits 0 without printing an account counts as
/// Present here and not in the census.
fn classify_aws_sts(exit: Option<ProbeExit>, has_config: impl FnOnce() -> bool) -> CredState {
    match exit {
        None => CredState::Absent,
        Some(ProbeExit::Code(0)) => CredState::Present,
        Some(ProbeExit::Code(253)) => {
            if has_config() {
                CredState::Unknown
            } else {
                CredState::Absent
            }
        }
        Some(_) => CredState::Unknown,
    }
}

/// The gh probe's arguments. `--active` scopes the verdict to the ACTIVE
/// account (see [`classify_gh`]).
const GH_AUTH_STATUS_ARGS: [&str; 5] = ["auth", "status", "--active", "--hostname", "github.com"];

/// The gh probe's arguments on a gh that predates `--active`.
const GH_AUTH_STATUS_LEGACY_ARGS: [&str; 4] = ["auth", "status", "--hostname", "github.com"];

/// The value-free capability check: exit 0 iff this gh parses `--active`.
/// cobra rejects an unknown flag (exit 1) before it would print help, and
/// `--help` touches no credential.
const GH_ACTIVE_FLAG_CHECK_ARGS: [&str; 4] = ["auth", "status", "--active", "--help"];

/// Memo of "does the gh at this path know `--active`", keyed by the resolved
/// binary path and EXPIRING after [`HOST_PROBE_TTL`]: an in-place upgrade or
/// downgrade keeps the path (MSI, apt, brew, a scoop shim), and a non-zero
/// exit may come from a broken config rather than the flag, so a
/// process-lifetime memo would pin a stale answer until the runner restarts.
/// Only a DEFINITIVE answer is memoized: a timeout or spawn failure falls back
/// to the legacy args for that run and is re-checked next time.
static GH_ACTIVE_FLAG_CACHE: Mutex<
    Option<std::collections::HashMap<PathBuf, (bool, std::time::Instant)>>,
> = Mutex::new(None);

/// Whether the gh at `gh` knows `auth status --active`: the memo, else
/// [`GH_ACTIVE_FLAG_CHECK_ARGS`] run under the same null stdio, withheld
/// tokens, timeout and process-tree guard as the probe itself.
fn gh_knows_active_flag(gh: &std::path::Path, budget: Duration) -> bool {
    if let Some(known) = GH_ACTIVE_FLAG_CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(|m| m.get(gh).copied())
        .filter(|(_, at)| at.elapsed() < HOST_PROBE_TTL)
        .map(|(knows, _)| knows)
    {
        return known;
    }
    let knows = match command_exit_within(
        cred_probe_command(gh, &GH_ACTIVE_FLAG_CHECK_ARGS),
        budget,
    ) {
        ProbeExit::Code(0) => true,
        ProbeExit::Code(_) => false,
        other => {
            debug!(
                "host_capabilities: {CRED_GH_CAPABILITY}: `--active` capability check inconclusive ({other:?}) — legacy args this run"
            );
            return false;
        }
    };
    if !knows {
        info!(
            "host_capabilities: {CRED_GH_CAPABILITY}: gh does not know `auth status --active` — probing with legacy args"
        );
    }
    GH_ACTIVE_FLAG_CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert_with(Default::default)
        .insert(gh.to_path_buf(), (knows, std::time::Instant::now()));
    knows
}

/// The `gh auth status` arguments for the gh at `gh`: `--active` when it
/// knows the flag, the legacy form otherwise.
fn gh_auth_status_args(gh: &std::path::Path, budget: Duration) -> &'static [&'static str] {
    if gh_knows_active_flag(gh, budget) {
        &GH_AUTH_STATUS_ARGS
    } else {
        &GH_AUTH_STATUS_LEGACY_ARGS
    }
}

/// The aws probe's arguments. `--query Account --output text` keeps the
/// census's command line; the output itself goes to the null device unread.
const AWS_STS_ARGS: [&str; 6] = [
    "sts",
    "get-caller-identity",
    "--query",
    "Account",
    "--output",
    "text",
];

/// Log that a probe's binary is not on PATH — the token and that state only.
fn log_cred_binary_not_on_path(token: &str, binary: &str) {
    debug!("host_capabilities: {token}: `{binary}` not on PATH — state=absent");
}

fn probe_gh(env: &CredProbeEnv) -> CredState {
    let exit = match env.gh.as_deref() {
        Some(gh) => Some(command_exit_within(
            cred_probe_command(gh, gh_auth_status_args(gh, env.budget)),
            env.budget,
        )),
        None => {
            log_cred_binary_not_on_path(CRED_GH_CAPABILITY, "gh");
            None
        }
    };
    classify_gh(exit, || gh_login_config(env))
}

fn probe_aws_sts(env: &CredProbeEnv) -> CredState {
    let exit = match env.aws.as_deref() {
        Some(aws) => Some(command_exit_within(
            cred_probe_command(aws, &AWS_STS_ARGS),
            env.budget,
        )),
        None => {
            log_cred_binary_not_on_path(CRED_AWS_STS_CAPABILITY, "aws");
            None
        }
    };
    classify_aws_sts(exit, || aws_has_config(env))
}

/// Run every built-in credential probe once. Slow (each probe may take up to
/// `env.budget`), so production calls it only from the refresh thread.
fn probe_cred_family(env: &CredProbeEnv) -> Vec<(&'static str, CredState)> {
    vec![
        (CRED_GH_CAPABILITY, probe_gh(env)),
        (CRED_AWS_STS_CAPABILITY, probe_aws_sts(env)),
    ]
}

/// One token's memoized ANSWER. `unknown_since` is set while probes keep
/// answering `Unknown`, and bounds how long the answer is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CredMemo {
    present: bool,
    unknown_since: Option<std::time::Instant>,
}

/// Fold one verdict into a token's memo — "memoize an answer, never a
/// failure". `Present`/`Absent` replace the memo outright (so an Absent
/// retracts at once). An `Unknown` keeps the previous answer while it has
/// been unknown for less than `ttl`, and drops the memo — and with it the
/// token — once it has been unknown for a whole `ttl`. An `Unknown` with no
/// previous answer stays unanswered.
fn fold_cred_memo(
    prev: Option<CredMemo>,
    state: CredState,
    now: std::time::Instant,
    ttl: Duration,
) -> Option<CredMemo> {
    match state {
        CredState::Present => Some(CredMemo {
            present: true,
            unknown_since: None,
        }),
        CredState::Absent => Some(CredMemo {
            present: false,
            unknown_since: None,
        }),
        CredState::Unknown => {
            let prev = prev?;
            let since = prev.unknown_since.unwrap_or(now);
            (now.saturating_duration_since(since) < ttl).then_some(CredMemo {
                present: prev.present,
                unknown_since: Some(since),
            })
        }
    }
}

/// Log one token's verdict — token and state only — at `info!` when its
/// advertisement flips, `debug!` otherwise.
fn log_cred_advertisement(token: &str, state: &str, was: bool, is: bool) {
    if was != is {
        info!("host_capabilities: {token} state={state} advertised={is}");
    } else {
        debug!("host_capabilities: {token} state={state} advertised={is}");
    }
}

/// The `cred` family's cache: when it last ran, and each token's memo.
///
/// The built-in tokens and the catalogue's regional tokens sit in separate maps
/// so that nothing a catalogue fetch does can reach `cred:gh` or `cred:aws-sts`:
/// [`Self::apply_regional`] has no access path to `memos`, and the marker is
/// derived from `ran_at` alone.
#[derive(Debug)]
struct CredFamilyState {
    ran_at: Option<std::time::Instant>,
    memos: std::collections::BTreeMap<&'static str, CredMemo>,
    /// Keyed by the token [`cred_probe_specs::RegionalProbe::token`] rebuilt from
    /// a validated spec, so every key is D1-grammar and safe to log.
    regional: std::collections::BTreeMap<String, CredMemo>,
    /// The last regional cycle read an answered catalogue and measured every
    /// token in it; drives [`CRED_REGIONAL_PROBES_MARKER`].
    regional_measured: bool,
}

impl CredFamilyState {
    const fn new() -> Self {
        CredFamilyState {
            ran_at: None,
            memos: std::collections::BTreeMap::new(),
            regional: std::collections::BTreeMap::new(),
            regional_measured: false,
        }
    }

    /// True when the family has never run, or last ran a whole `ttl` ago.
    fn is_stale(&self, now: std::time::Instant, ttl: Duration) -> bool {
        self.ran_at
            .is_none_or(|t| now.saturating_duration_since(t) >= ttl)
    }

    /// Fold one run's verdicts in. Logs each token's state — token and state
    /// only — at `info!` when its advertisement flips, `debug!` otherwise.
    fn apply(
        &mut self,
        verdicts: &[(&'static str, CredState)],
        now: std::time::Instant,
        ttl: Duration,
    ) {
        for &(token, state) in verdicts {
            let before = self.memos.get(token).copied();
            let after = fold_cred_memo(before, state, now, ttl);
            let was = before.is_some_and(|m| m.present);
            let is = after.is_some_and(|m| m.present);
            log_cred_advertisement(token, state.as_str(), was, is);
            match after {
                Some(m) => {
                    self.memos.insert(token, m);
                }
                None => {
                    self.memos.remove(token);
                }
            }
        }
        self.ran_at = Some(now);
    }

    /// Fold one verdict into one regional token's memo.
    fn fold_regional(
        &mut self,
        token: &str,
        state: CredState,
        now: std::time::Instant,
        ttl: Duration,
    ) {
        let before = self.regional.get(token).copied();
        let after = fold_cred_memo(before, state, now, ttl);
        // A token never earned and still not held says nothing; logging it
        // would let a long list of unmeasured rows bypass the refusal-log cap.
        if before.is_some() || after.is_some() {
            log_cred_advertisement(
                token,
                state.as_str(),
                before.is_some_and(|m| m.present),
                after.is_some_and(|m| m.present),
            );
        }
        match after {
            Some(m) => {
                self.regional.insert(token.to_string(), m);
            }
            None => {
                self.regional.remove(token);
            }
        }
    }

    /// Fold one catalogue cycle in. D2's three outcomes:
    ///
    /// * No answer at all: nothing was measured, so every earned token folds as
    ///   `Unknown` (its last answer holds for one TTL, then it drops).
    /// * An answered catalogue: a token it no longer names was REMOVED and retracts
    ///   here, with no hold, whatever its memo said. Every token it does name folds
    ///   its own verdict, and a token past the run cap or named by a row of a kind
    ///   this build does not know folds as `Unknown`: listed, but not measured.
    /// * An answered catalogue holding an unreadable row: its silence about a token
    ///   is not a removal, so a token no row names folds as `Unknown`. A token a
    ///   readable row named and failed a check on still retracts at once.
    ///
    /// Never touches `memos` or `ran_at`. Sets `regional_measured`, which drives
    /// [`CRED_REGIONAL_PROBES_MARKER`]: true only when the catalogue answered and
    /// every token it lists reached a Present/Absent verdict this cycle.
    fn apply_regional(
        &mut self,
        cycle: &cred_probe_specs::RegionalCycle,
        now: std::time::Instant,
        ttl: Duration,
    ) {
        match cycle {
            cred_probe_specs::RegionalCycle::NoAnswer => {
                // Nothing was measured this cycle.
                self.regional_measured = false;
                let earned: Vec<String> = self.regional.keys().cloned().collect();
                for token in &earned {
                    self.fold_regional(token, CredState::Unknown, now, ttl);
                }
            }
            cred_probe_specs::RegionalCycle::Answered {
                verdicts,
                not_run,
                unreadable_rows,
                refused_tokens,
                skipped_rows,
            } => {
                // Every catalogued token reached a verdict: nothing past the run
                // cap, no unreadable, refused or unknown-kind row, no inconclusive
                // answer.
                self.regional_measured = not_run.is_empty()
                    && !*unreadable_rows
                    && !*skipped_rows
                    && refused_tokens.is_empty()
                    && verdicts.iter().all(|(_, s)| *s != CredState::Unknown);
                let unnamed: Vec<String> = self
                    .regional
                    .keys()
                    .filter(|token| {
                        !verdicts.iter().any(|(t, _)| t == *token) && !not_run.contains(token)
                    })
                    .cloned()
                    .collect();
                for token in &unnamed {
                    if *unreadable_rows && !refused_tokens.contains(token) {
                        self.fold_regional(token, CredState::Unknown, now, ttl);
                    } else {
                        let was = self.regional.remove(token).is_some_and(|m| m.present);
                        log_cred_advertisement(token, "removed", was, false);
                    }
                }
                for (token, state) in verdicts {
                    self.fold_regional(token, *state, now, ttl);
                }
                for token in not_run {
                    self.fold_regional(token, CredState::Unknown, now, ttl);
                }
            }
        }
    }

    /// The tokens this family contributes to the heartbeat: nothing before
    /// the first run (honestly unprobed), and afterwards [`CRED_PROBES_MARKER`]
    /// (then [`CRED_REGIONAL_PROBES_MARKER`] while the last regional cycle measured
    /// its whole catalogue)
    /// plus every token whose memo holds a positive answer.
    fn advertised(&self) -> Vec<String> {
        if self.ran_at.is_none() {
            return Vec::new();
        }
        let mut caps = vec![CRED_PROBES_MARKER.to_string()];
        if self.regional_measured {
            caps.push(CRED_REGIONAL_PROBES_MARKER.to_string());
        }
        caps.extend(
            self.memos
                .iter()
                .filter(|(_, m)| m.present)
                .map(|(token, _)| (*token).to_string()),
        );
        caps.extend(
            self.regional
                .iter()
                .filter(|(_, m)| m.present)
                .map(|(token, _)| token.clone()),
        );
        caps
    }
}

/// The process-wide `cred` family cache, beside `SLOW_HOST_PROBE_CACHE` and
/// on the same `HOST_PROBE_TTL`.
static CRED_FAMILY_CACHE: Mutex<CredFamilyState> = Mutex::new(CredFamilyState::new());

/// Single-flight latch for the refresh thread.
static CRED_REFRESH_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The `cred` tokens for this heartbeat — a cache read that never blocks on a
/// probe. When the family is stale it starts (at most one) background refresh
/// and returns what the cache holds now; the refresh's result rides the next
/// heartbeat.
fn cred_capabilities() -> Vec<String> {
    let (stale, caps) = {
        let g = CRED_FAMILY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        (
            g.is_stale(std::time::Instant::now(), HOST_PROBE_TTL),
            g.advertised(),
        )
    };
    if stale {
        spawn_cred_refresh();
    }
    caps
}

/// One whole family cycle, in the order that keeps the regional half from ever
/// costing the built-ins anything: `cred:gh`, `cred:aws-sts` and the marker are
/// settled in the cache BEFORE the catalogue is fetched, so a slow fetch or up to
/// sixteen slow regional probes cannot delay them, and a failed fetch has nothing
/// of theirs to disturb. The lock is held only to fold, never across a probe.
///
/// Both folds are stamped `started`, the cycle's START, not its end. The next
/// cycle starts no sooner than `ran_at + ttl`, so consecutive regional folds are
/// at least `ttl` apart however long the probes took, and D2's "hold for one TTL"
/// is one cycle rather than two.
#[cfg(test)]
fn run_cred_refresh_cycle(
    cache: &Mutex<CredFamilyState>,
    env: &CredProbeEnv,
    fetch_specs: impl FnOnce() -> Result<Vec<serde_json::Value>, cred_probe_specs::SpecFetchFailure>,
    started: std::time::Instant,
    ttl: Duration,
) {
    run_cred_refresh_cycle_scoped(cache, env, fetch_specs, started, ttl, true);
}

/// [`run_cred_refresh_cycle`] with the catalogue's tenancy. `single_tenant` is
/// whether the device is bound to exactly ONE tenant. The catalogue is fetched
/// under one binding's bearer, but the capability list is device-wide and coord
/// reads it under every tenant the device is bound to, so on a multi-bound device
/// [`CRED_REGIONAL_PROBES_MARKER`] would attest one tenant's catalogue to all of
/// them. It is withheld there (coord then reads every regional zero as UNKNOWN);
/// the regional tokens themselves fold exactly as before.
///
/// A cycle that does not reach its final fold (a panic anywhere in it, the
/// regional half above all, which runs after the built-in half has already
/// refreshed `ran_at`) folds the regional half as
/// [`cred_probe_specs::RegionalCycle::NoAnswer`] on unwind. That withdraws
/// [`CRED_REGIONAL_PROBES_MARKER`], which would otherwise stay advertised beside
/// a fresh `ran_at`, attesting a measurement this cycle never made, and it ages
/// every earned regional token, which would otherwise be advertised for as long
/// as the cycle kept panicking.
fn run_cred_refresh_cycle_scoped(
    cache: &Mutex<CredFamilyState>,
    env: &CredProbeEnv,
    fetch_specs: impl FnOnce() -> Result<Vec<serde_json::Value>, cred_probe_specs::SpecFetchFailure>,
    started: std::time::Instant,
    ttl: Duration,
    single_tenant: bool,
) {
    /// Folds the regional half as unanswered when dropped while still armed.
    struct FoldRegionalUnansweredUnlessCompleted<'a> {
        cache: &'a Mutex<CredFamilyState>,
        started: std::time::Instant,
        ttl: Duration,
        armed: bool,
    }
    impl Drop for FoldRegionalUnansweredUnlessCompleted<'_> {
        fn drop(&mut self) {
            if self.armed {
                // A poisoned lock (the panic hit inside a fold) is still ours to
                // correct: the marker must not outlive an unfinished cycle.
                self.cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .apply_regional(
                        &cred_probe_specs::RegionalCycle::NoAnswer,
                        self.started,
                        self.ttl,
                    );
                warn!(
                    "host_capabilities: cred refresh cycle did not complete; \
                     {CRED_REGIONAL_PROBES_MARKER} withdrawn, earned regional tokens folded as \
                     unanswered"
                );
            }
        }
    }
    let mut unfinished = FoldRegionalUnansweredUnlessCompleted {
        cache,
        started,
        ttl,
        armed: true,
    };

    let verdicts = probe_cred_family(env);
    cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .apply(&verdicts, started, ttl);
    let regional = cred_probe_specs::run_regional_cycle(fetch_specs(), env);
    let mut state = cache.lock().unwrap_or_else(|p| p.into_inner());
    state.apply_regional(&regional, started, ttl);
    // Under the same lock, so no heartbeat reads the marker in between.
    state.regional_measured &= single_tenant;
    // The cycle completed; `state` (declared after the guard) unlocks first.
    unfinished.armed = false;
}

/// Whether this device is bound to exactly ONE tenant, by BOTH reads: the local
/// binding set (what the catalogue fetch's bearer comes from) and coord's own
/// echoed set (`coord_bound_tenants.json`, what coord reads the capability list
/// under). The local set alone can say one while coord binds two: the legacy-slot
/// branch always reports one tenant, and `paired_user.json` heals only on a
/// register response. Anything unresolved or UNKNOWN withholds the marker.
fn heartbeat_binding_is_single_tenant() -> bool {
    binding_is_single_tenant(
        resolve_heartbeat_binding_set().as_ref(),
        &qontinui_runner_lib::pair::coord_bound_tenants(),
    )
}

/// The pure half of [`heartbeat_binding_is_single_tenant`].
fn binding_is_single_tenant(
    local: Option<&LocalBindingSet>,
    coord: &qontinui_runner_lib::pair::CoordBoundTenantsRead,
) -> bool {
    use qontinui_runner_lib::pair::CoordBoundTenantsRead;
    // ONE tenant, and the SAME one: a rebind with a stale local file would
    // otherwise fetch tenant a's catalogue while coord reads the marker under b.
    match (local, coord) {
        (Some(set), CoordBoundTenantsRead::Known(v)) => {
            v.len() == 1 && set.tenant_ids.as_slice() == v.as_slice()
        }
        _ => false,
    }
}

/// Run the family once on a detached thread and fold it into
/// [`CRED_FAMILY_CACHE`]. The latch is released by a drop guard, so a
/// panicking probe cannot wedge every later refresh.
fn spawn_cred_refresh() {
    use std::sync::atomic::Ordering;
    // Hermetic-test seam: a unit-test process must never run the operator's
    // real `gh` / `aws` (a live STS call with real credentials, on a detached
    // thread that outlives the test). Tests drive the family through
    // `probe_cred_family` / `run_cred_refresh_cycle` with a hermetic
    // `CredProbeEnv` instead.
    if cfg!(test) {
        debug!("host_capabilities: cred probe refresh suppressed under cfg(test)");
        return;
    }
    if CRED_REFRESH_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return;
    }
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            CRED_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
        }
    }
    let spawned = std::thread::Builder::new()
        .name("cred-probe".into())
        .spawn(|| {
            let _release = Release;
            let started = std::time::Instant::now();
            let env = CredProbeEnv::from_process();
            let single_tenant = heartbeat_binding_is_single_tenant();
            run_cred_refresh_cycle_scoped(
                &CRED_FAMILY_CACHE,
                &env,
                cred_probe_specs::fetch_probe_specs,
                started,
                HOST_PROBE_TTL,
                single_tenant,
            );
        });
    if let Err(e) = spawned {
        CRED_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
        warn!(
            "host_capabilities: cred probe thread could not start ({e}); retrying next heartbeat"
        );
    }
}

#[derive(Debug, serde::Serialize)]
struct HeartbeatPayload {
    device_id: uuid::Uuid,
    hostname: String,
    /// PR Merge Orchestrator Phase 8 D8.0 — whether `claude --version`
    /// resolves on this device's PATH. Coord's `tenant_has_audit_capable_device`
    /// helper joins on `coord.devices.claude_code_available = true` AND
    /// `last_seen_at > now() - 5m`; the auditor + merge-specialist spawn
    /// path refuses to route work to a device whose latest heartbeat
    /// reported `false`. Cached for 60s per `claude_code_probe()` to keep
    /// the heartbeat's hot path cheap.
    #[serde(skip_serializing_if = "is_false")]
    claude_code_available: bool,
    /// REQUIRED by coord's `post_device_register` handler — absence
    /// produces `400 tenant_id_required` (see qontinui-coord
    /// `routes_phase3.rs:257-269`). Resolved via
    /// [`resolve_heartbeat_binding_set`] (the DEFAULT binding) before the payload is constructed; if
    /// `None` there, the heartbeat is skipped rather than 400-spamming
    /// coord. Phase 2 of the default-tenant-propagation plan.
    tenant_id: uuid::Uuid,
    /// Phase 8a (plan 2026-07-02, D3): the runner's WHOLE locally-held
    /// binding set (always includes `tenant_id`). Phase-3 coord touches
    /// `tenant_devices.last_active_at` for the intersection with real
    /// bindings (never inserts); today's production coord simply ignores
    /// the field (`DeviceRegisterRequest` has no `deny_unknown_fields`).
    tenant_ids: Vec<uuid::Uuid>,
    /// Capture-backend telemetry (plan 2026-06-07-fleet-capture-backend-
    /// telemetry.md D1) — cumulative WebView2 CapturePreview frames served
    /// since this process started. Straight-write coord-side into
    /// `coord.devices.capture_preview_count`. Always serialized (even 0) so a
    /// device with zero captures still reports an honest baseline; coord
    /// ingest tolerates absence via COALESCE so legacy/older coord ignores it.
    capture_preview_count: u64,
    /// Cumulative monitor-crop fallback frames since process start. Coord-side
    /// `coord.devices.monitor_crop_count`. A nonzero value here is the fleet's
    /// "this device is silently on the fallback" signal.
    monitor_crop_count: u64,
    /// RFC3339 timestamp of the most recent CapturePreview→monitor-crop
    /// fallback this session, or absent if none yet. Straight-write coord-side
    /// into `coord.devices.last_capture_fallback_at` when present, COALESCE
    /// (preserve) when absent — so a runner restart with no fresh fallback
    /// doesn't erase the last observed one. Reason string is deliberately NOT
    /// sent (privacy: timestamp only, no content).
    #[serde(skip_serializing_if = "Option::is_none")]
    last_capture_fallback_at: Option<chrono::DateTime<chrono::Utc>>,
    /// This device's capability set — the ONLY column any coord device-pick
    /// consults (`coord.devices.capabilities`).
    ///
    /// Contents: the bare `ci_node` token when the CI-node setting is enabled
    /// (plan `2026-07-15-runner-as-ci-node-migration`, Phase 0), plus the
    /// probed host facts from [`host_capabilities`] — `os:<…>`,
    /// `shell:powershell`, `runtime:docker` — which ride EVERY heartbeat
    /// regardless of that setting. The CI token is deliberately `"ci_node"`,
    /// NOT `"ci_runner"`: coord's pre-push merge probe counts `ci_runner` rows
    /// as candidate-CI capacity, and a dark-phase runner must not inflate that
    /// pool (plan §7.1).
    ///
    /// **ALWAYS SERIALIZED, including as `[]`** — this field is AUTHORITATIVE,
    /// not additive (plan
    /// `2026-09-01-gate-continuation-dispatch-is-capability-blind`, Phase 3).
    /// It used to carry `skip_serializing_if = "Vec::is_empty"`, and coord
    /// upserts the column as `COALESCE($7::jsonb, …)`; composed, those two
    /// made the set MONOTONIC — a capability advertised once could never be
    /// withdrawn, so a capability filter would answer "claimed PowerShell at
    /// some point" rather than "can run PowerShell now".
    ///
    /// **Always-sending is the WHOLE fix — coord needs no matching change, and
    /// deliberately keeps its `COALESCE`.** It was NULL-ness, not COALESCE,
    /// that made the set monotonic: coord binds this field as
    /// `Option<&serde_json::Value>`, so an OMITTED field arrives as SQL NULL
    /// and COALESCE preserves. An always-sent `[]` is NOT NULL, so COALESCE
    /// writes it through and the set can shrink. Switching coord to
    /// `capabilities = EXCLUDED.capabilities` would add nothing here and would
    /// convert an omitted field from *preserve* into *wipe* on an
    /// anonymous-callable route — wiping the capabilities of every runner
    /// still on a build that predates this commit, and with them the
    /// `capabilities @> '["ci_node"]'::jsonb` CI-dispatch filters. Robustness
    /// over tidiness: COALESCE fails safe, write-through fails destructive.
    capabilities: Vec<String>,
    /// Warmth/platform labels accompanying the `ci_node` capability:
    /// `repo:<basename>` per git repo present under `QONTINUI_ROOT`,
    /// `os:<windows|linux|macos>`, `rust:<toolchain channel>` (from the
    /// first `rust-toolchain.toml` found among those repos), `node:<major>`.
    /// Omitted entirely when the setting is disabled.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ci_runner_labels: Vec<String>,
    /// The git SHA this binary was BUILT from — the compile-time constant
    /// `env!("QONTINUI_GIT_SHA")` (12-char short SHA, baked by `build.rs`).
    /// Feeds coord's `coord.devices.served_git_sha` so the fleet can observe
    /// what code each runner is actually serving (plan
    /// `2026-07-20-coord-runner-served-sha-observability-and-gate`). `None`
    /// (and thus omitted) when the embedded value is the `build.rs`
    /// `"unknown"` fallback — a source-tarball build with no git must not
    /// send a junk SHA. Additive + backward-safe: coord's device-register
    /// request struct has no `deny_unknown_fields`, so a pre-migration coord
    /// silently ignores this field.
    #[serde(skip_serializing_if = "Option::is_none")]
    git_sha: Option<&'static str>,
    /// origin/main's current SHA as last resolved by the periodic build-drift
    /// check (`build_drift::latest().main_sha`). Feeds coord's
    /// `coord.devices.served_main_sha`. `None` (omitted) before the first
    /// drift check completes, or on a repo-less / offline install where
    /// origin/main is unresolvable. Same additive/backward-safe contract as
    /// `git_sha`.
    #[serde(skip_serializing_if = "Option::is_none")]
    main_sha: Option<String>,
    /// How many commits this binary is behind origin/main
    /// (`build_drift::latest().commits_behind`). Feeds coord's
    /// `coord.devices.served_commits_behind`. `None` (omitted) until the
    /// drift check has a concrete count (needs both objects locally). Same
    /// additive/backward-safe contract as `git_sha`.
    #[serde(skip_serializing_if = "Option::is_none")]
    commits_behind: Option<u64>,
    /// The session-PR reconciler's credential's own `X-RateLimit-*` reading,
    /// with its login, the per-consumer charged counts and the meter's start
    /// (plan
    /// `2026-10-30-session-pr-reconciler-drains-the-user-github-rest-budget-re-polling-terminal-prs`,
    /// Phase 4). coord files it under `core:user:<login digest>/device:<id>`,
    /// so a burn of the user bucket SHARED by every box on the identity is
    /// visible from any box. OMITTED — never sent as a guess — before the
    /// reconciler's first request, while its login is unresolved, or when the
    /// reading is stale or unusable ([`crate::github_budget::build_user_budget_report`]).
    /// Additive: a coord predating the block ignores the unknown key, and a
    /// block coord refuses is dropped without failing the register.
    #[serde(skip_serializing_if = "Option::is_none")]
    github_user_budget: Option<crate::github_budget::UserBudgetReport>,
    /// Is `app-rt` starved RIGHT NOW (`runtime_lag::app_runtime_starved()`)?
    /// Plan
    /// `2026-10-19-runner-ui-wedge-signal-fires-when-the-app-runtime-is-starved-by-process-spawns`,
    /// Phase 3: this heartbeat runs on `fleet-hb-rt`, a runtime of its own, so
    /// it is the one off-box path that can carry `true` WHILE `app-rt` is
    /// starved (the relay heartbeat runs on `app-rt` and carries only the
    /// post-hoc history). Omitted when UNKNOWN (probe not registered, or
    /// `app-rt` never ticked). Additive: coord's `DeviceRegisterRequest`
    /// ignores a field it does not know.
    #[serde(skip_serializing_if = "Option::is_none")]
    app_runtime_starved: Option<bool>,
    /// Renderer-memory telemetry (plan
    /// `2026-06-09-runner-renderer-memory-watchdog-and-twin-slo`, Phase 3.1) —
    /// total WebView2 working set at the watchdog's most recent sample: the
    /// whole `msedgewebview2.exe` descendant subtree, and **not** the runner's
    /// own process, which rides beside it as `renderer_own_process_bytes`.
    /// Coord-side `coord.devices.renderer_memory_bytes`, one of the
    /// three columns qontinui-web #786 shipped (plan §3.3).
    ///
    /// **Always serialized, including 0**, like `capture_preview_count`: a
    /// device that has not sampled yet reports an honest baseline rather than
    /// an omitted field, and coord's COALESCE ingest tolerates absence so an
    /// older coord simply ignores it. A 0 here means "nothing sampled" (no
    /// sample yet, or an OS with no sampler), never "the renderer shrank to
    /// zero". On Linux it is the runner's WebKitGTK processes. Healing being
    /// off does not stop the sampling.
    renderer_memory_bytes: u64,
    /// Cumulative completed self-heals — a reload or recreate the recovery
    /// ladder actually VERIFIED — since this process started. Coord-side
    /// `coord.devices.renderer_reload_total` (plan §6 Q7). Monotonic within a
    /// process lifetime and reset by a restart, which is why coord persists the
    /// reported value rather than accumulating it.
    renderer_reload_total: u64,
    /// The watchdog's storm latch: the reload budget is spent and memory is
    /// still breaching, i.e. a leak a reload cannot outrun (plan §6 Q3/Q7).
    /// Coord-side `coord.devices.renderer_reload_storming`.
    ///
    /// **Always serialized, including `false`** — deliberately, and for the
    /// same reason `capabilities` is: coord upserts with COALESCE, so an
    /// omitted field PRESERVES the stored value. A storm flag that could only
    /// ever be set and never cleared would leave a device alarming forever
    /// after one bad hour.
    renderer_reload_storming: bool,
    /// The per-process breakdown behind `renderer_memory_bytes` (plan §1.1 and
    /// §3.1's third bullet): `{pid, kind, workingSetBytes, firstSeenUnixMs}`
    /// per WebView2 process, largest first.
    ///
    /// **Rides as JSON on a field coord has no column for**, on purpose — §3.1
    /// leaves the carrier to implementation time and §3.2 adds no column for
    /// it, so minting one here would fork the schema ahead of the migration
    /// that owns it. Coord's `DeviceRegisterRequest` has no
    /// `deny_unknown_fields`, so today's coord ignores this field. It is sent
    /// because the split was the ENTIRE diagnostic value of the plan's §0b
    /// measurement — one renderer grew to 382 MB while its sibling shrank — and
    /// a single summed `u64` cannot express that.
    ///
    /// Content-free by construction (§6 Q6): pids, a coarse `--type=`-derived
    /// kind, byte counts and a first-seen stamp. No path, no command line, no
    /// window title, no URL. Omitted when empty, so a device with no sample
    /// adds nothing to the wire.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    renderer_processes: Vec<crate::renderer_watchdog::ProcessSample>,
    /// When `renderer_memory_bytes` and its two siblings were last sampled from
    /// a READABLE snapshot, in unix ms. **Omitted when the watchdog has never
    /// published one** — never 0, because an epoch would read as a measurement
    /// taken in 1970.
    ///
    /// Without it the three scalars have no age, so a watchdog that died an hour
    /// ago is indistinguishable from a live one reading a healthy plateau — and
    /// since coord ingests those columns with COALESCE, the last reported value
    /// persists indefinitely on the device row. Same rationale as
    /// `last_capture_fallback_at`.
    ///
    /// **Wire side only — nothing ages it, and nothing stores it.** This is a
    /// TOP-LEVEL field of this payload, not nested under `capabilities`, and
    /// coord today has neither a field nor a column for it (§3.2 adds none).
    /// Coord's heartbeat schema carries no `deny_unknown_fields`, so the key is
    /// accepted and silently DROPPED: no wire hazard, and no persistence either.
    /// This doc used to say it "rides as diagnostic JSON like
    /// `renderer_processes`", which reads as "is kept somewhere" — it is not.
    /// Ageing a device row by this stamp is an unbuilt coord-side follow-up. The
    /// same is true of `renderer_processes`, `renderer_own_process_bytes` and
    /// `renderer_unreadable_processes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    renderer_sampled_at_unix_ms: Option<u64>,
    /// The runner's OWN process working set at that sample.
    ///
    /// DIAGNOSTIC, and deliberately **not** part of `renderer_memory_bytes`: a
    /// reload cannot reclaim the runner's heap, so including it ate the
    /// watchdog's ceiling budget and polluted its slope series. It is reported
    /// because an operator diagnosing a device wants both numbers — and because
    /// `renderer_memory_bytes` now reconciles exactly with the sum of
    /// `renderer_processes`, which it did not while this was folded in.
    ///
    /// Omitted at 0 (never sampled). No coord column; diagnostic JSON.
    #[serde(skip_serializing_if = "is_zero_u64")]
    renderer_own_process_bytes: u64,
    /// How many WebView2 processes the last sample enumerated but could not
    /// read.
    ///
    /// `renderer_memory_bytes` understates reality by whatever those processes
    /// held, and a refused `OpenProcess` on the RENDERER understates it by the
    /// one number that matters — a MISSED detection rather than a false alarm.
    /// So the count rides beside the total instead of being `continue`d over:
    /// the Phase 4 twin alarms on that total, and an alarm computed from a
    /// partial sample with nothing saying it was partial is the silent-failure
    /// shape this plan exists to remove.
    ///
    /// Omitted at 0, which is the ordinary case — a complete sample.
    #[serde(skip_serializing_if = "is_zero_u64")]
    renderer_unreadable_processes: u64,
}

/// `skip_serializing_if` for a diagnostic byte count whose zero means "never
/// sampled" rather than "measured zero".
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// A test-only zero payload, so the pre-existing wire-shape tests can pin the
/// ONE field each is about and fall through for the rest.
///
/// `#[cfg(test)]` on purpose, and not a `#[derive(Default)]`: a defaulted
/// heartbeat carries `device_id`/`tenant_id` of `Uuid::nil()`, which coord
/// answers with `400 tenant_id_required`. Making that constructible in
/// production would turn a compile error — "you forgot a field" — into a
/// runtime 400 nobody reads. In tests it is exactly right: each test states the
/// field it is about and nothing else, so adding a wire field is a one-site
/// change instead of a ten-site one.
#[cfg(test)]
impl Default for HeartbeatPayload {
    fn default() -> Self {
        Self {
            device_id: uuid::Uuid::nil(),
            hostname: String::new(),
            claude_code_available: false,
            tenant_id: uuid::Uuid::nil(),
            tenant_ids: Vec::new(),
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha: None,
            main_sha: None,
            commits_behind: None,
            github_user_budget: None,
            app_runtime_starved: None,
            renderer_memory_bytes: 0,
            renderer_reload_total: 0,
            renderer_reload_storming: false,
            renderer_processes: Vec::new(),
            renderer_sampled_at_unix_ms: None,
            renderer_own_process_bytes: 0,
            renderer_unreadable_processes: 0,
        }
    }
}

/// Suppress serializing the field when it's the default. Keeps the
/// heartbeat wire small for the historical "no claude installed" case
/// while still flipping `coord.devices.claude_code_available` to `true`
/// the moment the probe starts passing.
fn is_false(b: &bool) -> bool {
    !*b
}

/// Dedupe the "machine.json present but unloadable" heartbeat warning.
static MACHINE_JSON_UNLOADABLE_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// PURE: what the heartbeat reports when [`load_device_file`] produced no
/// device, given the fallible read of the same file.
///
/// `NotEnrolled` ALLOWS autonomous spawns and makes the drain gate ignore a
/// cached dispatch role, so it is reported only when the file is positively
/// ABSENT (or there is no home directory to hold one). A file that exists but
/// could not be read or parsed, or that names no device_id / hostname, is
/// `NotSent`, which `coord_drain_state::note_heartbeat` settles through its
/// own `enrollment()` read. The same split `enrollment()` makes.
pub(crate) fn unloadable_device_outcome(
    read: &Result<
        qontinui_runner_lib::ambient::MachineJson,
        qontinui_runner_lib::ambient::MachineJsonError,
    >,
) -> crate::coord_drain_state::HeartbeatOutcome {
    use crate::coord_drain_state::HeartbeatOutcome;
    use qontinui_runner_lib::ambient::MachineJsonError;
    match read {
        Err(MachineJsonError::NoHomeDir) => HeartbeatOutcome::NotEnrolled {
            why: "no home directory, so there is no machine.json",
        },
        Err(e) if e.is_missing() => HeartbeatOutcome::NotEnrolled {
            why: "~/.qontinui/machine.json is missing",
        },
        Err(_) => HeartbeatOutcome::NotSent {
            why: "~/.qontinui/machine.json is present but could not be read",
        },
        Ok(_) => HeartbeatOutcome::NotSent {
            why: "~/.qontinui/machine.json names no device_id or hostname",
        },
    }
}

#[cfg(test)]
mod unloadable_device_outcome_tests {
    use super::unloadable_device_outcome;
    use crate::coord_drain_state::HeartbeatOutcome;
    use qontinui_runner_lib::ambient::{try_parse_machine_json, MachineJsonError};
    use std::io::{Error, ErrorKind};
    use std::path::PathBuf;

    fn read_err(kind: ErrorKind) -> MachineJsonError {
        MachineJsonError::Read {
            path: PathBuf::from("machine.json"),
            source: Error::from(kind),
        }
    }

    /// Only a positively absent file is "not enrolled"; anything merely
    /// unreadable or incomplete must not be, or one transient read opens a
    /// ci_node box's agent lane (the drain gate ignores the role while not
    /// enrolled).
    #[test]
    fn only_an_absent_machine_json_is_not_enrolled() {
        for read in [
            Err(read_err(ErrorKind::NotFound)),
            Err(MachineJsonError::NoHomeDir),
        ] {
            assert!(
                matches!(
                    unloadable_device_outcome(&read),
                    HeartbeatOutcome::NotEnrolled { .. }
                ),
                "{read:?}"
            );
        }
        let parse = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        let unreadable = [
            Err(read_err(ErrorKind::PermissionDenied)),
            Err(read_err(ErrorKind::Other)),
            Err(MachineJsonError::Parse {
                path: PathBuf::from("machine.json"),
                source: parse,
            }),
            // Readable, but no hostname / no device_id.
            Ok(
                try_parse_machine_json(br#"{"device_id":"6c2f8a3e-1d1b-4c86-9d1e-2b9f6a2a0f10"}"#)
                    .unwrap(),
            ),
            Ok(try_parse_machine_json(br#"{"hostname":"box"}"#).unwrap()),
        ];
        for read in unreadable {
            assert!(
                matches!(
                    unloadable_device_outcome(&read),
                    HeartbeatOutcome::NotSent { .. }
                ),
                "{read:?}"
            );
        }
    }
}

/// POST `{device_id, hostname, claude_code_available}` to
/// `<base>/coord/devices/register`.
///
/// `health_url` is deliberately omitted — coord's `register_device`
/// handler `COALESCE`s `EXCLUDED.health_url` with the existing value,
/// so omitting from the heartbeat preserves any URL the device
/// previously advertised.
///
/// `claude_code_available` (PR Merge Orchestrator Phase 8 D8.0) is the
/// straight-write field that gates the auditor spawn. Detected via
/// [`claude_code_probe`] (cached 60s). Failures are reported as
/// `Err(String)` so the caller can log them; the loop never panics.
///
/// The `Ok` value says what the tick learned about coord's device drain
/// (plan `2026-09-13-drained-runner-never-reaches-idle`, D2): the register
/// response's `drain` object, or why no heartbeat was possible. The caller
/// folds it into [`crate::coord_drain_state`].
pub async fn heartbeat_to_coord() -> Result<crate::coord_drain_state::HeartbeatOutcome, String> {
    use crate::coord_drain_state::HeartbeatOutcome;
    // The register payload is machine-scoped end to end — see
    // `machine_state_publish_allowed`. A secondary has nothing honest to
    // contribute here (the primary keeps `last_seen_at` fresh), so it stays off
    // the wire entirely rather than sending a partial payload.
    if !machine_state_publish_allowed(crate::instance::owns_shared_root_state()) {
        return Ok(HeartbeatOutcome::NotSent {
            why: "a secondary instance sends no register payload",
        });
    }
    // `NotEnrolled` ALLOWS autonomous spawns and makes the drain gate ignore a
    // cached dispatch role, so it is reported only when the device file is
    // positively ABSENT. Anything that merely could not be read — a locked or
    // half-written machine.json, one with no hostname, a garbage device_id, a
    // coord base that did not resolve — is `NotSent`, which
    // `coord_drain_state::note_heartbeat` settles through its own `enrollment()`
    // read (a miss, trending to Unknown, unless that read proves "not a coord
    // device"). One transient read must not open a `ci_node` box's agent lane.
    let device = match load_device_file() {
        Some(d) => d,
        None => {
            let outcome =
                unloadable_device_outcome(&qontinui_runner_lib::ambient::try_read_machine_json());
            match outcome {
                HeartbeatOutcome::NotEnrolled { .. } => info!(
                    "fleet::heartbeat: ~/.qontinui/machine.json missing — \
                     run `qontinui_profile device init` to enable fleet visibility. Skipping."
                ),
                _ => {
                    if !MACHINE_JSON_UNLOADABLE_WARNED
                        .swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        warn!(
                            "fleet::heartbeat: ~/.qontinui/machine.json is present but could \
                             not be read, or names no device_id/hostname. Skipping the \
                             register POST; the drain state reads it as a miss. (Logged once.)"
                        );
                    }
                }
            }
            return Ok(outcome);
        }
    };

    let device_id = match uuid::Uuid::parse_str(&device.device_id) {
        Ok(id) => id,
        Err(e) => {
            warn!("fleet::heartbeat: machine.json device_id is not a valid UUID ({e}). Skipping.");
            return Ok(HeartbeatOutcome::NotSent {
                why: "machine.json device_id is not a UUID",
            });
        }
    };

    let base = match connected_coord_base() {
        Some(b) => b,
        None => {
            info!(
                "fleet::heartbeat: ~/.qontinui/profiles.json missing or active profile \
                 has no coord_url — no coord to heartbeat to. Skipping."
            );
            // `enrollment()` tells a profile with no coord_url (not enrolled)
            // from a settings.json it could not read (indeterminate).
            return Ok(HeartbeatOutcome::NotSent {
                why: "no coord base resolved for the register POST",
            });
        }
    };

    let bindings = match resolve_heartbeat_binding_set() {
        Some(b) => b,
        None => {
            warn_tenant_id_unresolvable_once();
            // Still a coord device (machine.json + coord URL): coord can hold
            // it drained, so this is a miss that trends to Unknown unless the
            // device-JWT `me/drain` read answers — never NotEnrolled.
            return Ok(HeartbeatOutcome::NotSent {
                why: "no tenant binding — the register heartbeat was not sent",
            });
        }
    };
    let bearer_scope = bindings.bearer_scope();

    // Off the async worker: this loop runs on a current_thread runtime, so the
    // synchronous probe (a `claude --version` fork, up to its 3s budget) would
    // block the only worker — and with it the tick timer that bounds this whole
    // call in `heartbeat_loop::run_tick`. On the blocking pool the await is
    // bounded by that tick timeout. A failed probe task counts as unavailable.
    let claude_code_available = spawn_blocking_tracked(claude_code_probe)
        .await
        .unwrap_or_else(|e| {
            warn!("fleet::heartbeat: claude_code_probe task failed ({e}); advertising unavailable");
            false
        });

    let (capture_preview_count, monitor_crop_count, last_capture_fallback_at) =
        capture_telemetry_snapshot();

    // Renderer-memory telemetry (plan
    // 2026-06-09-runner-renderer-memory-watchdog-and-twin-slo, Phase 3.1).
    // Three typed fields for the three columns §3.3 already shipped, plus the
    // per-process breakdown as JSON — kept SEPARATE from the three so the
    // columns stay scalar and the diagnostic split stays a diagnostic.
    let renderer = renderer_memory_snapshot();

    // Capability advertisement. Settings are read per-tick the same way other
    // heartbeat inputs are resolved (fresh each tick, no restart needed to opt
    // in/out); the probes behind both sets are cached for `HOST_PROBE_TTL`
    // because they walk QONTINUI_ROOT, stat PATH and shell out.
    //
    // The two halves are gated DIFFERENTLY, on purpose:
    //
    //   * `capabilities` always carries the probed host facts (plan
    //     `2026-09-01-gate-continuation-dispatch-is-capability-blind`,
    //     Phase 3) — capability-aware continuation dispatch has nothing to do
    //     with CI, so gating them on `ci.enabled` would leave the defect open
    //     on every non-CI device. `ci_node` alone stays conditional (plan
    //     `2026-07-15-runner-as-ci-node-migration`, Phase 0). The vector is
    //     serialized even when empty: it is authoritative, and an omitted
    //     field is COALESCE'd coord-side into "keep whatever you had".
    //   * `ci_runner_labels` stays CI-only and stays omitted when empty. It is
    //     read only alongside a live `ci_node` capability, and `ci_node` is now
    //     itself retractable, so a stale label set left behind by a device that
    //     turned CI-node mode off is unreachable by any CI filter.
    let ci = crate::settings::get_ci_node_settings();
    // The host probes block (a `docker version` fork, and on a cache miss a
    // bounded `GET /v1/models` of the image upstream or a bounded `nvidia-smi`
    // run), so the capability base is assembled on the blocking pool rather
    // than on this async task's worker. A join failure (a panicking probe)
    // still advertises the CI tokens, the OS fact (the one host token that
    // needs no probe) and the credential family from its non-blocking cache:
    // `heartbeat_join_failure_capabilities`.
    let (ci_enabled, repo_allowlist) = (ci.enabled, ci.repo_allowlist.clone());
    let mut capabilities =
        spawn_blocking_tracked(move || heartbeat_device_capabilities(ci_enabled, &repo_allowlist))
            .await
            .unwrap_or_else(|_| {
                heartbeat_join_failure_capabilities(ci.enabled, &ci.repo_allowlist)
            });
    // Skill capabilities (plan 2026-10-13-coord-expedited-land-lever-for-agents
    // Phase 3b): advertised only when the skill is served AND the bearer this
    // heartbeat presents is a live device JWT.
    let device_jwt_live = crate::auth::device_bearer_scoped(bearer_scope)
        .is_some_and(|t| crate::auth::slot_jwt_is_usable(&t));
    capabilities.extend(skill_capability_tokens(
        crate::fleet_skills::skill_is_served,
        device_jwt_live,
    ));
    let ci_runner_labels = if ci.enabled {
        ci_node_labels()
    } else {
        Vec::new()
    };

    // Served-code observability (plan 2026-07-20-coord-runner-served-sha-
    // observability-and-gate). The embedded build SHA is always present as a
    // compile-time constant; only the `build.rs` `"unknown"` fallback (a
    // source-tarball build with no git) collapses to None → omitted. The
    // drift verdict feeds origin/main's SHA + commits-behind; it's `None`
    // overall until the first periodic check completes, yielding None for
    // both derived fields.
    let git_sha = {
        let s = env!("QONTINUI_GIT_SHA");
        if s == "unknown" {
            None
        } else {
            Some(s)
        }
    };
    let drift = crate::build_drift::latest();
    let main_sha = drift.as_ref().and_then(|d| d.main_sha.clone());
    let commits_behind = drift.as_ref().and_then(|d| d.commits_behind);

    let payload = HeartbeatPayload {
        device_id,
        hostname: device.hostname.clone(),
        claude_code_available,
        tenant_id: bindings.default_tenant,
        tenant_ids: bindings.tenant_ids,
        capture_preview_count,
        monitor_crop_count,
        last_capture_fallback_at,
        capabilities,
        ci_runner_labels,
        git_sha,
        main_sha,
        commits_behind,
        renderer_memory_bytes: renderer.total_ws_bytes,
        renderer_reload_total: renderer.reload_total,
        renderer_reload_storming: renderer.storming,
        renderer_processes: renderer.processes,
        renderer_sampled_at_unix_ms: renderer.sampled_at_unix_ms,
        renderer_own_process_bytes: renderer.own_process_bytes,
        renderer_unreadable_processes: renderer.unreadable_processes,
        github_user_budget: crate::github_budget::user_budget_report(),
        app_runtime_starved: qontinui_runner_lib::runtime_lag::app_runtime_starved(),
    };
    let url = format!("{base}/coord/devices/register");

    // OS resolver: under the old hickory resolver this request spent its whole
    // 5 s cap on DNS on a VPN box (outbound_net::os_dns).
    let client = qontinui_runner_lib::outbound_net::os_dns::client_builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| format!("reqwest builder: {e}"))?;

    // The bearer follows the binding set's source (`LocalBindingSet::bearer_scope`):
    // the default binding's legacy slot normally, and the default tenant's OWN
    // per-tenant slot when the set came from those slots — the legacy slot is
    // dead then, and an unauthenticated register is what let the bound set age
    // to UNKNOWN (plan 2026-09-29-vanished-paired-user-json-…, review finding 1).
    let resp = crate::auth::attach_device_auth_for(client.post(&url).json(&payload), bearer_scope)
        .send()
        .await
        .map_err(|e| format!("POST {url}: {}", error_chain(&e)))?;

    let status = resp.status();
    if status.is_success() {
        // 30s cadence — `info!` would be noisy, debug! keeps the
        // happy path quiet while still discoverable.
        debug!(
            "fleet::heartbeat: ok device_id={device_id} hostname={} status={}",
            device.hostname, status
        );
        // Binding reconciliation (Phase 8a, D3). When coord's response
        // carries the authoritative `tenant_ids` set (Phase 3 coord), the
        // runner reconciles its local binding state against it: drop
        // entries (+ their JWT slots) coord no longer has, warn-once for
        // bindings coord has that this runner holds no JWT for. When the
        // field is ABSENT — today's production coord — this is a strict
        // no-op on binding state, and only the LEGACY single-value
        // echo-heal runs (itself a no-op on v2 multi-entry files: see
        // `pair::backfill_paired_tenant_id`), preserving the pre-8a
        // stale-single-tenant convergence for legacy-shape installs.
        // Best-effort throughout: a parse/IO miss just retries next tick.
        let body = resp.text().await.unwrap_or_default();
        if let Some(coord_set) = qontinui_runner_lib::pair::response_tenant_ids(&body) {
            // Record the echo AND reconcile against it under ONE hold of the
            // binding-store lock, so the paired_user.json heal never reads
            // this echo beside the previous pass's omission streaks (plan
            // 2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential).
            // Off the async worker: the lock waits (bounded) on a peer process.
            let reconcile_set = coord_set;
            let reconciled = spawn_blocking_tracked(move || {
                qontinui_runner_lib::pair::record_and_reconcile_coord_bound_tenants(&reconcile_set)
            })
            .await
            .unwrap_or_else(|e| Err(format!("reconcile task failed: {e}")));
            match reconciled {
                Ok(report) => apply_binding_reconcile_report(
                    report,
                    crate::commands::web_integration::notify_tenant_bindings_changed,
                ),
                Err(e) => {
                    tracing::debug!("fleet::heartbeat: binding reconcile non-fatal: {e}");
                }
            }
        } else if let Some(resp_tenant) = response_tenant_id(&body) {
            // Legacy echo-heal (single-value; v2-file-aware no-op).
            // Scheduled for deletion in Phase 10 item 4.
            // Off the async worker: it takes the binding-store lock, whose
            // wait is bounded but may sit on a peer process.
            let backfilled = spawn_blocking_tracked(move || {
                qontinui_runner_lib::pair::backfill_paired_tenant_id(&resp_tenant)
            })
            .await
            .unwrap_or_else(|e| Err(format!("backfill task failed: {e}")));
            match backfilled {
                Ok(true) => crate::commands::web_integration::notify_tenant_bindings_changed(),
                Ok(false) => {}
                Err(e) => {
                    tracing::debug!("fleet::heartbeat: tenant_id write-back non-fatal: {e}");
                }
            }
        }
        // D2: the same body carries this device's drain state. An absent or
        // unparseable object folds to `Unknown`, never to clear.
        // The device's dispatch role rides in the same `drain` object; an
        // absent one keeps today's behaviour.
        Ok(HeartbeatOutcome::Registered {
            drain: crate::coord_drain_state::parse_register_response(&body),
            dispatch_role: crate::coord_drain_state::parse_register_role(&body),
        })
    } else {
        let body = resp.text().await.unwrap_or_default();
        // Phase 2 of the unknown-tenant plan: coord returns HTTP 400
        // `{"error":"unknown_tenant","tenant_id":"<uuid>", ...}` when our
        // tenant_id is not present in coord.tenants. A stale paired_user.json
        // would 400 here forever (30s cadence) — warn once, then keep
        // returning Err so the caller logs+swallows (same posture as the
        // tenant_id-unresolvable skip; we never exit the runner).
        if status.as_u16() == 400 {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
                if json.get("error").and_then(|v| v.as_str()) == Some("unknown_tenant") {
                    warn_unknown_tenant_once();
                    let body_tenant = json
                        .get("tenant_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("<unknown>");
                    return Err(format!(
                        "coord rejected heartbeat: unknown_tenant (tenant_id={body_tenant}); \
                         see warn-once log"
                    ));
                }
            }
        }
        let excerpt: String = body.chars().take(200).collect();
        Err(format!("coord returned {status} for POST {url}: {excerpt}"))
    }
}

// =============================================================================
// PR Merge Orchestrator Phase 8 D8.0 — Claude Code availability probe.
//
// The auditor + merge-specialist spawn paths require an audit-capable device
// (paired + `claude --version` resolves). The runner self-probes and reports
// the result on every heartbeat tick (`coord.devices.claude_code_available`).
//
// Probe is cached in-process for 60s — `claude --version` is cheap (<100ms
// typical) but spawning a subprocess every 30s heartbeat is wasteful and
// adds spurious load on the host. Cache invalidates after 60s, so a fresh
// install / uninstall / PATH change is reflected within at most 1.5
// heartbeat intervals.
// =============================================================================

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use std::sync::Mutex;

/// Cached result of the most recent `claude --version` probe + when it
/// was taken. `Mutex` serializes the (cheap, infrequent) re-probe call.
static CLAUDE_PROBE_CACHE: Mutex<Option<(bool, std::time::Instant)>> = Mutex::new(None);

/// Cache TTL — 60s. Picked to be slightly larger than the default
/// heartbeat interval (30s), so two consecutive heartbeats reuse a
/// single probe result. Override via `COORD_CLAUDE_PROBE_TTL_SECS` for
/// tests.
fn claude_probe_ttl() -> Duration {
    let secs: u64 = std::env::var("COORD_CLAUDE_PROBE_TTL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    Duration::from_secs(secs)
}

/// Detect whether `claude --version` resolves on PATH. Returns `true`
/// iff `claude` is invokable AND exits 0 within a 3s budget.
///
/// Cached per [`CLAUDE_PROBE_CACHE`] for [`claude_probe_ttl`]. The
/// probe is `no_window("claude").arg("--version")` with stdout +
/// stderr captured (so a Claude Code that prints to stderr still counts
/// as available). A child that times out, panics, or never spawns
/// counts as unavailable.
pub fn claude_code_probe() -> bool {
    {
        // Fast-path: cache hit.
        let guard = CLAUDE_PROBE_CACHE.lock();
        if let Ok(g) = guard {
            if let Some((cached, taken)) = *g {
                if taken.elapsed() < claude_probe_ttl() {
                    return cached;
                }
            }
        }
    }
    let detected = detect_claude_code_now();
    if let Ok(mut g) = CLAUDE_PROBE_CACHE.lock() {
        *g = Some((detected, std::time::Instant::now()));
    }
    detected
}

/// Uncached one-shot probe. Pure side-effect (spawns + waits on a
/// subprocess); should never be called from a hot path directly.
fn detect_claude_code_now() -> bool {
    use std::time::Instant;

    let started = Instant::now();
    let child = crate::process_helpers::no_window("claude")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            debug!("claude_code_probe: spawn failed ({e}) — treating as unavailable");
            return false;
        }
    };
    // Bounded wait: poll at 50ms intervals up to 3s. Avoids dragging the
    // heartbeat tick when a `claude` binary is wedged.
    let deadline = started + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let ok = status.success();
                debug!(
                    "claude_code_probe: claude --version exited status={:?} ok={ok} in {}ms",
                    status.code(),
                    started.elapsed().as_millis()
                );
                return ok;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    warn!(
                        "claude_code_probe: claude --version exceeded 3s budget — treating as unavailable"
                    );
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                warn!("claude_code_probe: try_wait failed ({e}) — treating as unavailable");
                return false;
            }
        }
    }
}

// The loop that drives `heartbeat_to_coord` (`spawn_heartbeat`) lives in
// `fleet/heartbeat_loop.rs`, with its tick timeout, stall warning and periodic
// summary line.

// =============================================================================
// Primary-tree state publisher
// (plan 2026-05-19-coordinator-production-readiness.md Phase 1)
//
// Periodically walks each qontinui-* repo under `D:/qontinui-root/` (resolved
// from `QONTINUI_ROOT` else the platform default), runs `git status --porcelain`
// + `git rev-parse HEAD` + `git symbolic-ref --short HEAD` + mtime-scans the
// working tree, then POSTs one row per repo to `<base>/coord/trees/upsert`.
//
// Mirrors `heartbeat_to_coord` above and its loop, `heartbeat_loop::spawn_heartbeat`:
// - Reuses `load_device_file` for identity.
// - Reuses `profiles::connected_coord_base` for the coord HTTP endpoint.
// - Best-effort: errors `warn!` and the next tick retries; the loop never
//   panics.
// - Same `MissedTickBehavior::Skip` posture so a system suspend doesn't
//   blast catch-up ticks.
//
// NOT supervisor-side: the supervisor is dev-only and doesn't run on
// production fleet machines (see PR #179's commit message). The runner
// is the universal vantage point — every fleet host has one.
// =============================================================================

/// `POST /coord/trees/upsert` body (mirror of
/// `qontinui-coord/src/primary_trees.rs::UpsertRequest`).
#[derive(Debug, serde::Serialize)]
struct TreeStatePayload {
    device_id: uuid::Uuid,
    repo: String,
    branch: String,
    head_sha: String,
    dirty: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    dirty_files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_edit_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Commits HEAD is behind `origin/<branch>` (or `origin/main` if
    /// HEAD is detached). Reflects last-fetched remote state — no
    /// network fetch is performed. `None` if neither remote ref
    /// resolves locally.
    #[serde(skip_serializing_if = "Option::is_none")]
    behind_count: Option<i32>,
    /// True when HEAD is detached (not pointing at a named branch).
    /// `None` if status couldn't be determined.
    #[serde(skip_serializing_if = "Option::is_none")]
    head_detached: Option<bool>,
    /// `git ls-files --others --exclude-standard` count — files not
    /// tracked and not gitignored. The orphan-untracked-file signal.
    #[serde(skip_serializing_if = "Option::is_none")]
    untracked_count: Option<i32>,
    /// Commits the LOCAL default branch (`main`) is ahead of
    /// `origin/<default>` — unpushed local commits on default
    /// (`git rev-list --count origin/<default>..<default>`). Computed
    /// regardless of which branch is currently checked out (it's a
    /// property of the local default ref, not HEAD). The coord-side
    /// `repo_pull` verdict keys on this: a clean default-branch tree
    /// with `local_ahead > 0` is DIVERGED and must escalate rather than
    /// auto-ff. `None` when `origin/<default>` or the local `<default>`
    /// ref doesn't resolve (coord persists the column's `DEFAULT 0`).
    #[serde(skip_serializing_if = "Option::is_none")]
    local_ahead: Option<i32>,
    /// Commits HEAD is behind `origin/<default_branch>` — the distance
    /// from the canonical default ref, computed ONLY when the tree is
    /// parked on a NON-default named branch (`branch` known,
    /// `default_branch` known, and they differ). `None` otherwise: on the
    /// default branch the existing `behind_count` (vs `origin/<branch>`,
    /// which == `origin/<default>`) already covers it, and detached/
    /// unknown-branch states can't name a meaningful comparison branch.
    /// A checkout parked on a squash-merged feature branch reads `0` for
    /// `behind_count` (its own remote ref hasn't advanced) — the distance
    /// from `origin/<default>` is the signal that catches that stale tree.
    /// Reflects last-fetched remote state — no network fetch. `None` if
    /// the `rev-list` fails (e.g. `origin/<default>` unresolved locally).
    #[serde(skip_serializing_if = "Option::is_none")]
    behind_default_count: Option<i32>,
    /// Total count of dirty (porcelain) entries BEFORE the
    /// MAX_DIRTY_FILES_REPORTED truncation applied to `dirty_files`. Lets
    /// coord's WIP-attribution clear path distinguish a COMPLETE dirty_files
    /// list (dirty_total <= reported len) from a capped sample (dirty_total >
    /// reported len) so it never wrongly clears a still-dirty file dropped from
    /// the truncated sample. `None` only if status couldn't be determined.
    #[serde(skip_serializing_if = "Option::is_none")]
    dirty_total: Option<i32>,
    /// Phase 8b (plan 2026-07-02-session-scoped-multi-tenant-device-binding,
    /// Phase 8 item 7 / D2 site 13): EXPLICIT tenant attribution — the
    /// device DEFAULT binding, since primary trees are canonical
    /// device-scoped checkouts (agent worktrees are coord-stamped at
    /// allocate and never published here). Explicit-wins coord-side once
    /// Phase 5's resolver deploys; today's coord ignores the extra field.
    /// Omitted when the runner has no resolvable default binding. Filled by
    /// the publisher alongside `device_id` (identity-side, not per-repo).
    #[serde(skip_serializing_if = "Option::is_none")]
    tenant_id: Option<uuid::Uuid>,
    /// Application ID associated with this repository (fleet-fresh test-target
    /// routing). Stamped by the publisher: `Some(app.app_id)` for app-repo
    /// trees (from `project.apps` registry), `None` for plain `qontinui-*`
    /// repos. Used by dispatcher to route tests to fresh app instances.
    #[serde(skip_serializing_if = "Option::is_none")]
    app_id: Option<String>,
}

/// Maximum number of dirty paths included per row (the column is unbounded
/// but operator triage doesn't benefit from a 10k-row dump). Anything past
/// this is silently truncated; `dirty=true` still flags the tree.
const MAX_DIRTY_FILES_REPORTED: usize = 50;

/// Machine-local artifacts the runner drops into a managed repo's working
/// tree: the per-session coord-mcp proxy `.mcp.json` (holds device-scoped
/// proxy keys — must never be committed), the `agent-worktrees/` /
/// `.agent-worktrees/` checkout roots, and `.coord-mcp-status`, the breadcrumb
/// `coord_mcp` writes on the DEGRADED provisioning path (no JWT, unresolvable
/// port, failed reachability probe). Left untracked they make `capture_tree`
/// report `dirty=true`, which on a default branch yields a permanent
/// `wip_on_default` Hold from the pull-decision watcher — silently wedging the
/// repo-pull executor. We exclude them per-repo via `.git/info/exclude` (see
/// [`ensure_repo_info_exclude`]) rather than a committed `.gitignore`, so the
/// heal is machine-local (no per-repo PR) and a secrets file never enters git
/// history at all.
///
/// `.coord-mcp-status` wedges a SECOND consumer the same way: `/pull-scoped`
/// scopes a repo on any `git status --porcelain` output, untracked included,
/// and then refuses to pull a default-branch tree that is non-empty. Measured
/// on the operator box 2026-08-20, the breadcrumb was present in 9 canonical
/// checkouts and `qontinui-schemas` was pinned by it alone. It belongs here
/// rather than in a separate sweep because this is already the component that
/// writes the file and already heals every walked repo each publish cycle.
///
/// This roster and `agent_worktree::dirty::RUNNER_SCAFFOLDING` cover the same
/// artifacts for DIFFERENT questions, and they deliberately DIFFER -- do not
/// "sync" them. `RUNNER_SCAFFOLDING` asks "may we delete this disposable
/// worktree?"; this asks "should git stop reporting it?". `.claude` itself is on
/// neither, and must NEVER be added here: it is TRACKED in real repos
/// (`qontinui-claude-config` carries 119 paths under it), and excluding it
/// would hide every NEW `.claude/commands/*.md` from `git status` -- an
/// intended commit silently going missing. Before adding any entry here,
/// confirm `git ls-files -- <path>` is empty in every checkout.
///
/// `.claude/worktrees/` is the exception that proves that rule, and the first
/// NESTED entry on this roster. `/vet-imp` and its siblings create a real
/// registered git worktree there; left behind it makes `git status --porcelain`
/// non-empty and so pins the repo out of every `/pull-scoped` pass (Case B) and
/// into a `wip_on_default` Hold, exactly as `.coord-mcp-status` did.
///
/// The prohibition above is about `.claude` ITSELF, which is tracked. The
/// skill-created worktree container underneath it is tracked NOWHERE: measured
/// 2026-08-31, `git ls-files -- .claude/worktrees` is empty in all 35 primary
/// checkouts on the operator box, while `.claude/commands` alone carries 79
/// tracked paths in `qontinui-claude-config`. Excluding the child hides no
/// tracked file and no intended commit. (Excludes never affect tracked paths
/// anyway — the `ls-files` probe is the guard against a FUTURE `git add` of
/// something under here, not against today's behaviour.)
///
/// What this entry is NOT: a fix for a repo pinned right now. Measured the same
/// day against each repo's `origin/main` — not its checked-out branch — 9 of
/// the 35 already carry a deliberate rule covering this path, either the line
/// itself (`qontinui-claude-config` `.gitignore:18`, `qontinui-dev-notes`
/// `.gitignore:41`) or a blanket `.claude/` (coord, web, runner, schemas,
/// docs, devtools, qontinui). Three more — finetune, lib-mcp, train — match it
/// only by accident, on a bare-CR line in a CRLF `.gitignore` that ignores
/// every DIRECTORY in the repo; that is a bug in those files, not coverage to
/// rely on. The remaining 23 have no rule at all, and the publisher walks
/// every one of them. This entry closes all of that in one machine-local change
/// instead of 23 per-repo PRs — which is the roster's stated reason for
/// existing, spelled out two paragraphs up: heal via `.git/info/exclude`, not
/// via a committed `.gitignore`.
///
/// Measure that coverage against `origin/main`, never against whatever branch a
/// checkout happens to sit on. This entry was first justified as "unpins the
/// two repos that actually carry a stray one", and both halves of that were
/// wrong for the same reason: `qontinui-dev-notes` looked uncovered only
/// because the operator's checkout sat 504 commits behind the commit that added
/// `.gitignore:41`, and `qontinui-claude-config` was covered all along.
///
/// Being nested has a consequence for any FIXTURE built from this roster:
/// `git status --porcelain` COLLAPSES a wholly-untracked directory to its top
/// level, so a stray `.claude/worktrees/x` reports as `?? .claude/` unless
/// something under `.claude/` is tracked. Real repos track
/// `.claude/commands/*`, so they report the nested path individually and the
/// exclude applies; a scratch fixture does not, and must commit a placeholder
/// under the parent to reproduce the real shape (see the roster test).
///
/// The three coord-mcp names are `coord_mcp`'s own constants, not retyped
/// literals: `coord_mcp` writes those files and also excludes them where it
/// writes them (`provision_exclude::exclude_workdir_artifacts`, for the repos
/// and linked worktrees this publisher-cycle heal never reaches), so the two
/// rosters cannot drift apart.
const MANAGED_REPO_EXCLUDES: &[&str] = &[
    crate::coord_mcp::MCP_JSON_FILE,
    "agent-worktrees/",
    ".agent-worktrees/",
    crate::coord_mcp::COORD_MCP_STATUS_FILE,
    // The breadcrumb's atomic-replace temp file (`coord_mcp::replace_breadcrumb`),
    // which a crash between its write and its rename would leave behind.
    crate::coord_mcp::COORD_MCP_STATUS_TMP_GLOB,
    ".claude/worktrees/",
];

/// The one in-process lock every `.git/info/exclude` writer holds across its
/// read-modify-write: [`ensure_repo_info_exclude`], the shared-branch
/// allocation block's add / remove / sweep
/// (`agent_worktree::shared_branch_restore`), and the provisioners'
/// per-path block (`provision_exclude::update_exclude`). In-process only —
/// another runner process on the same box is not excluded by it, and a block
/// such a race resurrects is reaped by the shared-branch module's stale-block
/// sweep.
pub(crate) fn info_exclude_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Read a `.git/info/exclude` for a rewrite: an absent file is empty; any
/// other read failure, and content that is not UTF-8, is an `Err`, so the
/// caller never rewrites a file it could not read faithfully.
pub(crate) fn read_info_exclude(path: &std::path::Path) -> Result<String, String> {
    match std::fs::read(path) {
        Ok(bytes) => {
            String::from_utf8(bytes).map_err(|e| format!("{} is not UTF-8 ({e})", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

/// Header line bracketing the runner-managed block in a repo's
/// `.git/info/exclude` — lets the operator see who added the entries.
const MANAGED_EXCLUDE_MARKER: &str = "# qontinui-runner: machine-local artifacts (auto-excluded)";

/// The tree publisher's per-checkout credential repair, run on every managed
/// checkout before its fetch: removes `qontinui-git-credential` helpers in the
/// checkout's SHARED git config whose binary or token file no longer exists
/// (a stopped temp runner, a crash), so the fetch does not fail on them.
/// Returns how many were removed; the removal itself, and its one info line
/// per repair, is [`crate::credential_helper::repair_dead_shared_helpers`].
fn repair_dead_credential_helpers(repo_path: &std::path::Path) -> usize {
    crate::credential_helper::repair_dead_shared_helpers(repo_path)
}

/// Idempotently ensure `<repo>/.git/info/exclude` ignores the runner's
/// machine-local artifacts ([`MANAGED_REPO_EXCLUDES`]). `.git/info/exclude` is
/// git's per-repo, NON-tracked ignore file: it hides matching UNTRACKED paths
/// exactly like `.gitignore` but without a tracked edit (which would itself
/// dirty the tree). Because exclusion applies to any matching untracked path
/// regardless of when it appeared, calling this every publish cycle also heals
/// repos that ALREADY have the stray files — so no `.gitignore` sweep is needed.
///
/// Only PRIMARY checkouts (`.git` is a directory) are handled; a linked
/// worktree's `.git` is a file pointing elsewhere, so we skip it (the publisher
/// walks primary trees anyway). Best-effort: any IO error is swallowed — a
/// missed exclude just means the tree reads dirty for one more cycle, never a
/// panic.
///
/// Also applied to a canonical checkout right before the runner switches it
/// onto a `shared_branch` agent branch
/// ([`crate::agent_worktree::shared_branch_restore::prepare_canonical_excludes`]),
/// because the session provisioned there writes these artifacts into the
/// canonical checkout itself, and a refused spawn's restore requires that
/// checkout to read fully clean.
pub(crate) fn ensure_repo_info_exclude(repo_path: &std::path::Path) {
    // `.git` as a directory == primary checkout. Skip worktree `.git` files
    // and bare/odd layouts.
    if !repo_path.join(".git").is_dir() {
        return;
    }
    let info_dir = repo_path.join(".git").join("info");
    let exclude_path = info_dir.join("exclude");
    // Every writer of a `.git/info/exclude` holds this lock across its
    // read-modify-write, so this roster heal, the shared-branch allocation
    // block (`agent_worktree::shared_branch_restore`) and the provisioners'
    // per-path block (`provision_exclude`) never lose each other's edit.
    let _excl = info_exclude_lock();
    // A file that exists but cannot be read (or is not UTF-8) is never
    // rewritten: rewriting it from an empty string would drop the operator's
    // own lines.
    let existing = match read_info_exclude(&exclude_path) {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "fleet::ensure_repo_info_exclude: {e} — left as is, so the machine-local \
                 artifacts are NOT excluded in this repo until the file is readable UTF-8"
            );
            return;
        }
    };

    // Match on whole (trimmed) lines so a substring like `.mcp.json.bak` never
    // counts as already-covered.
    let present: std::collections::HashSet<&str> = existing.lines().map(|l| l.trim()).collect();
    let missing: Vec<&str> = MANAGED_REPO_EXCLUDES
        .iter()
        .copied()
        .filter(|pat| !present.contains(*pat))
        .collect();
    if missing.is_empty() {
        return;
    }
    // Capture marker presence before `existing` is moved into `out` below;
    // `missing` holds 'static patterns so it doesn't borrow `existing`.
    let marker_present = present.contains(MANAGED_EXCLUDE_MARKER);

    if let Err(e) = std::fs::create_dir_all(&info_dir) {
        debug!("fleet::ensure_repo_info_exclude: create_dir_all {info_dir:?} failed: {e}");
        return;
    }
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !marker_present {
        out.push_str(MANAGED_EXCLUDE_MARKER);
        out.push('\n');
    }
    for pat in missing {
        out.push_str(pat);
        out.push('\n');
    }
    if let Err(e) = std::fs::write(&exclude_path, out) {
        debug!("fleet::ensure_repo_info_exclude: write {exclude_path:?} failed: {e}");
    }
}

// =============================================================================
// Fleet-skill bundle parity backstop (publish cycle)
//
// `qontinui-claude-config/.claude/skills/**` is the SOURCE humans edit.
// `qontinui-runner/src-tauri/src/fleet_skills/**` is the RENDER that
// `include_dir!` embeds into this binary ([`crate::fleet_skills`]) and writes
// into every spawned session's cwd. NOTHING propagates the first into the
// second: the copy is a hand-run cross-repo operation, so between a config edit
// landing and someone carrying it across, the fleet runs a runbook that no
// longer exists in the source of truth.
//
// Measured, and the reason this exists rather than a fourteenth hand-copy:
// THIRTEEN `fix(fleet-skills):` re-sync PRs on this repo between 2026-09-03 and
// 2026-09-06 — essentially all of which LANDED — and the bundle was drifted
// again on 2026-09-07 (3 shared files differing, 1 config-side skill unbundled).
// Coord dossier `aacecc15-98ba-43a5-b03d-efa0f59006bc`, topic
// `dossier:fleet-skill-bundle-drift`. Thirteen successful re-syncs in four days
// did not stop the drift, which is what says the missing piece is structural.
//
// This is `2026-09-03-fleet-skills-bundle-has-diverged-nine-of-nine` §5
// placement 2 / Phase 5 — recorded there, never built — adopted by reference as
// Phase 2 of
// `2026-09-05-fleet-skill-bundle-resync-is-manual-and-chronically-lagging`.
// It lives HERE, in the publish cycle beside [`MANAGED_REPO_EXCLUDES`], for
// three properties no other placement has:
//
//  1. It needs NO cross-repo credential at all. It runs on the operator's own
//     machine, where both trees are already checked out side by side, so the
//     PUBLIC-runner / PRIVATE-config boundary that blocks a runner-CI gate
//     (`qontinui-claude-config/.github/workflows/fleet-skills-parity.yml`,
//     header lines 28-45) simply does not exist here.
//  2. It widens no capability grant, so it fires no `security-and-autonomy`
//     content trigger.
//  3. CI can be bypassed; the publish cycle cannot.
//
// ## Direction of authority — stated once, because getting it backwards reverts
// ## landed work
//
// Config is the SOURCE; the bundle is the RENDER. Every runner-side commit in
// this class is explicitly a *carry* (`01c04a58`, "carry the coord-revive
// credential-door change into the bundled copy"), so the render never
// originates content. This check reports the RENDER as stale relative to the
// SOURCE, never the reverse, and the remedy it prints only ever copies
// config -> runner. A two-way sync is out of scope by decision, not oversight.
// [`crate::fleet_skills`]'s own module header carries the same statement, so the
// module that owns the directory does not tell a contributor the opposite.
//
// ## What it does on each verdict
//
// - `Drifted`  -> `error!`, naming every drifted file with its exact
//                 copy-forward command.
// - `Unknown`  -> `warn!` whose message opens with the literal token `UNKNOWN`.
//                 A tree that could not be read is NEVER reported as in sync.
//                 That is served policy `verification-and-evidence`
//                 `silent-empty-is-unknown` applied to this check's own output,
//                 and it is the requirement the plan states twice: "a silent
//                 scheduled job is the same defect one level up", and "a
//                 publish-cycle check that skips when a tree is missing must say
//                 so, not pass".
// - `InSync`   -> `debug!`. Quiet is earned only by a comparison that actually
//                 happened.
//
// EVERY pass ends in one of those three, including the ones that never reach a
// comparison: an unresolved workspace root and a panicking walk are both
// reported and persisted as `Unknown`, because a pass that says nothing at all
// is indistinguishable from a pass that found nothing wrong — the defect one
// level up that this whole check exists to close.
//
// Every verdict is also written to
// `~/.qontinui/capability/fleet-skill-bundle-parity.json` (or
// `$QONTINUI_CAPABILITY_STATE_DIR`) in the shape `capability-doctor.sh` reads,
// so a reader can distinguish "measured in sync" from "never ran". An ABSENT
// record is UNKNOWN, not health.
//
// ## Two bounds on its reach, stated rather than assumed
//
//  - **Ownership.** `spawn_tree_publisher` only starts on the instance that owns
//    shared root state, and it is `publish_tree_state`'s only caller today — so
//    on a secondary or temp runner this does not run at all, even though such an
//    instance spawns sessions that read the same bundled skills. The guard sits
//    ahead of `machine_state_publish_allowed` so a future direct caller gets it,
//    but that is future-proofing, not present reach. Widening the backstop to
//    every instance needs its own spawn and is deliberately not attempted here.
//  - **Reference frame, twice over.** It compares the two WORKING TREES on this
//    box, and the remedy it prints copies between those same two trees. It says
//    nothing about `origin/main`: a config checkout with uncommitted edits is
//    compared as it actually is. And it says nothing about the RUNNING binary
//    either — what a live session reads is the `include_dir!` tree baked in at
//    build time, so a checkout re-synced after this runner was built reads
//    IN SYNC while live sessions still hold the stale copy, and a checkout
//    drifted after a good build reads DRIFTED about a binary that is fine. This
//    check answers "what will the next runner built here ship?", which is the
//    question a fix can act on; the messages below are worded for that and for
//    nothing wider. Comparing the embedded tree instead would answer the other
//    question and is a separate change.
//
// ## Why it does NOT abort the publish, and what that costs
//
// `2026-09-03-...-nine-of-nine` Phase 5's gate reads "a divergent bundle fails
// the publish", and that wording is DELIBERATELY not implemented literally.
// It was written against "the publish" meaning the BINARY publish — its own
// justification says "the bundle only reaches a session through a published
// binary" — while the placement it names, beside [`MANAGED_REPO_EXCLUDES`], is
// the TREE-STATE TELEMETRY publisher: the loop that feeds `coord.primary_trees`,
// and through it the pull executor, the worktree census and every behind-count
// on this device.
//
// Aborting that loop over a skills-text drift converts a stale-runbook defect
// into a fleet-wide observability outage — a strictly larger harm than the one
// being detected, and one that lands the moment this ships, because the bundle
// is drifted TODAY. Deciding priority: robustness. A backstop of last resort
// that takes the operator's own box down on its first cycle gets disarmed, and
// a disarmed backstop detects nothing at all. The deviation is recorded here
// rather than smoothed over; if a future reader wants the hard stop, the place
// for it is the binary publish, not this loop.
// =============================================================================

/// Path of the SOURCE tree, relative to the workspace root, as components (so
/// this is a real path on Windows as well as Unix).
const SKILL_SOURCE_REL: &[&str] = &["qontinui-claude-config", ".claude", "skills"];

/// Path of the RENDER tree, relative to the workspace root, as components.
const SKILL_BUNDLE_REL: &[&str] = &["qontinui-runner", "src-tauri", "src", "fleet_skills"];

/// The `mechanism` id in the persisted capability record, and the record's file
/// stem.
///
/// WARNING: `capability-doctor.sh` does NOT yet know this mechanism. That
/// script's registry is a fixed `MECHS` list with a matching `stem_to_mech` arm
/// per entry, and neither carries `fleet-skill-bundle-parity` today — so the
/// record below is counted by neither `count_state` nor `--json`'s `mechanisms`
/// array, and `--boot` never mentions it. A human running the full doctor DOES
/// see it, in the free-text `RECORDS:` block, and that is the whole of the
/// integration as it stands.
///
/// The record is written in the doctor's shape anyway, because that is what
/// makes registering it a two-line edit in `qontinui-claude-config` rather than
/// a rewrite here — but until that edit lands, do not read "the doctor reports
/// this" into the fields below. Claiming a contract that does not exist is the
/// class of defect this whole check is about.
const SKILL_PARITY_MECHANISM: &str = "fleet-skill-bundle-parity";

/// Where the machine-readable verdict is written.
///
/// `$QONTINUI_CAPABILITY_STATE_DIR` FIRST, because that is the variable
/// `capability-doctor.sh` READS (`:107`); a writer that only ever wrote to
/// `~/.qontinui` would put the record somewhere the doctor is not looking, which is
/// the writer/reader divergence that script's own header records as having
/// survived undetected until 2026-09-04 — reintroduced from the other side.
fn skill_parity_record_path() -> Option<PathBuf> {
    skill_parity_record_path_from(
        std::env::var("QONTINUI_CAPABILITY_STATE_DIR")
            .ok()
            .as_deref(),
        qontinui_runner_lib::ambient::qontinui_dir().as_deref(),
    )
}

/// Pure core of [`skill_parity_record_path`], so the precedence and the
/// blank-value branch are testable without mutating the process environment
/// that other tests in this binary read. `qontinui_dir` is the ambient
/// `~/.qontinui` resolved by `ambient::qontinui_dir()` — the one seam.
fn skill_parity_record_path_from(
    state_dir: Option<&str>,
    qontinui_dir: Option<&std::path::Path>,
) -> Option<PathBuf> {
    let file = format!("{SKILL_PARITY_MECHANISM}.json");
    if let Some(dir) = state_dir {
        if !dir.trim().is_empty() {
            return Some(PathBuf::from(dir).join(&file));
        }
    }
    qontinui_dir.map(|d| d.join("capability").join(file))
}

fn join_rel(root: &std::path::Path, parts: &[&str]) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in parts {
        p.push(part);
    }
    p
}

/// Which shell the printed copy command is written for.
///
/// A parameter rather than a `cfg!` read inside the formatter, so BOTH arms are
/// testable from either host — the platform this backstop matters most on is
/// the one a Linux test run can never construct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyCommandStyle {
    /// `cp -f 'from' 'to'` — bash/sh.
    Posix,
    /// `Copy-Item -Force -LiteralPath 'from' -Destination 'to'` — PowerShell.
    ///
    /// The POSIX spelling is NOT usable there: in PowerShell `cp` aliases
    /// `Copy-Item` and `-f` is an ambiguous prefix of
    /// `-Force`/`-Filter`/`-FromSession`, so it is a hard parameter error rather
    /// than a copy.
    PowerShell,
}

/// Single-quote a path for a POSIX shell.
fn sh_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', r"'\''"))
}

/// Single-quote a path for PowerShell, where a literal `'` is doubled.
fn ps_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "''"))
}

/// The copy command a human can paste, for one shell.
///
/// Quoting is not optional: a skill path containing a space would otherwise
/// produce a command that RUNS and copies to the wrong file — a runnable
/// command that does the wrong thing, which is the one failure mode worse than
/// printing none (see [`SkillParityViolation::remedy`]).
fn copy_command(style: CopyCommandStyle, from: &std::path::Path, to: &std::path::Path) -> String {
    let (from, to) = (from.display().to_string(), to.display().to_string());
    match style {
        CopyCommandStyle::Posix => format!("cp -f {} {}", sh_quote(&from), sh_quote(&to)),
        CopyCommandStyle::PowerShell => format!(
            "Copy-Item -Force -LiteralPath {} -Destination {}",
            ps_quote(&from),
            ps_quote(&to)
        ),
    }
}

/// The shell this machine's operator is actually at.
fn native_copy_command_style() -> CopyCommandStyle {
    if cfg!(windows) {
        CopyCommandStyle::PowerShell
    } else {
        CopyCommandStyle::Posix
    }
}

/// One skill tree, read whole.
///
/// `unwalked` is not decoration: it is the PARTIAL-read state, and it is kept
/// separate from an outright read failure because a walk that silently declined
/// to descend into half a tree and then reported "no differences" is the exact
/// vacuous-pass this check exists to avoid. Its non-emptiness forces
/// [`SkillParityVerdict::Unknown`], never a pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SkillTree {
    /// Relative path (always `/`-separated) -> file bytes, verbatim.
    files: std::collections::BTreeMap<String, Vec<u8>>,
    /// Relative paths the walk refused to descend into (symlinks / reparse
    /// points). Non-empty means this read is INCOMPLETE.
    unwalked: Vec<String>,
}

/// Normalise CRLF -> LF before comparing.
///
/// This buys exactly one equivalence — a CRLF checkout of the config repo
/// against the runner's LF object store — and nothing else. A dropped trailing
/// newline, or a line break spelled lone-CR, still reports as the drift it is.
/// Mirrors `normalize_bundle_eol()` in `qontinui-claude-config`'s
/// `scripts/lint-command-frontmatter.py`, deliberately: two comparators for one
/// invariant that disagree about what "equal" means would produce a green here
/// and a red there over the same trees. Verified equivalent on the non-obvious
/// overlap case too — `b"\r\r\n"` normalises to `b"\r\n"` on both sides,
/// because Python's `bytes.replace` is left-to-right non-overlapping and the
/// loop below advances by 2 only on a match.
fn normalize_skill_eol(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'\r' && i + 1 < raw.len() && raw[i + 1] == b'\n' {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

/// Read one skill tree at `root`.
///
/// `Err` on every state where the read is not trustworthy, because callers turn
/// each one into `Unknown` and none of them turns it into a pass:
///
///  - a missing, unreadable, or symlinked root;
///  - a directory the walk could not enumerate, or a file it could not read;
///  - a path component that is not UTF-8, or is not an ordinary name — a lossy
///    conversion could make two different paths compare equal, which is a wrong
///    ANSWER rather than a missing one;
///  - two distinct paths that produce the same key, which would otherwise let
///    one file silently overwrite the other in the map and vanish from the
///    compared set.
///
/// Relative keys are built from path COMPONENTS rather than by rewriting
/// separators in a string. A backslash is a legal filename byte on Unix, so
/// `s.replace('\\', "/")` would fold a file literally named `a\b.md` onto
/// `a/b.md`; components are separator-correct on Windows and lossless on Unix.
///
/// Deliberately stricter than the reference lint on one point:
/// `read_local_skill_copies` in `qontinui-claude-config`'s
/// `scripts/lint-command-frontmatter.py` SKIPS an unreadable source file, so it
/// surfaces there as "bundled with no local copy". Here it is `Unknown` for the
/// whole pass. Neither is a green, so the two tools cannot disagree about
/// safety — only about which cause they name — and naming "I could not read it"
/// is the more honest of the two.
///
/// Windows note for a reader coming from the Python: that side needs an
/// explicit junction probe because `DirEntry.is_symlink()` is False for
/// `IO_REPARSE_TAG_MOUNT_POINT`. Rust's `FileType::is_symlink()` is true for a
/// junction, so the `is_symlink` arm below already refuses to descend into one
/// and no extra probe is needed.
fn read_skill_tree(root: &std::path::Path) -> Result<SkillTree, String> {
    // Checked BEFORE `is_dir()`, which follows the link and would answer true.
    // walkdir would then yield the root as a single un-descended symlink entry
    // and the tree would come back empty — caught by the empty-tree arm of
    // `skill_parity_verdict`, but under the wrong reason ("holds no file", said
    // about a directory that is not empty).
    if root
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(format!(
            "{} is a symlink, and the walk does not follow links, so this tree \
             cannot be compared — replace it with a real directory",
            root.display()
        ));
    }
    if !root.is_dir() {
        return Err(format!("{} is not a readable directory", root.display()));
    }
    let mut tree = SkillTree::default();
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry.map_err(|e| format!("walking {}: {e}", root.display()))?;
        let rel_path = entry.path().strip_prefix(root).map_err(|e| {
            format!(
                "{} is not under {}: {e}",
                entry.path().display(),
                root.display()
            )
        })?;
        if rel_path.as_os_str().is_empty() {
            continue; // the root itself
        }
        let mut parts: Vec<&str> = Vec::new();
        for component in rel_path.components() {
            match component {
                std::path::Component::Normal(name) => match name.to_str() {
                    Some(s) => parts.push(s),
                    None => {
                        return Err(format!(
                            "{} holds a path that is not valid UTF-8; refusing to \
                             compare a tree whose file names cannot be represented \
                             exactly",
                            root.display()
                        ))
                    }
                },
                // Defensive, and not reachable today: every component of a
                // `strip_prefix`'d walkdir path under a real directory is
                // `Normal`. Kept so a future change of walk or root cannot turn
                // a `..`/prefix component into a silently mis-keyed file.
                other => {
                    return Err(format!(
                        "{} holds an unexpected path component {other:?}",
                        root.display()
                    ))
                }
            }
        }
        let rel = parts.join("/");
        let file_type = entry.file_type();
        if file_type.is_symlink() {
            // Recorded, never followed: the destination may be outside the
            // tree, and a followed link is a comparison of something else.
            tree.unwalked.push(rel);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let bytes = std::fs::read(entry.path())
            .map_err(|e| format!("reading {}: {e}", entry.path().display()))?;
        // Defensive, and not reachable today: distinct paths cannot collide
        // once the key is built from components rather than by rewriting
        // separators. It is exactly the collision the old spelling allowed, so
        // it stays as the assertion that the fix holds.
        if tree.files.insert(rel.clone(), bytes).is_some() {
            return Err(format!(
                "{}/{rel} was read twice — two distinct paths collapsed to one \
                 key, so one of them would have vanished from the comparison",
                root.display()
            ));
        }
    }
    Ok(tree)
}

/// One bundled file that disagrees with the config-side source.
///
/// A struct rather than a formatted string because the two kinds want DIFFERENT
/// remedies and only one of them is a copy-forward: a file that drifted is
/// fixed by copying the source over it, while a file with no source at all
/// cannot be — there is nothing to copy, and printing a copy command for it
/// would be a runnable command that fails, i.e. wrong advice rather than none.
/// An earlier cut carried only the message and recovered the path by splitting
/// on whitespace, which made the remedy silently disappear the day the sentence
/// was reworded.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SkillParityViolation {
    /// Path relative to both tree roots, `/`-separated.
    rel: String,
    kind: SkillParityViolationKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillParityViolationKind {
    /// The bundled copy differs from the source. Fixable by copying forward.
    Drifted,
    /// The bundle ships a file the source of truth does not hold at all.
    NoSource,
}

impl SkillParityViolation {
    /// One line for the log, naming the bundled path and what is wrong with it.
    fn describe(&self) -> String {
        let rel = &self.rel;
        match self.kind {
            SkillParityViolationKind::Drifted => format!(
                "src-tauri/src/fleet_skills/{rel} has DRIFTED from \
                 qontinui-claude-config/.claude/skills/{rel} — sessions read the \
                 BUNDLED copy, so a runner built from this checkout ships a \
                 runbook the source of truth no longer holds"
            ),
            SkillParityViolationKind::NoSource => format!(
                "src-tauri/src/fleet_skills/{rel} is bundled into every session a \
                 runner built from this checkout spawns, but \
                 qontinui-claude-config has no readable .claude/skills/{rel} — \
                 renamed, deleted, or unreadable; either way the fleet would run \
                 a copy the source of truth does not track"
            ),
        }
    }

    /// The command that fixes this violation, when one exists.
    ///
    /// Copies between the two ABSOLUTE roots this pass actually compared, not
    /// out of `origin/main`. Those are two different reference frames, and an
    /// earlier cut mixed them: it compared working trees and then told the
    /// operator to copy `origin/main`'s bytes, so on a config checkout with
    /// uncommitted edits the check stayed red after a remedy that reported
    /// success. Detection and repair now name the same bytes.
    ///
    /// `None` for [`SkillParityViolationKind::NoSource`] deliberately: that
    /// state needs a human to decide whether the skill was renamed, deleted, or
    /// merely unreadable, and no single command settles it.
    fn remedy(
        &self,
        source_root: &std::path::Path,
        bundle_root: &std::path::Path,
    ) -> Option<String> {
        self.remedy_for(source_root, bundle_root, native_copy_command_style())
    }

    /// [`Self::remedy`] for an explicit shell — the seam the tests use to
    /// exercise the Windows spelling from a Linux run.
    ///
    /// Both sides are built with `Path::push` over the `/`-separated `rel`
    /// rather than by string concatenation, so the emitted path uses the host's
    /// own separator throughout. Concatenating produced
    /// `D:\qontinui-root\...\skills/coord-revive/SKILL.md` on Windows, which a
    /// POSIX shell reads as escape sequences and PowerShell copies to the wrong
    /// place — the two trees are compared as real paths, so the command that
    /// repairs them has to be one too.
    fn remedy_for(
        &self,
        source_root: &std::path::Path,
        bundle_root: &std::path::Path,
        style: CopyCommandStyle,
    ) -> Option<String> {
        match self.kind {
            SkillParityViolationKind::Drifted => {
                let mut from = source_root.to_path_buf();
                let mut to = bundle_root.to_path_buf();
                for part in self.rel.split('/') {
                    from.push(part);
                    to.push(part);
                }
                Some(copy_command(style, &from, &to))
            }
            SkillParityViolationKind::NoSource => None,
        }
    }
}

/// Which BUNDLED files disagree with the config-side source.
///
/// Iterates the BUNDLE, not the source, and that asymmetry is the point. A file
/// the runner ships is one the fleet actually executes, so a bundled file with
/// no source counterpart is a violation. A whole skill the runner does not
/// bundle is out of scope entirely — not bundling something is a choice, not a
/// defect — and is reported separately as a note by
/// [`unbundled_source_skills`]. Same semantics as check #33 in
/// `qontinui-claude-config`'s `scripts/lint-command-frontmatter.py`
/// (`skill_bundle_violations`), so the two agree about what a violation is.
///
/// Pure, and fed two maps rather than two directories, so every arm — including
/// the ones no real checkout can produce on demand — is exercisable by a test.
fn skill_parity_violations(
    source: &std::collections::BTreeMap<String, Vec<u8>>,
    bundled: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Vec<SkillParityViolation> {
    let mut violations = Vec::new();
    for (rel, bundled_bytes) in bundled {
        let kind = match source.get(rel) {
            None => SkillParityViolationKind::NoSource,
            // Byte-identical is the overwhelmingly common case; skipping the
            // two normalising allocations there costs one comparison.
            Some(source_bytes) if source_bytes == bundled_bytes => continue,
            Some(source_bytes) => {
                if normalize_skill_eol(source_bytes) == normalize_skill_eol(bundled_bytes) {
                    continue;
                }
                SkillParityViolationKind::Drifted
            }
        };
        violations.push(SkillParityViolation {
            rel: rel.clone(),
            kind,
        });
    }
    violations
}

/// Top-level skill directories present in the source but absent from the
/// bundle. A NOTE, never a violation — see [`skill_parity_violations`].
///
/// Keys on the first path segment, so a source file sitting DIRECTLY under
/// `.claude/skills/` (rather than inside a skill directory) is named by neither
/// this note nor [`unreachable_bundled_siblings`]. That is deliberate and
/// matches the reference lint, which makes the same choice explicitly
/// (`skill_bundle_unbundled`: "a rel with no `/` is a file sitting directly in
/// the bundle root rather than in a skill directory ... it names no skill").
/// There is none today; if one ever appears, it is invisible to both notes and
/// wants its own rule rather than a silent reinterpretation of these.
fn unbundled_source_skills(
    source: &std::collections::BTreeMap<String, Vec<u8>>,
    bundled: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Vec<String> {
    let top = |m: &std::collections::BTreeMap<String, Vec<u8>>| {
        m.keys()
            .filter_map(|k| k.split_once('/').map(|(head, _)| head.to_string()))
            .collect::<std::collections::BTreeSet<String>>()
    };
    let bundled_names = top(bundled);
    top(source)
        .into_iter()
        .filter(|name| !bundled_names.contains(name))
        .collect()
}

/// Source files INSIDE a skill the bundle already carries that the bundle
/// omits — the fleet copy cannot reach them.
///
/// A second NOTE, disjoint from [`unbundled_source_skills`] and the more
/// actionable of the two: a bundled `SKILL.md` that shells out to a sidecar the
/// bundle does not ship fails at the point of use. This is the set the
/// reference lint reports as `skill_bundle_unbundled`
/// (`qontinui-claude-config/scripts/lint-command-frontmatter.py`), and it is
/// reported rather than gated there for the same reason it is here: whether the
/// runbook actually NEEDS that file is a question about what the `SKILL.md`
/// invokes, which neither tool parses.
fn unreachable_bundled_siblings(
    source: &std::collections::BTreeMap<String, Vec<u8>>,
    bundled: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Vec<String> {
    let bundled_skills: std::collections::BTreeSet<&str> = bundled
        .keys()
        .filter_map(|k| k.split_once('/').map(|(head, _)| head))
        .collect();
    source
        .keys()
        .filter(|k| {
            k.split_once('/')
                .is_some_and(|(head, _)| bundled_skills.contains(head))
        })
        .filter(|k| !bundled.contains_key(*k))
        .cloned()
        .collect()
}

/// Two advisory note sets, carried beside every comparison verdict. Neither
/// gates; both are facts a reader of a red — or of a green — wants beside it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SkillParityNotes {
    /// Source skills the bundle does not carry at all.
    unbundled: Vec<String>,
    /// Source files inside a bundled skill that the bundle omits.
    unreachable: Vec<String>,
}

impl SkillParityNotes {
    fn is_empty(&self) -> bool {
        self.unbundled.is_empty() && self.unreachable.is_empty()
    }

    /// The trailing sentence appended to a report, or empty when there is
    /// nothing to say. Kept out of the `error!`/`debug!` bodies so a test can
    /// pin it.
    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.unbundled.is_empty() {
            parts.push(format!(
                "{} source skill(s) are not bundled at all ({})",
                self.unbundled.len(),
                self.unbundled.join(", ")
            ));
        }
        if !self.unreachable.is_empty() {
            parts.push(format!(
                "{} source file(s) inside an already-bundled skill are not \
                 bundled, so the fleet copy cannot reach them ({})",
                self.unreachable.len(),
                self.unreachable.join(", ")
            ));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(
                "\n  (notes, NOT counted as violations: {} — neither is a \
                 defect on its own)",
                parts.join("; ")
            )
        }
    }
}

/// The outcome of one parity pass. Three states, and `Unknown` is a first-class
/// one rather than a flavour of pass.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SkillParityVerdict {
    /// Both trees were read whole and every bundled file matches.
    InSync {
        compared: usize,
        notes: SkillParityNotes,
    },
    /// Both trees were read whole and at least one bundled file disagrees.
    Drifted {
        violations: Vec<SkillParityViolation>,
        compared: usize,
        notes: SkillParityNotes,
    },
    /// The comparison could not be made. NEVER a pass.
    Unknown { reason: String },
}

impl SkillParityVerdict {
    /// The short machine-readable tag written into the capability record.
    fn tag(&self) -> &'static str {
        match self {
            Self::InSync { .. } => "in_sync",
            Self::Drifted { .. } => "drifted",
            Self::Unknown { .. } => "unknown",
        }
    }

    /// The same verdict in `capability-doctor.sh`'s own vocabulary, so that
    /// script's free-text `RECORDS:` line says something rather than `?`, and so
    /// registering this mechanism there later needs no change here. It is NOT
    /// counted by that script's `count_state` today — see
    /// [`SKILL_PARITY_MECHANISM`] for why.
    fn doctor_state(&self) -> &'static str {
        match self {
            Self::InSync { .. } => "OPERATIVE",
            Self::Drifted { .. } => "DEGRADED",
            Self::Unknown { .. } => "UNKNOWN",
        }
    }

    /// One line naming the finding, for the doctor's `reason` field. Never
    /// empty — a record whose state is DEGRADED and whose reason is blank
    /// renders as a shrug.
    fn reason(&self) -> String {
        match self {
            Self::InSync { compared, .. } => {
                format!("{compared} bundled file(s) match the source of truth")
            }
            Self::Drifted {
                violations,
                compared,
                ..
            } => {
                // Capped: this is the ONE-LINE field `capability-doctor.sh`
                // renders, and its `json_field` reader truncates at the first
                // `"` anyway. The full list is in `violations` beside it.
                const SHOWN: usize = 5;
                let named: Vec<&str> = violations
                    .iter()
                    .take(SHOWN)
                    .map(|v| v.rel.as_str())
                    .collect();
                let more = violations.len().saturating_sub(named.len());
                format!(
                    "{} of {compared} bundled file(s) disagree with the source \
                     of truth: {}{}",
                    violations.len(),
                    named.join(", "),
                    if more > 0 {
                        format!(", +{more} more")
                    } else {
                        String::new()
                    }
                )
            }
            Self::Unknown { reason } => reason.clone(),
        }
    }
}

/// Fold two tree READS into a verdict.
///
/// Split from the IO so every arm is testable, including the three the plan
/// requires be demonstrated: a drifted pair, a matched pair, and a tree that
/// could not be read.
///
/// Order matters. Each `Unknown` arm below is a state in which a comparison
/// WOULD have produced an answer that is not evidence:
///
///  - either side unreadable — nothing to compare;
///  - either side partially walked — a comparison over an unknown subset, which
///    would report "no differences" about files it never opened;
///  - the bundle empty — this pass holds no evidence to gate on (and an empty
///    bundle against a populated source is a broken checkout, not 14 deletions);
///  - the source empty — the same, one side over. A populated bundle against an
///    empty source would otherwise render as "every bundled file is orphaned",
///    which names the wrong cause.
fn skill_parity_verdict(
    source: Result<SkillTree, String>,
    bundled: Result<SkillTree, String>,
) -> SkillParityVerdict {
    let source = match source {
        Ok(t) => t,
        Err(e) => {
            return SkillParityVerdict::Unknown {
                reason: format!("the SOURCE tree could not be read: {e}"),
            }
        }
    };
    let bundled = match bundled {
        Ok(t) => t,
        Err(e) => {
            return SkillParityVerdict::Unknown {
                reason: format!("the BUNDLE tree could not be read: {e}"),
            }
        }
    };
    if !source.unwalked.is_empty() || !bundled.unwalked.is_empty() {
        let mut named: Vec<String> = source
            .unwalked
            .iter()
            .map(|r| format!("SOURCE .claude/skills/{r}"))
            .collect();
        named.extend(
            bundled
                .unwalked
                .iter()
                .map(|r| format!("BUNDLE src-tauri/src/fleet_skills/{r}")),
        );
        return SkillParityVerdict::Unknown {
            reason: format!(
                "{} path(s) were NOT COMPARED because the walk does not follow \
                 links ({}); replace the link with a real directory",
                named.len(),
                named.join(", ")
            ),
        };
    }
    if bundled.files.is_empty() {
        return SkillParityVerdict::Unknown {
            reason: "the BUNDLE tree resolved but holds no file, so this pass \
                     holds no evidence to compare"
                .to_string(),
        };
    }
    if source.files.is_empty() {
        return SkillParityVerdict::Unknown {
            reason: "the SOURCE tree resolved but holds no file, so this pass \
                     holds no evidence to compare"
                .to_string(),
        };
    }
    let violations = skill_parity_violations(&source.files, &bundled.files);
    let notes = SkillParityNotes {
        unbundled: unbundled_source_skills(&source.files, &bundled.files),
        unreachable: unreachable_bundled_siblings(&source.files, &bundled.files),
    };
    let compared = bundled.files.len();
    if violations.is_empty() {
        SkillParityVerdict::InSync { compared, notes }
    } else {
        SkillParityVerdict::Drifted {
            violations,
            compared,
            notes,
        }
    }
}

/// The body of a `Drifted` report.
///
/// A function rather than an inline `format!` so a test can pin what it says —
/// in particular the direction of authority, which lives in this string and
/// nowhere else at runtime.
///
/// `style` is a parameter rather than a `native_copy_command_style()` call
/// inside, for the same reason [`SkillParityViolation::remedy_for`] takes one:
/// otherwise the whole report is host-dependent and can only be asserted on the
/// platform the test happens to run on. `report_skill_parity` supplies the
/// native one.
fn drift_report(
    violations: &[SkillParityViolation],
    compared: usize,
    notes: &SkillParityNotes,
    source_root: &std::path::Path,
    bundle_root: &std::path::Path,
    style: CopyCommandStyle,
) -> String {
    let remedies: Vec<String> = violations
        .iter()
        .filter_map(|v| v.remedy_for(source_root, bundle_root, style))
        .collect();
    // THREE-way, not two. When every violation is `NoSource` there are no
    // copy-forwards at all, and the two-way form named a category with no
    // members ("...and the rest are copy-forwards:" followed by nothing).
    let remedy_note = if remedies.is_empty() {
        "None of these has a source file to copy, so each needs a human to \
         decide whether the skill was renamed, deleted, or merely unreadable."
            .to_string()
    } else if remedies.len() == violations.len() {
        format!(
            "Fix by copying each path forward — the copy only ever goes source \
             -> bundle — and opening a qontinui-runner PR:\n{}",
            remedies
                .iter()
                .map(|c| format!("  {c}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    } else {
        format!(
            "{} of these has no source file to copy and needs a human to decide \
             whether the skill was renamed, deleted, or merely unreadable. The \
             rest are copy-forwards — the copy only ever goes source -> bundle \
             — and want a qontinui-runner PR:\n{}",
            violations.len() - remedies.len(),
            remedies
                .iter()
                .map(|c| format!("  {c}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    format!(
        "DRIFTED — {n} of {compared} bundled skill file(s) disagree with the \
         source of truth. A session reads the BUNDLED copy, never this repo's, \
         so a runner built from this checkout ships {n} runbook(s) that {source} \
         no longer holds.\n{list}\nThe source is {source}; the bundle is \
         {bundle}. {remedy_note}{notes}",
        n = violations.len(),
        source = source_root.display(),
        bundle = bundle_root.display(),
        list = violations
            .iter()
            .map(|v| format!("  - {}", v.describe()))
            .collect::<Vec<_>>()
            .join("\n"),
        notes = notes.describe(),
    )
}

/// The drift that was logged last. The record on disk is written every pass.
static LAST_SKILL_DRIFT: std::sync::Mutex<Vec<SkillParityViolation>> =
    std::sync::Mutex::new(Vec::new());

/// Does this drift differ from the one before? Said once, it stands.
fn drift_is_news(
    last: &std::sync::Mutex<Vec<SkillParityViolation>>,
    now: &[SkillParityViolation],
) -> bool {
    let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
    if *last == now {
        return false;
    }
    *last = now.to_vec();
    true
}

/// Say the verdict out loud. See the header block for why `Drifted` does not
/// abort the publish, and why `Unknown` is a distinct level from `Drifted`
/// rather than the same one: collapsing them makes a device that simply has no
/// `qontinui-claude-config` checkout — a supported configuration, and the very
/// reason [`crate::fleet_skills`] embeds the tree at all — indistinguishable
/// from a fleet running a stale runbook. One of those is a defect; the other is
/// a measurement gap. Both are loud, and both message bodies open on a
/// grep-able literal token, so nothing depends on the reader noticing a level.
fn report_skill_parity(
    verdict: &SkillParityVerdict,
    source_root: &std::path::Path,
    bundle_root: &std::path::Path,
) {
    match verdict {
        SkillParityVerdict::InSync { compared, notes } => {
            drift_is_news(&LAST_SKILL_DRIFT, &[]);
            debug!(
                "fleet::skill_parity: IN SYNC — {compared} bundled file(s) match \
                 {source}{notes}",
                source = source_root.display(),
                notes = notes.describe(),
            );
        }
        SkillParityVerdict::Drifted {
            violations,
            compared,
            notes,
        } => {
            if !drift_is_news(&LAST_SKILL_DRIFT, violations) {
                debug!(
                    "fleet::skill_parity: DRIFTED as before, {}",
                    violations.len()
                );
                return;
            }
            error!(
                "fleet::skill_parity: {}",
                drift_report(
                    violations,
                    *compared,
                    notes,
                    source_root,
                    bundle_root,
                    native_copy_command_style(),
                )
            );
        }
        SkillParityVerdict::Unknown { reason } => {
            warn!(
                "fleet::skill_parity: UNKNOWN — the fleet-skill bundle could NOT \
                 be compared this pass, so this is NOT a pass: {reason}. Source \
                 {source}; bundle {bundle}. Until this resolves, nothing on this \
                 device knows whether every spawned session is reading a current \
                 runbook or a stale one.",
                source = source_root.display(),
                bundle = bundle_root.display()
            );
        }
    }
}

/// The capability record's body, in `capability-doctor.sh`'s shape.
///
/// `mechanism`, `state`, `reason` and `written_at` are that script's contract
/// (`capability-doctor.sh:56-60`); without `state` it renders this record as
/// `?` no matter what the file says, and without `mechanism` the record binds
/// to nothing. `verdict` and the rest are carried alongside for a reader who
/// wants more than one line.
fn skill_parity_record_json(
    verdict: &SkillParityVerdict,
    source_root: &std::path::Path,
    bundle_root: &std::path::Path,
) -> serde_json::Value {
    let (violations, compared, notes) = match verdict {
        SkillParityVerdict::InSync { compared, notes } => {
            (Vec::new(), Some(*compared), notes.clone())
        }
        SkillParityVerdict::Drifted {
            violations,
            compared,
            notes,
        } => (
            violations.iter().map(|v| v.describe()).collect::<Vec<_>>(),
            Some(*compared),
            notes.clone(),
        ),
        SkillParityVerdict::Unknown { .. } => (Vec::new(), None, SkillParityNotes::default()),
    };
    serde_json::json!({
        "mechanism": SKILL_PARITY_MECHANISM,
        "state": verdict.doctor_state(),
        "reason": verdict.reason(),
        // `%Y-%m-%dT%H:%M:%SZ`, NOT `to_rfc3339()`. Every other capability-record
        // writer in the fleet emits this shape, and `capability-doctor.sh`'s
        // `iso_to_epoch` parses an RFC3339 `+00:00` offset only on its GNU-`date`
        // rung — on a box without it, a fractional-second `+00:00` stamp reads
        // "unparseable -- not current" and a fresh verdict is discarded as stale.
        "written_at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "verdict": verdict.tag(),
        "source_root": source_root.display().to_string(),
        "bundle_root": bundle_root.display().to_string(),
        "compared": compared,
        "violations": violations,
        "unbundled_source_skills": notes.unbundled,
        "unreachable_bundled_siblings": notes.unreachable,
    })
}

/// Write the record to an explicit path. Split from
/// [`persist_skill_parity`] so a test can drive it without touching the
/// process environment or the operator's `$HOME`.
///
/// Written to a sibling temp file and RENAMED, which is atomic on both
/// platforms for a same-directory target: `std::fs::write` truncates first, so
/// a concurrent reader (`capability-doctor.sh`, a session) can otherwise
/// observe half a JSON document and conclude the record is corrupt.
fn persist_skill_parity_to(path: &std::path::Path, body: &serde_json::Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("create_dir_all {}: {e}", dir.display()))?;
    }
    let bytes =
        serde_json::to_vec_pretty(body).map_err(|e| format!("serialising the verdict: {e}"))?;
    // The temp name carries the PID. A fixed one is atomic only WITHIN a
    // process: two runners sharing `$HOME` (a primary plus a supervisor-spawned
    // temp runner) would both write the same temp path, and one could rename the
    // other's half-written bytes into place — the torn read this rename exists
    // to prevent, relocated across processes.
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {} -> {}: {e}", tmp.display(), path.display())
    })
}

/// Persist the verdict so it is readable without scraping the log, and so
/// "measured in sync" is distinguishable from "never ran".
///
/// A failure to write is `warn!`ed rather than swallowed: a record that
/// silently stops being written leaves a stale verdict looking current, which
/// is this check's own failure mode one level up.
fn persist_skill_parity(
    verdict: &SkillParityVerdict,
    source_root: &std::path::Path,
    bundle_root: &std::path::Path,
) {
    let path = match skill_parity_record_path() {
        Some(p) => p,
        None => {
            warn!("fleet::skill_parity: no home directory; verdict not persisted");
            return;
        }
    };
    let body = skill_parity_record_json(verdict, source_root, bundle_root);
    if let Err(e) = persist_skill_parity_to(&path, &body) {
        warn!("fleet::skill_parity: {e}");
    }
}

/// One parity pass against the two trees under `root`. Blocking IO — call from
/// a blocking context.
fn run_skill_bundle_parity_check(root: &std::path::Path) {
    let source_root = join_rel(root, SKILL_SOURCE_REL);
    let bundle_root = join_rel(root, SKILL_BUNDLE_REL);
    let verdict =
        skill_parity_verdict(read_skill_tree(&source_root), read_skill_tree(&bundle_root));
    report_skill_parity(&verdict, &source_root, &bundle_root);
    persist_skill_parity(&verdict, &source_root, &bundle_root);
}

/// The verdict for a pass that never reached a comparison. Always `Unknown`,
/// stated as a named function so a test can pin that — silence from a backstop
/// is indistinguishable from a clean pass, and these are the two states where
/// silence used to happen.
fn skill_parity_unreached_verdict(reason: String) -> SkillParityVerdict {
    SkillParityVerdict::Unknown { reason }
}

/// Report and persist an `Unknown` for a pass that never reached a comparison.
///
/// `roots` carries the two tree paths when they were resolved and `None` when
/// they were not. The panicking-walk caller HAS them — the panic happened
/// inside the walk, not before it — and a record claiming
/// `source_root: "<not resolved>"` about a root that resolved fine states
/// something untrue and hides which trees the dead pass was looking at.
fn report_skill_parity_unreached(
    reason: String,
    roots: Option<(&std::path::Path, &std::path::Path)>,
) {
    let unresolved = std::path::Path::new("<not resolved>");
    let (source_root, bundle_root) = roots.unwrap_or((unresolved, unresolved));
    let verdict = skill_parity_unreached_verdict(reason);
    report_skill_parity(&verdict, source_root, bundle_root);
    persist_skill_parity(&verdict, source_root, bundle_root);
}

/// Parse the throttle interval from the raw env value. Pure so the FLOOR — the
/// only branch in here with any logic — is testable without mutating the
/// process environment, which other tests in this binary read.
fn parse_skill_parity_interval(raw: Option<&str>) -> Duration {
    let secs = match raw {
        Some(s) => match s.parse::<u64>() {
            Ok(n) => n,
            Err(_) => {
                // Said out loud: an operator who mistyped the value would
                // otherwise have no way to see that the throttle they thought
                // they set is not the one running.
                warn!(
                    "fleet::skill_parity: FLEET_SKILL_PARITY_INTERVAL_SECS={s:?} is not \
                     a number of seconds; using the 900s default"
                );
                900
            }
        },
        None => 900,
    };
    Duration::from_secs(secs.max(60))
}

/// How often the parity check runs. `FLEET_SKILL_PARITY_INTERVAL_SECS`,
/// default 900s, floored at 60s.
///
/// A throttle, not a kill switch: the check still runs, and the floor stops a
/// misread env var turning it into a per-second tree walk. The throttle exists
/// because the publish cycle ticks every 60s while this verdict changes at the
/// speed of a cross-repo PR — and an `error!` every 60s for days is precisely
/// the second-order harm the dossier names, where a permanently red signal
/// trains its readers to ignore it. Rate-limiting the SAYING is not the same as
/// rate-limiting the KNOWING: the persisted record carries `written_at`, so a
/// reader can always age the verdict rather than infer it from log volume.
fn skill_parity_interval() -> Duration {
    parse_skill_parity_interval(
        std::env::var("FLEET_SKILL_PARITY_INTERVAL_SECS")
            .ok()
            .as_deref(),
    )
}

/// Process-global last-run timestamp for the interval gate.
fn last_skill_parity_at() -> &'static std::sync::Mutex<Option<std::time::Instant>> {
    static LAST: std::sync::OnceLock<std::sync::Mutex<Option<std::time::Instant>>> =
        std::sync::OnceLock::new();
    LAST.get_or_init(|| std::sync::Mutex::new(None))
}

/// True when the parity check is due (never run, or last run at least
/// [`skill_parity_interval`] ago). Records `now` when it returns true, so
/// back-to-back ticks do not double-walk. Mirrors [`fetch_due`].
fn skill_parity_due(now: std::time::Instant) -> bool {
    skill_parity_due_at(now, skill_parity_interval())
}

/// [`skill_parity_due`] with the interval supplied, so the reopen half of the
/// gate — "at least `interval` ago is due again" — is testable without waiting
/// out a 900s throttle or mutating the process environment.
fn skill_parity_due_at(now: std::time::Instant, interval: Duration) -> bool {
    let mut last = match last_skill_parity_at().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let due = match *last {
        Some(prev) => now.duration_since(prev) >= interval,
        None => true,
    };
    if due {
        *last = Some(now);
    }
    due
}

/// Run one parity pass if it is due, on a detached task.
///
/// Four things about the shape, each of them a fix for a way this could have
/// gone quiet, gone slow, or gone missing:
///
///  - **The due-check comes FIRST, and everything after it is inside the
///    blocking closure.** `qontinui_root()` is not a cheap getter: it goes
///    through `workspace_paths::workspace_root()` -> `get_setting::<PathSettings>()`
///    -> `load_settings_full()`, which can mint a `local_user_id`, rewrite the
///    operator's settings file and reach the OS keyring. Resolving it before the
///    throttle would pay that on every 60s tick instead of once per interval,
///    and resolving it in the ASYNC body would run that IO — plus the record
///    write — on a runtime worker thread.
///  - **Every panic reaches a verdict.** The whole body runs under one
///    `spawn_blocking`, so a panic in the root resolution is caught by the same
///    `JoinError` arm as a panic in the walk. An earlier cut resolved the root
///    in the async body, where a panic was captured by the dropped `JoinHandle`
///    and discarded — no log, no record, and the throttle already stamped, so
///    nothing ran again for the whole interval.
///  - **An unresolved root is UNKNOWN, not silence.** `workspace_root()`
///    documents itself as degrading to `None` rather than failing, and a `None`
///    here is a LARGER absence than a missing tree — so it gets the same loud
///    treatment rather than an empty `if let`.
///  - **Detached, so nothing waits on it.** The verdict is delivered by log and
///    record rather than returned, so awaiting two tree walks and a file write
///    would buy a caller nothing.
fn spawn_skill_parity_pass_if_due() {
    if !skill_parity_due(std::time::Instant::now()) {
        return;
    }
    // `tokio::spawn` panics off-runtime. `publish_tree_state` is `pub` and this
    // block's own comment invites new callers, so refuse loudly rather than
    // taking the whole caller down over a backstop.
    if tokio::runtime::Handle::try_current().is_err() {
        warn!(
            "fleet::skill_parity: no tokio runtime on this call path, so the \
             parity pass did not run; this is UNKNOWN, not a pass"
        );
        return;
    }
    tokio::spawn(async move {
        let joined = spawn_blocking_tracked(|| match qontinui_root() {
            Some(root) => {
                let roots = (
                    join_rel(&root, SKILL_SOURCE_REL),
                    join_rel(&root, SKILL_BUNDLE_REL),
                );
                run_skill_bundle_parity_check(&root);
                Some(roots)
            }
            None => {
                report_skill_parity_unreached(
                    format!(
                        "the workspace root did not resolve, so neither tree could be \
                         located — set the \"{}\" setting to the folder that holds them",
                        qontinui_types::paths::WORKSPACE_ROOT_SETTING
                    ),
                    None,
                );
                None
            }
        })
        .await;
        match joined {
            Ok(_) => {}
            Err(e) => {
                // The walk (or the root resolution) panicked. Persisting an
                // Unknown is the point: without it the previous — possibly
                // green — record keeps reading FRESH for the whole staleness
                // window while every pass since has died.
                //
                // The roots are unavailable here by construction: the closure
                // that resolved them is the thing that panicked. That is the
                // one case `<not resolved>` genuinely describes.
                report_skill_parity_unreached(format!("the parity pass panicked: {e}"), None);
            }
        }
    });
}

/// Resolve the root directory the publisher walks for qontinui-* repos.
///
/// Delegates to [`crate::workspace_paths`], the single door to this question —
/// this was one of four byte-similar copies, each with a hardcoded
/// `D:/qontinui-root` Windows arm, collapsed in Phase 2 of
/// `2026-08-04-remove-hardcoded-machine-paths-from-product-code`.
///
/// Still `Option`: a miss means this publish pass finds no repos and says so
/// (see the "no workspace root resolved" log below), which is honest
/// degradation rather than an error.
fn qontinui_root() -> Option<PathBuf> {
    crate::workspace_paths::workspace_root()
}

/// Decide which branch (if any) the `behind_default_count` rev-list should
/// compare against. Returns `Some(default_branch)` ONLY when the tree is on
/// a known, non-default named branch — i.e. `branch` is a real branch (not
/// `(detached)`), and it differs from `default_branch`. Returns `None` on
/// the default branch (where `behind_count` already covers the distance) or
/// when the branch is detached/unknown (no meaningful comparison). Pure so
/// the gating is unit-testable without shelling to git.
fn behind_default_compare_branch<'a>(branch: &str, default_branch: &'a str) -> Option<&'a str> {
    if branch == "(detached)" || branch.is_empty() {
        return None;
    }
    if branch == default_branch {
        return None;
    }
    Some(default_branch)
}

/// True when `path` is the root of a git checkout: it carries its own `.git`,
/// a directory (a primary) or a file (a linked worktree). A directory without
/// one is NOT a checkout even when git would resolve it to an enclosing repo.
fn is_checkout_root(path: &std::path::Path) -> bool {
    path.join(".git").exists()
}

/// Capture the state of a single primary git tree at `repo_path`. Returns
/// `None` when the directory isn't a git repo (no `.git/` dir). All
/// `git` calls use `process_helpers::no_window("git")` so they go through the operator's
/// PATH-resolved git — same as the rest of the runner.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn capture_tree(repo_path: &std::path::Path) -> Option<TreeStatePayload> {
    if !is_checkout_root(repo_path) {
        return None;
    }

    let repo_name = repo_path.file_name()?.to_string_lossy().to_string();

    // HEAD SHA
    let head_sha = git_out(&["-C", repo_path.to_str()?, "rev-parse", "HEAD"])
        .ok()
        .and_then(|o| {
            if o.status.success() {
                Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
            } else {
                None
            }
        })?;

    // Current branch. A NON-ZERO EXIT is git's real answer "HEAD is detached";
    // an `Err` is the probe never answering (killed at FLEET_GIT_LOCAL_TIMEOUT,
    // or unspawnable) and establishes nothing.
    //
    // Those two used to collapse: `.ok()` turned a killed child into `None`,
    // which then produced `head_detached = Some(false)` AND
    // `branch = "(detached)"` — a self-contradictory pair, published to coord
    // as observed fact about the operator's checkout. Coord keys real behaviour
    // off both (`head_detached` gates the remote-ref choice; `branch` is what
    // the tree-state console shows), so a wedged git rewrote the branch of
    // every repo it touched.
    //
    // `?` instead: publish NO tree state for this repo this tick rather than a
    // fabricated one. That is exactly what the `git status` probe immediately
    // below has always done, and the publisher re-runs on the next tick.
    let symbolic_ref = git_out(&["-C", repo_path.to_str()?, "symbolic-ref", "--short", "HEAD"])
        .map_err(|e| {
            warn!(
                "fleet: symbolic-ref for {} did not answer ({e}) — skipping this repo's \
                 tree-state this tick rather than publishing a guessed branch",
                repo_path.display()
            );
        })
        .ok()?;
    // Now always KNOWN: the `?` above returned when the probe did not answer,
    // so we only reach here with git's own verdict. The payload field stays
    // `Option<bool>` (its `None` means "old runner / undeterminable" to coord)
    // and is wrapped at the construction site.
    let head_detached = !symbolic_ref.status.success();
    let branch = if symbolic_ref.status.success() {
        String::from_utf8_lossy(&symbolic_ref.stdout)
            .trim()
            .to_string()
    } else {
        "(detached)".to_string()
    };

    // Dirty status — `git status --porcelain=v1` is one line per change.
    let status_out = git_out(&["-C", repo_path.to_str()?, "status", "--porcelain=v1"]).ok()?;
    if !status_out.status.success() {
        return None;
    }
    let status_str = String::from_utf8_lossy(&status_out.stdout);
    let dirty_files: Vec<String> = status_str
        .lines()
        .filter_map(|line| {
            // porcelain v1: XY<space>path  (XY can have spaces in
            // rename forms; we just trim and take whatever comes after
            // the first 3 chars).
            if line.len() < 4 {
                return None;
            }
            Some(line[3..].to_string())
        })
        .take(MAX_DIRTY_FILES_REPORTED)
        .collect();
    // Total dirty entries BEFORE the MAX_DIRTY_FILES_REPORTED truncation,
    // counted with the SAME entry-recognition predicate (len >= 4) used to
    // build `dirty_files`. coord compares this against the reported sample
    // length to know whether the list is complete or capped.
    let dirty_total_count = status_str.lines().filter(|line| line.len() >= 4).count() as i32;
    let dirty = !dirty_files.is_empty() || !status_str.lines().next().unwrap_or("").is_empty();

    // last_edit_at — newest mtime among the dirty files OR (when clean)
    // the HEAD commit time. The watcher's "stale-WIP" rule is about
    // *uncommitted* idleness, so the dirty-files mtime is the more
    // meaningful signal; a clean tree's commit-time is informational
    // only.
    let last_edit_at: Option<chrono::DateTime<chrono::Utc>> = if dirty {
        dirty_files
            .iter()
            .filter_map(|p| {
                let full = repo_path.join(p);
                let meta = std::fs::metadata(&full).ok()?;
                let modified = meta.modified().ok()?;
                let secs = modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()?
                    .as_secs() as i64;
                chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
            })
            .max()
    } else {
        // git -C <path> log -1 --format=%cI  — committer-date ISO-8601.
        git_out(&["-C", repo_path.to_str()?, "log", "-1", "--format=%cI"])
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    chrono::DateTime::parse_from_rfc3339(&s)
                        .ok()
                        .map(|d| d.with_timezone(&chrono::Utc))
                } else {
                    None
                }
            })
    };

    // behind_count: commits HEAD is behind `origin/<branch>` (or
    // `origin/main` when detached/no branch). Uses remote-tracking refs
    // (`origin/*`) — `capture_tree` itself performs no `git fetch`, so it
    // stays pure and fast. Freshness is the publisher's job: it runs an
    // explicit periodic `git fetch origin` (no refspec — touches only
    // `origin/*`, never the working tree) BEFORE this capture, gated by
    // `COORD_TREE_FETCH_INTERVAL_SECS` (see `publish_tree_state`). On a
    // no-manual-coding machine that explicit fetch is what keeps these
    // behind-counts honest.
    // Detached: there is no upstream branch to compare against, so fall back
    // to the repo's own trunk — resolved, not assumed to be `origin/main`.
    // On the five governed `master`-trunk repos the old literal named a ref
    // that does not exist, so `rev-list` failed and `behind_count` collapsed
    // to `None` for every detached capture.
    let remote_ref = if head_detached || branch == "(detached)" {
        format!("origin/{}", resolve_default_branch(repo_path))
    } else {
        format!("origin/{branch}")
    };
    let behind_count: Option<i32> = git_out(&[
        "-C",
        repo_path.to_str()?,
        "rev-list",
        "--count",
        &format!("HEAD..{remote_ref}"),
    ])
    .ok()
    .and_then(|o| {
        if o.status.success() {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<i32>()
                .ok()
        } else {
            None
        }
    });

    // untracked_count: `git ls-files --others --exclude-standard` — one
    // line per untracked file. The orphan-untracked-file signal that
    // catches sub-agent worktree builds spilling scratch into the
    // primary tree.
    let untracked_count: Option<i32> = git_out(&[
        "-C",
        repo_path.to_str()?,
        "ls-files",
        "--others",
        "--exclude-standard",
    ])
    .ok()
    .and_then(|o| {
        if o.status.success() {
            let s = String::from_utf8_lossy(&o.stdout);
            let n: i32 = s.lines().filter(|l| !l.is_empty()).count() as i32;
            Some(n)
        } else {
            None
        }
    });

    // local_ahead: commits the LOCAL default branch is ahead of
    // `origin/<default>` — unpushed local commits on default. Computed
    // against the default ref regardless of which branch is checked out
    // (the coord `repo_pull` verdict needs the default's divergence even
    // when the operator is sitting on a feature branch). Resolve the
    // default branch from `origin/HEAD` (e.g. `origin/main` -> `main`),
    // falling back to `main`. No network fetch — uses last-fetched refs,
    // same posture as `behind_count` above. This used to be an inlined
    // duplicate of `resolve_default_branch`; both now share one resolver.
    let default_branch = resolve_default_branch(repo_path);
    let local_ahead: Option<i32> = git_out(&[
        "-C",
        repo_path.to_str()?,
        "rev-list",
        "--count",
        &format!("origin/{default_branch}..{default_branch}"),
    ])
    .ok()
    .and_then(|o| {
        if o.status.success() {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<i32>()
                .ok()
        } else {
            // Either ref unresolved (fresh clone, no local default
            // ref, detached genesis) — report nothing; coord keeps
            // the column's DEFAULT 0.
            None
        }
    });

    // behind_default_count: commits HEAD is behind `origin/<default>` —
    // ONLY when parked on a non-default named branch (see
    // `behind_default_compare_branch`). On the default branch the existing
    // `behind_count` (vs `origin/<branch>` == `origin/<default>`) already
    // covers it, so we emit `None` there. The signal that matters: a tree
    // sitting on a squash-merged feature branch reads `behind_count == 0`
    // (its own remote ref is stale) yet is many commits behind
    // `origin/<default>`. Same no-fetch posture as `behind_count` above; a
    // failed rev-list (e.g. `origin/<default>` unresolved) → `None`, never
    // an error.
    let behind_default_count: Option<i32> =
        match behind_default_compare_branch(&branch, &default_branch) {
            Some(cmp) => git_out(&[
                "-C",
                repo_path.to_str()?,
                "rev-list",
                "--count",
                &format!("HEAD..origin/{cmp}"),
            ])
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .parse::<i32>()
                        .ok()
                } else {
                    None
                }
            }),
            None => None,
        };

    // device_id is filled in by the caller (it's identity-side, not
    // per-repo). Punch in a placeholder; the publisher overwrites it.
    // app_id is populated by the publisher if the repo is in project.apps.
    Some(TreeStatePayload {
        device_id: uuid::Uuid::nil(),
        repo: repo_name,
        branch,
        head_sha,
        dirty,
        dirty_files: if dirty_files.is_empty() {
            None
        } else {
            Some(dirty_files)
        },
        last_edit_at,
        behind_count,
        head_detached: Some(head_detached),
        untracked_count,
        local_ahead,
        behind_default_count,
        dirty_total: Some(dirty_total_count),
        tenant_id: None,
        app_id: None,
    })
}

// =============================================================================
// repo_pull executor (Coordination-Layer Pull Decision plan §5)
//
// After publishing a repo's tree state, for repos that are behind origin this
// requests coord's `repo_pull` verdict (POST /coord/trees/pull-decision,
// device-scoped) and applies the SAFE action with a re-check at apply time:
//   - Pull (timing=Now): `git pull --ff-only origin <default>` — only after
//     re-verifying the tree is still on the default branch AND clean (multi-
//     agent paranoia, /pull-scoped rule 5). ff failure → record, never force.
//   - DefaultRefSync: `git fetch origin <default>:<default>` — a pure local-ref
//     fast-forward (git refuses a non-ff ref update, so an unpushed local
//     default is never clobbered); the working tree is untouched.
//   - Pull (timing=Defer) / Hold / UpToDate: no-op this tick.
//   - Escalate (Diverged / malformed): no-op; coord put it in the operator inbox.
//
// The executor NEVER auto-stashes, `reset --hard`, `--force`, rebases, or
// touches a feature branch's working tree — the /pull-scoped hard rules are
// invariants enforced here even if a (buggy/spoofed) Decision asked otherwise.
//
// ON by default since 2026-06-12 (operator granted standing autonomous-pull
// authorization fleet-wide after the live-verified rollout): set
// `COORD_PULL_EXECUTOR_ENABLED=0` to opt a machine out locally. The runtime
// control plane is coord's per-tenant `repo_pull` autonomy dial — dialing it
// to `guidance_only` makes every executor surface recommendations without
// applying them, fleet-wide, without touching machines.
// =============================================================================

/// Is the auto-pull executor enabled? On unless `COORD_PULL_EXECUTOR_ENABLED`
/// is an explicit falsy value (`0`/`false`/`no`, case-insensitive).
fn pull_executor_enabled() -> bool {
    std::env::var("COORD_PULL_EXECUTOR_ENABLED")
        .ok()
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true)
}

// =============================================================================
// Always-on safe remote-ref refresh (repo-freshness plan, Layer 1)
//
// `capture_tree`'s behind-counts are computed against remote-tracking refs
// (`origin/*`). On a machine where nobody runs `git fetch`/`pull-all` by hand,
// those refs go stale and every behind-count silently reads 0. The publisher
// therefore runs a best-effort `git fetch origin` (NO refspec — updates only
// `origin/*` remote-tracking refs; never touches the working tree or any local
// branch ref) before each repo's `capture_tree`. `--prune` drops deleted remote
// branches so stale `origin/<merged-feature>` refs don't linger.
//
// Frequency is gated by `COORD_TREE_FETCH_INTERVAL_SECS` (defaults to the
// publish interval `COORD_TREE_PUBLISH_INTERVAL_SECS`, default 60, floor 5) so
// an operator can throttle fetch independently of publication. The gate is a
// real throttle, not a kill switch — the default fetches every publish cycle.
// =============================================================================

/// Resolve the per-repo fetch interval. Reads `COORD_TREE_FETCH_INTERVAL_SECS`,
/// falling back to `COORD_TREE_PUBLISH_INTERVAL_SECS`, then 60; floored at 5s.
fn tree_fetch_interval() -> Duration {
    let secs: u64 = std::env::var("COORD_TREE_FETCH_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .or_else(|| {
            std::env::var("COORD_TREE_PUBLISH_INTERVAL_SECS")
                .ok()
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or(60)
        .max(5);
    Duration::from_secs(secs)
}

/// Process-global per-repo last-fetch timestamps for the interval gate.
fn last_fetch_at(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, std::time::Instant>> {
    static LAST_FETCH: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    LAST_FETCH.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// True when `repo_path` is due a fetch (never fetched, or last fetch is at
/// least `tree_fetch_interval()` ago). Records `now` as the attempt time when
/// it returns true, so concurrent/back-to-back ticks don't double-fetch.
fn fetch_due(repo_path: &std::path::Path, now: std::time::Instant) -> bool {
    let interval = tree_fetch_interval();
    let mut map = match last_fetch_at().lock() {
        Ok(m) => m,
        Err(p) => p.into_inner(),
    };
    let due = match map.get(repo_path) {
        Some(prev) => now.duration_since(*prev) >= interval,
        None => true,
    };
    if due {
        map.insert(repo_path.to_path_buf(), now);
    }
    due
}

/// Best-effort `git -C <path> fetch origin --prune` (no refspec). Blocking git;
/// call from a blocking context. Non-zero/spawn errors `warn!` and return — a
/// stale ref is no worse than skipping the fetch entirely.
fn fetch_remote_refs_blocking(repo_path: &std::path::Path) {
    let path_str = match repo_path.to_str() {
        Some(s) => s,
        None => return,
    };
    match git_out_net(&["-C", path_str, "fetch", "origin", "--prune"]) {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            let excerpt: String = stderr.trim().chars().take(200).collect();
            warn!(
                "fleet::tree_publisher: git fetch origin in {} failed ({}): {excerpt}",
                repo_path.display(),
                o.status
            );
        }
        Err(e) => {
            warn!(
                "fleet::tree_publisher: git fetch origin in {} could not spawn: {e}",
                repo_path.display()
            );
        }
    }
}

/// Resolve a repo's default branch from `origin/HEAD` (`origin/main` -> `main`),
/// falling back to `main`. No network — uses the last-fetched symbolic ref.
///
/// Delegates to [`crate::git_trunk::resolve_trunk_branch`], which additionally
/// `rev-parse`-verifies each rung. That closes a real hole this function used
/// to have: `origin/HEAD` is written at clone time and never auto-refreshed,
/// so a stale one naming a deleted branch was returned verbatim and every
/// caller below then compared against a ref that does not exist — silently
/// producing `Err` (`check_if_behind`) or a refusal (`pull_and_update_app`)
/// that read like a verdict about the tree.
///
/// The `main` guess stays HERE rather than inside the resolver: these callers
/// need *some* branch name, and a visible `unwrap_or_else` at the call site is
/// how that guess stays auditable.
fn resolve_default_branch(repo_path: &std::path::Path) -> String {
    crate::git_trunk::resolve_trunk_branch(repo_path).unwrap_or_else(|| "main".to_string())
}

/// The outcome the executor reports back to coord's flywheel + logs.
struct PullOutcome {
    chosen_option: String,
    reasoning: String,
    /// `Some` git op to also append to the fleet feed (`git_ops.record`).
    git_op: Option<(String, Option<String>)>, // (op_kind, message)
}

/// The `restore_default` verdict's payload fields (chkguard Phase 3 — restore
/// a clean primary checkout parked on a merged-PR branch). Parsed from the
/// coord Decision; every field is re-verified against live git at apply time.
struct RestoreParams {
    parked_branch: String,
    /// The merged PR's head SHA — the local HEAD must STILL equal it.
    expected_head_sha: String,
    /// The merged PR number (log/audit context only).
    pr_number: Option<i64>,
}

/// Apply one safe verdict to one repo's working tree. Blocking git via the
/// caller's `spawn_blocking`. Returns the outcome to record. NEVER performs an
/// unsafe op regardless of the verdict (defense in depth, plan §5).
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn apply_pull_verdict_blocking(
    repo_path: &std::path::Path,
    verdict_kind: &str,
    timing_now: bool,
    hold_reason: Option<&str>,
    restore: Option<RestoreParams>,
) -> PullOutcome {
    let default_branch = resolve_default_branch(repo_path);
    let repo_str = repo_path.to_str().unwrap_or(".");

    match verdict_kind {
        "up_to_date" => PullOutcome {
            chosen_option: "up_to_date".to_string(),
            reasoning: "coord verdict UpToDate — nothing to pull".to_string(),
            git_op: None,
        },
        "hold" => PullOutcome {
            chosen_option: format!("held_{}", hold_reason.unwrap_or("unknown")),
            reasoning: format!(
                "coord verdict Hold ({}) — not safe to act, surfaced not applied",
                hold_reason.unwrap_or("unknown")
            ),
            git_op: None,
        },
        "default_ref_sync" => {
            // Pure local-default ref fast-forward; never touches the checked-out
            // tree. git refuses a non-ff ref update, so an unpushed local
            // default is safe.
            let out = git_out_net(&[
                "-C",
                repo_str,
                "fetch",
                "origin",
                &format!("{default_branch}:{default_branch}"),
            ]);
            match out {
                Ok(o) if o.status.success() => PullOutcome {
                    chosen_option: "default_ref_sync".to_string(),
                    reasoning: format!("fast-forwarded local {default_branch} ref to origin"),
                    git_op: Some((
                        "fetch".to_string(),
                        Some(format!("ref-sync {default_branch}")),
                    )),
                },
                Ok(o) => {
                    let err = String::from_utf8_lossy(&o.stderr);
                    let excerpt: String = err.trim().chars().take(200).collect();
                    PullOutcome {
                        chosen_option: "ref_sync_failed".to_string(),
                        reasoning: format!(
                            "git fetch origin {default_branch}:{default_branch} failed (likely \
                             local default diverged — not forced): {excerpt}"
                        ),
                        git_op: None,
                    }
                }
                Err(e) => PullOutcome {
                    chosen_option: "ref_sync_failed".to_string(),
                    reasoning: format!("git fetch invocation failed: {e}"),
                    git_op: None,
                },
            }
        }
        "pull" => {
            if !timing_now {
                return PullOutcome {
                    chosen_option: "deferred".to_string(),
                    reasoning: "coord verdict Pull but timing=Defer — re-evaluate next tick"
                        .to_string(),
                    git_op: None,
                };
            }
            // §5 apply-time safety re-check: branch + clean-tree can change
            // between the decision and now. Re-verify we are STILL on the
            // default branch and the tree is STILL clean before pulling.
            let cur_branch = git_out(&["-C", repo_str, "symbolic-ref", "--short", "HEAD"])
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
            let on_default = cur_branch.as_deref() == Some(default_branch.as_str());
            let clean = git_out(&["-C", repo_str, "status", "--porcelain=v1"])
                .ok()
                .map(|o| o.status.success() && o.stdout.is_empty())
                .unwrap_or(false);
            if !on_default || !clean {
                return PullOutcome {
                    chosen_option: "skipped_recheck".to_string(),
                    reasoning: format!(
                        "apply-time re-check failed (on_default={on_default}, clean={clean}) — \
                         tree changed since the verdict; not pulling"
                    ),
                    git_op: None,
                };
            }
            // ff-only pull — the ONLY tree-mutating op the executor performs.
            let out = git_out_net(&[
                "-C",
                repo_str,
                "pull",
                "--ff-only",
                "origin",
                &default_branch,
            ]);
            match out {
                Ok(o) if o.status.success() => {
                    let new_sha = git_out(&["-C", repo_str, "rev-parse", "HEAD"])
                        .ok()
                        .filter(|x| x.status.success())
                        .map(|x| String::from_utf8_lossy(&x.stdout).trim().to_string());
                    let sha_suffix = new_sha
                        .as_ref()
                        .map(|s| format!(" (HEAD={})", &s[..s.len().min(12)]))
                        .unwrap_or_default();
                    PullOutcome {
                        chosen_option: "pulled".to_string(),
                        reasoning: format!(
                            "ff-only pull of origin/{default_branch} succeeded{sha_suffix}"
                        ),
                        git_op: Some((
                            "pull".to_string(),
                            Some(format!("ff-only origin/{default_branch}")),
                        )),
                    }
                }
                Ok(o) => {
                    // ff failed — someone pushed a local commit since the verdict
                    // (now diverged). Record Diverged; NEVER force.
                    let err = String::from_utf8_lossy(&o.stderr);
                    let excerpt: String = err.trim().chars().take(200).collect();
                    PullOutcome {
                        chosen_option: "ff_failed".to_string(),
                        reasoning: format!(
                            "git pull --ff-only failed (default diverged since verdict — not \
                             forced): {excerpt}"
                        ),
                        git_op: None,
                    }
                }
                Err(e) => PullOutcome {
                    chosen_option: "ff_failed".to_string(),
                    reasoning: format!("git pull invocation failed: {e}"),
                    git_op: None,
                },
            }
        }
        "restore_default" => {
            // chkguard Phase 3 — restore a clean primary checkout parked on a
            // merged-PR branch: switch <default> && merge --ff-only
            // origin/<default> && delete the parked branch. Every predicate
            // coord evaluated is re-verified against LIVE git first; any
            // mismatch → no action (the staleness alert keeps paging).
            if !timing_now {
                return PullOutcome {
                    chosen_option: "deferred".to_string(),
                    reasoning:
                        "coord verdict RestoreDefault but timing=Defer — re-evaluate next tick"
                            .to_string(),
                    git_op: None,
                };
            }
            let Some(p) = restore else {
                return PullOutcome {
                    chosen_option: "restore_malformed".to_string(),
                    reasoning: "restore_default verdict missing parked_branch/expected_head_sha"
                        .to_string(),
                    git_op: None,
                };
            };
            apply_restore_default_blocking(repo_path, repo_str, &default_branch, &p)
        }
        other => PullOutcome {
            chosen_option: "unknown_verdict".to_string(),
            reasoning: format!("unrecognized verdict kind `{other}` — no action"),
            git_op: None,
        },
    }
}

/// Execute one verified `restore_default`: apply-time re-verification, then
/// fetch → switch → ff-only merge → delete the parked branch. Each step
/// aborts on failure with a distinct outcome (idempotent — the next publish
/// tick re-evaluates whatever state the tree was left in; every intermediate
/// state is a valid git state strictly no staler than the parked one).
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn apply_restore_default_blocking(
    repo_path: &std::path::Path,
    repo_str: &str,
    default_branch: &str,
    p: &RestoreParams,
) -> PullOutcome {
    let pr = p
        .pr_number
        .map(|n| format!("#{n}"))
        .unwrap_or_else(|| "(unknown)".to_string());

    // Apply-time re-verification — the verdict may be a tick stale.
    // (1) PRIMARY checkout only: a linked worktree's `.git` is a file.
    if !repo_path.join(".git").is_dir() {
        return PullOutcome {
            chosen_option: "restore_skipped_recheck".to_string(),
            reasoning: "not a primary checkout (.git is not a directory) — refusing restore"
                .to_string(),
            git_op: None,
        };
    }
    // (2) Still on the parked branch coord decided about.
    let cur_branch = git_out(&["-C", repo_str, "symbolic-ref", "--short", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if cur_branch.as_deref() != Some(p.parked_branch.as_str()) {
        return PullOutcome {
            chosen_option: "restore_skipped_recheck".to_string(),
            reasoning: format!(
                "tree moved since the verdict (on {:?}, expected parked branch `{}`) — not restoring",
                cur_branch, p.parked_branch
            ),
            git_op: None,
        };
    }
    // (3) Still porcelain-clean (includes untracked).
    let clean = git_out(&["-C", repo_str, "status", "--porcelain=v1"])
        .ok()
        .map(|o| o.status.success() && o.stdout.is_empty())
        .unwrap_or(false);
    if !clean {
        return PullOutcome {
            chosen_option: "restore_skipped_recheck".to_string(),
            reasoning: "tree dirty at apply time — not restoring (never touch WIP)".to_string(),
            git_op: None,
        };
    }
    // (4) Local HEAD still equals the merged PR's head SHA — the zero-work-loss
    //     proof. A new local commit since the verdict fails this and aborts.
    let head = git_out(&["-C", repo_str, "rev-parse", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if head.as_deref() != Some(p.expected_head_sha.as_str()) {
        return PullOutcome {
            chosen_option: "restore_skipped_recheck".to_string(),
            reasoning: format!(
                "HEAD {:?} != merged PR {pr} head {} — local work may exist; not restoring",
                head, p.expected_head_sha
            ),
            git_op: None,
        };
    }

    // Fetch the default ref first so the ff-only merge lands on CURRENT main
    // (the parked tree's origin/<default> may be arbitrarily stale).
    let fetch = git_out_net(&["-C", repo_str, "fetch", "origin", default_branch]);
    if !fetch.as_ref().map(|o| o.status.success()).unwrap_or(false) {
        let err = fetch
            .map(|o| {
                String::from_utf8_lossy(&o.stderr)
                    .trim()
                    .chars()
                    .take(200)
                    .collect()
            })
            .unwrap_or_else(|e| format!("spawn failed: {e}"));
        return PullOutcome {
            chosen_option: "restore_fetch_failed".to_string(),
            reasoning: format!("git fetch origin {default_branch} failed: {err}"),
            git_op: None,
        };
    }
    let switch = git_out(&["-C", repo_str, "switch", default_branch]);
    if !switch.as_ref().map(|o| o.status.success()).unwrap_or(false) {
        let err = switch
            .map(|o| {
                String::from_utf8_lossy(&o.stderr)
                    .trim()
                    .chars()
                    .take(200)
                    .collect()
            })
            .unwrap_or_else(|e| format!("spawn failed: {e}"));
        return PullOutcome {
            chosen_option: "restore_switch_failed".to_string(),
            reasoning: format!("git switch {default_branch} failed: {err}"),
            git_op: None,
        };
    }
    let merge = git_out(&[
        "-C",
        repo_str,
        "merge",
        "--ff-only",
        &format!("origin/{default_branch}"),
    ]);
    if !merge.as_ref().map(|o| o.status.success()).unwrap_or(false) {
        // Switched but couldn't ff (local default diverged). The tree is on
        // the default branch at its old position — strictly less stale than
        // parked; the ordinary repo_pull ladder (Diverged → escalate) takes
        // over next tick. The parked branch is kept for the audit trail.
        let err = merge
            .map(|o| {
                String::from_utf8_lossy(&o.stderr)
                    .trim()
                    .chars()
                    .take(200)
                    .collect()
            })
            .unwrap_or_else(|e| format!("spawn failed: {e}"));
        return PullOutcome {
            chosen_option: "restored_ff_failed".to_string(),
            reasoning: format!(
                "switched to {default_branch} but ff-only merge failed (local default \
                 diverged?): {err} — parked branch `{}` kept",
                p.parked_branch
            ),
            git_op: Some((
                "restore".to_string(),
                Some(format!("switch {default_branch} (ff failed)")),
            )),
        };
    }
    // Delete the parked branch. -D, not -d: a squash-merged branch tip is not
    // an ancestor of the default branch, so -d always refuses it — and the
    // (re-verified) HEAD == merged-PR-head equality above is the actual
    // safety proof (the content is on GitHub as the PR head regardless).
    let del = git_out(&["-C", repo_str, "branch", "-D", &p.parked_branch]);
    let del_note = if del.as_ref().map(|o| o.status.success()).unwrap_or(false) {
        format!("deleted parked branch `{}`", p.parked_branch)
    } else {
        format!(
            "branch -D `{}` failed (left in place): {}",
            p.parked_branch,
            del.map(|o| String::from_utf8_lossy(&o.stderr)
                .trim()
                .chars()
                .take(120)
                .collect())
                .unwrap_or_else(|e| format!("spawn failed: {e}"))
        )
    };
    let new_head = git_out(&["-C", repo_str, "rev-parse", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    PullOutcome {
        chosen_option: "restored".to_string(),
        reasoning: format!(
            "restored from merged PR {pr} branch `{}` to {default_branch} \
             (HEAD={}); {del_note}",
            p.parked_branch,
            &new_head[..new_head.len().min(12)],
        ),
        git_op: Some((
            "restore".to_string(),
            Some(format!(
                "parked merged branch `{}` -> {default_branch}",
                p.parked_branch
            )),
        )),
    }
}

/// Request coord's `repo_pull` verdict for one behind repo and apply the safe
/// action. Best-effort: any error logs `warn!`/`debug!` and returns — the next
/// publish tick retries. `payload` is the just-published tree state.
async fn request_and_apply_pull(
    client: &reqwest::Client,
    base: &str,
    device_id: uuid::Uuid,
    repo_path: std::path::PathBuf,
    payload: &TreeStatePayload,
) {
    // 1. Request the decision (device-scoped; the executor's fresh git state
    //    rides in `context` so the verdict can fall back to it if coord's
    //    row lags). Phase 8b item 7: `tenant_id` goes EXPLICIT (device
    //    DEFAULT binding, mirrored from the tree upsert) — coord's D2
    //    resolver prefers it once Phase 5 deploys and stamps it into the
    //    policy_rule_resolutions row that `pull-decision/record` later
    //    resolves through; today's coord ignores the extra field.
    let context = serde_json::json!({
        "repo": payload.repo,
        "branch": payload.branch,
        "behind": payload.behind_count,
        "dirty": payload.dirty,
        "untracked": payload.untracked_count,
        "detached": payload.head_detached,
        "local_ahead": payload.local_ahead,
    });
    let mut body = serde_json::json!({
        "device_id": device_id,
        "repo": payload.repo,
        "surface": "infra",
        "context": context,
    });
    // ONE scope drives BOTH halves, so the body and the bearer cannot disagree.
    //
    // Caught by `a_body_that_declares_a_tenant_never_asserts_device_scope`
    // (Phase 7(b)) on its first run: this statement used to declare
    // `tenant_id` on the wire while asserting `TenantScope::Device`, i.e. "this
    // row has no tenant dimension" and "here is its tenant" in the same breath.
    // The old annotation excused it as "coord resolves per-publisher and reads
    // no bearer" — true today, and exactly the reasoning D1 rejects: a fix to
    // one half is a fix to one class, and coord's data-plane routes are stated
    // to be moving to `require`. When that lands, a `Device` bearer beside a
    // tenant-declaring body becomes a live mismatch rather than a quiet one.
    //
    // `for_bound_device_default`, not a fallback: a publisher that declares no
    // tenant genuinely has no tenant dimension, so `Device` is the truth in
    // that arm rather than a guess. A declared tenant becomes `Owned` only when
    // this device can present its credential; otherwise the body would claim a
    // tenant the bearer cannot back, so it is `Unresolved` and declares nothing.
    let scope = crate::auth::TenantScope::for_bound_device_default(
        payload.tenant_id,
        &crate::auth::device_holds_usable_binding,
    );
    if let Some(t) = scope.declared_tenant() {
        body["tenant_id"] = serde_json::json!(t);
    }
    let url = format!("{base}/coord/trees/pull-decision");
    let resp = match crate::auth::attach_device_auth_for(client.post(&url).json(&body), scope)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            let status = r.status();
            let txt = r.text().await.unwrap_or_default();
            let excerpt: String = txt.chars().take(200).collect();
            warn!(
                "fleet::pull_executor: decision HTTP {status} for {}: {excerpt}",
                payload.repo
            );
            return;
        }
        Err(e) => {
            warn!(
                "fleet::pull_executor: decision request for {} failed: {e}",
                payload.repo
            );
            return;
        }
    };
    let json: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "fleet::pull_executor: decision body parse for {} failed: {e}",
                payload.repo
            );
            return;
        }
    };

    let resolution_id = json
        .get("resolution_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let kind = json.get("kind").and_then(|v| v.as_str()).unwrap_or("");

    if kind == "escalate" {
        let reason = json
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("(no reason)");
        info!(
            "fleet::pull_executor: {} escalated to operator (not auto-pulled): {reason}",
            payload.repo
        );
        return;
    }
    if kind != "decision" {
        debug!(
            "fleet::pull_executor: {} resolution kind `{kind}` — no action",
            payload.repo
        );
        return;
    }

    // 2. Parse the verdict payload the Decision carries in action.log_message.
    let log_message = json
        .get("action")
        .and_then(|a| a.get("log_message"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let verdict_payload: serde_json::Value = match serde_json::from_str(log_message) {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "fleet::pull_executor: {} verdict payload parse failed: {e}",
                payload.repo
            );
            return;
        }
    };
    let autonomy = verdict_payload
        .get("autonomy")
        .and_then(|v| v.as_str())
        .unwrap_or("auto_decide");
    let verdict = verdict_payload
        .get("verdict")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let verdict_kind = verdict
        .get("verdict")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let timing_now = verdict
        .get("timing")
        .and_then(|t| t.get("when"))
        .and_then(|v| v.as_str())
        .map(|w| w == "now")
        .unwrap_or(true); // non-Pull verdicts carry no timing → treat as "now"
    let hold_reason = verdict
        .get("reason")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    // chkguard Phase 3: the restore_default verdict's payload. Both fields
    // required — a partial payload parses to None and the apply arm reports
    // restore_malformed instead of guessing.
    let restore_params = if verdict_kind == "restore_default" {
        match (
            verdict.get("parked_branch").and_then(|v| v.as_str()),
            verdict.get("expected_head_sha").and_then(|v| v.as_str()),
        ) {
            (Some(b), Some(sha)) if !b.is_empty() && !sha.is_empty() => Some(RestoreParams {
                parked_branch: b.to_string(),
                expected_head_sha: sha.to_string(),
                pr_number: verdict.get("pr_number").and_then(|v| v.as_i64()),
            }),
            _ => None,
        }
    } else {
        None
    };

    // 3. Honor the autonomy dial: guidance_only surfaces the recommendation
    //    without mutating the tree.
    if autonomy != "auto_decide" {
        info!(
            "fleet::pull_executor: {} recommendation `{verdict_kind}` (autonomy={autonomy}) — \
             surfacing, not applying",
            payload.repo
        );
        record_pull_outcome(
            client,
            base,
            device_id,
            resolution_id,
            "surfaced",
            &format!("guidance_only: recommended {verdict_kind}, not applied"),
        )
        .await;
        return;
    }

    // 4. Apply the safe verdict (blocking git on a worker thread).
    let rp = repo_path.clone();
    let vk = verdict_kind.clone();
    let hr = hold_reason.clone();
    let outcome = match spawn_blocking_tracked(move || {
        apply_pull_verdict_blocking(&rp, &vk, timing_now, hr.as_deref(), restore_params)
    })
    .await
    {
        Ok(o) => o,
        Err(e) => {
            warn!(
                "fleet::pull_executor: {} apply task panicked: {e}",
                payload.repo
            );
            return;
        }
    };

    if outcome.chosen_option == "pulled"
        || outcome.chosen_option == "default_ref_sync"
        || outcome.chosen_option == "restored"
    {
        info!(
            "fleet::pull_executor: {} -> {} ({})",
            payload.repo, outcome.chosen_option, outcome.reasoning
        );
    } else {
        debug!(
            "fleet::pull_executor: {} -> {} ({})",
            payload.repo, outcome.chosen_option, outcome.reasoning
        );
    }

    // 5. Close the flywheel + (best-effort) append the actual op to the fleet feed.
    record_pull_outcome(
        client,
        base,
        device_id,
        resolution_id,
        &outcome.chosen_option,
        &outcome.reasoning,
    )
    .await;
    if let Some((op_kind, message)) = outcome.git_op {
        record_git_op_fleet_feed(&payload.repo, &payload.branch, &op_kind, message).await;
    }
}

/// POST /coord/trees/pull-decision/record — close the Mode-C flywheel.
async fn record_pull_outcome(
    client: &reqwest::Client,
    base: &str,
    device_id: uuid::Uuid,
    resolution_id: Option<String>,
    chosen_option: &str,
    reasoning: &str,
) {
    let Some(resolution_id) = resolution_id else {
        debug!("fleet::pull_executor: no resolution_id to record against");
        return;
    };
    let body = serde_json::json!({
        "device_id": device_id,
        "resolution_id": resolution_id,
        "chosen_option": chosen_option,
        "reasoning": reasoning,
    });
    let url = format!("{base}/coord/trees/pull-decision/record");
    // coord-tenant-scope(device): body is {device_id, resolution_id, chosen_option, reasoning} -- this route has no tenant field; coord reads the tenant back off the resolution_id row.
    if let Err(e) = crate::auth::attach_device_auth(client.post(&url).json(&body))
        .send()
        .await
    {
        debug!("fleet::pull_executor: record outcome failed: {e}");
    }
}

/// Append the actual git op to the fleet feed (`git_ops.record`) — observability
/// distinct from the decision audit. Best-effort; resolves tenant locally.
async fn record_git_op_fleet_feed(
    repo: &str,
    branch: &str,
    op_kind: &str,
    message: Option<String>,
) {
    let Some(tenant_id) = resolve_tenant_id() else {
        debug!("fleet::pull_executor: no tenant_id — skipping git_ops fleet-feed record");
        return;
    };
    let Some(base) = connected_coord_base() else {
        return;
    };
    let client = match qontinui_runner_lib::observable_bridge::git_ops_client::build_client() {
        Ok(c) => c,
        Err(_) => return,
    };
    let req = qontinui_types::git_ops::RecordGitOpRequest {
        repo: repo.to_string(),
        branch: Some(branch.to_string()),
        op_kind: op_kind.to_string(),
        sha: None,
        message,
        metadata: Some(serde_json::json!({"source": "repo_pull_executor"})),
    };
    if let Err(e) = qontinui_runner_lib::observable_bridge::git_ops_client::record(
        &client, &base, "", tenant_id, &req,
    )
    .await
    {
        debug!("fleet::pull_executor: git_ops fleet-feed record failed: {e}");
    }
}

/// One publish pass: discover qontinui-* dirs under `QONTINUI_ROOT`,
/// capture each one's tree state, POST one row per repo to
/// `<base>/coord/trees/upsert`.
///
/// Best-effort: per-repo errors `warn!` and continue; the function only
/// returns `Err` for terminal conditions (no machine identity, no coord
/// URL, no root dir). Caller (`spawn_tree_publisher`) treats `Err` the
/// same as it treats heartbeat errors — log + retry next tick.
///
/// Guarded HERE as well as in [`spawn_tree_publisher`], because this is `pub`
/// and the spawn is only today's single caller. The census is the worked
/// example of why that distinction matters: its guard sat on the spawn alone
/// and `?refresh=1` reached the walk by another route. A guard on the write
/// itself cannot be routed around by the next caller that appears.
pub async fn publish_tree_state() -> Result<(), String> {
    // Fleet-skill bundle parity backstop — see the block above `qontinui_root()`.
    //
    // Placed ahead of EVERY early return in this function, including the
    // ownership gate immediately below, because the check needs no credential,
    // no coord and no device identity: gating it behind any of them would make
    // a backstop's reach depend on configuration it does not use.
    //
    // What that does NOT buy today, stated so nobody reads more into it:
    // `publish_tree_state` has exactly one caller — `spawn_tree_publisher`'s
    // supervised loop — and that spawn is itself gated on
    // `machine_state_publish_allowed`. So this pass runs only on the instance
    // that owns shared root state, and hoisting past the gate below is
    // future-proofing for a direct caller rather than a reach it has now.
    // Widening the backstop to every instance needs its own spawn.
    //
    // Throttled and detached — it never delays this cycle.
    spawn_skill_parity_pass_if_due();

    if !machine_state_publish_allowed(crate::instance::owns_shared_root_state()) {
        return Ok(());
    }
    // Phase 3 unified-devices rename: the on-disk file is still
    // `~/.qontinui/machine.json` (legacy filename, kept for tooling
    // back-compat) but the in-memory `DeviceFile` struct now exposes
    // `device_id` (serde-aliased from `machine_id` per :131-133). Fix-
    // forwards a Phase 1 fix-forward needed on origin/main per the
    // `feedback_check_main_red_before_blaming_pr` discovery (PR #188 +
    // PR #49 landed slightly out of phase; this 1-line rename unblocks
    // runner CI).
    let device = match load_device_file() {
        Some(d) => d,
        None => {
            info!(
                "fleet::tree_publisher: ~/.qontinui/machine.json missing — \
                 run `qontinui_profile device init` to enable tree-state \
                 publishing. Skipping."
            );
            return Ok(());
        }
    };

    let device_id = match uuid::Uuid::parse_str(&device.device_id) {
        Ok(id) => id,
        Err(e) => {
            warn!(
                "fleet::tree_publisher: machine.json device_id is not a valid UUID ({e}). Skipping."
            );
            return Ok(());
        }
    };

    // Phase 8b item 7 — resolve the explicit publisher tenant (device
    // DEFAULT binding) once per pass. `None` (unpaired) omits the field and
    // coord resolves device-side, exactly the pre-8b behavior.
    let publisher_tenant = resolve_tenant_id();

    let base = match connected_coord_base() {
        Some(b) => b,
        None => {
            info!(
                "fleet::tree_publisher: ~/.qontinui/profiles.json missing or active \
                 profile has no coord_url — no coord to publish to. Skipping."
            );
            return Ok(());
        }
    };

    let root = match crate::workspace_paths::runner_workspace_root().require() {
        Ok(p) => p,
        Err(unresolved) => {
            info!(
                "fleet::tree_publisher: {unresolved} With no workspace root there are no \
                 repos to publish. Skipping."
            );
            return Ok(());
        }
    };

    // The checkouts this walk skips (no `qontinui-` prefix) still get the
    // shared-branch stale exclude-block sweep each cycle; the walk below
    // sweeps the `qontinui-*` ones itself.
    crate::agent_worktree::shared_branch_restore::sweep_unpublished_checkouts(&root, base.clone())
        .await;

    // Walk top-level entries; only `qontinui-*` dirs with a `.git/`
    // count. Skip `.wt/` sibling worktree dirs explicitly — those are
    // agent worktrees, not the primary tree we're publishing.
    let entries = match std::fs::read_dir(&root) {
        Ok(e) => e,
        Err(e) => return Err(format!("read_dir {root}: {e}", root = root.display())),
    };

    // OS resolver — see the register heartbeat above and outbound_net::os_dns.
    let client = qontinui_runner_lib::outbound_net::os_dns::client_builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| format!("reqwest builder: {e}"))?;
    let url = format!("{base}/coord/trees/upsert");

    // fleet-fresh P2 producer: canonicalized repo_root -> app_id from the
    // project.apps registry, loaded once per publish cycle, so each tree
    // payload carries the app it belongs to (coord COALESCE-preserves, so
    // a cycle where this lookup fails cannot null an earlier stamp).
    // Best-effort: no DB / no registry -> empty map -> app_id stays None.
    let app_by_root: std::collections::HashMap<PathBuf, String> = match PgDb::try_global() {
        Some(pg) => {
            match pg.list_apps().await {
                Ok(apps) => apps
                    .into_iter()
                    .filter_map(|a| {
                        std::path::Path::new(&a.repo_root)
                            .canonicalize()
                            .ok()
                            .map(|p| (p, a.app_id))
                    })
                    .collect(),
                Err(e) => {
                    debug!("fleet::tree_publisher: list_apps failed ({e}); app_id unstamped this cycle");
                    Default::default()
                }
            }
        }
        None => Default::default(),
    };

    let mut total = 0usize;
    let mut posted = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        if !name.starts_with("qontinui-") {
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        // Only a checkout ROOT is a tree. A `qontinui-*` directory with no
        // `.git` of its own (e.g. `qontinui-worktrees/`, a folder of agent
        // worktrees) must be skipped BEFORE the fetch and the restore sweep
        // below: git resolves it upward to whatever repository encloses the
        // workspace, so the fetch wrote that repository's FETCH_HEAD every
        // cycle and logged a WARN (measured on merytshost 2026-11-25, ~270
        // times in one day; plan 2026-10-28-one-session-lifecycle-authority
        // Phase 2, finding 369745f0). capture_tree already refused such a
        // directory, but only after both had run.
        if !is_checkout_root(&path) {
            continue;
        }

        // Remove a dead runner's `qontinui-git-credential` helper from the
        // checkout's SHARED config BEFORE the fetch below: while it is there,
        // every fetch in every worktree of the repo prints
        // `qontinui-git-credential: not found`. Steady path for a primary
        // checkout (`.git` a directory) is one file read; a linked-worktree
        // root costs one `git rev-parse` child.
        let repair_path = path.clone();
        let _ = spawn_blocking_tracked(move || repair_dead_credential_helpers(&repair_path)).await;

        // capture_tree shells out to ~7 synchronous git subprocesses per
        // repo — multi-second on big or index-locked worktrees, and this
        // machine has dozens of them. Run it on the blocking pool so the
        // fleet-publishers runtime's async worker isn't pinned for the
        // whole walk (PR #391 isolated the heartbeat from this starvation;
        // this removes the starvation at its source). A panic inside the
        // closure surfaces as a JoinError → treated as a skip, same as
        // capture_tree returning None.
        // Always-on safe remote-ref refresh: refresh `origin/*` (no refspec,
        // working tree untouched) before capturing so behind-counts are honest
        // on machines with no manual `git fetch` cadence. Interval-gated by
        // COORD_TREE_FETCH_INTERVAL_SECS; best-effort (failures warn, never
        // fail the cycle). Runs on the blocking pool like capture_tree below.
        if fetch_due(&path, std::time::Instant::now()) {
            let fetch_path = path.clone();
            let _ = spawn_blocking_tracked(move || fetch_remote_refs_blocking(&fetch_path)).await;
        }

        // Reap a shared-branch allocation's `.git/info/exclude` block that a
        // runner exit, crash or restart left behind (only a provably dead
        // allocation's; any unknown keeps it). Cheap when there is none.
        crate::agent_worktree::shared_branch_restore::sweep_checkout(
            path.clone(),
            Some(base.clone()),
        )
        .await;

        let capture_path = path.clone();
        let mut payload = match spawn_blocking_tracked(move || {
            // Heal machine-local artifacts into `.git/info/exclude` BEFORE
            // capturing, so this cycle's dirty/verdict already reflects it —
            // otherwise the stray `.mcp.json` would pin the tree to a
            // `wip_on_default` Hold and the pull below would never fire.
            ensure_repo_info_exclude(&capture_path);
            capture_tree(&capture_path)
        })
        .await
        .ok()
        .flatten()
        {
            Some(p) => p,
            None => {
                debug!(
                    "fleet::tree_publisher: {} skipped (not a git repo or capture failed)",
                    name
                );
                continue;
            }
        };
        total += 1;
        payload.device_id = device_id;
        // Phase 8b item 7 — explicit tenant on the upsert wire (device
        // DEFAULT binding; canonical trees are device-scoped). Identity-side
        // like `device_id`, so stamped here rather than in capture_tree.
        payload.tenant_id = publisher_tenant;
        // Stamp the registered app for this tree (fleet-fresh P2 producer);
        // non-registered repos stay None on the wire.
        payload.app_id = path
            .canonicalize()
            .ok()
            .and_then(|p| app_by_root.get(&p).cloned());

        // Per-repo, so this resolves the device-JWT once per repo per cycle
        // (`attach_device_auth` deliberately does not cache — the JWT has a
        // ~4h TTL and is refreshed in place). That is a local encrypted-file
        // read sitting next to `capture_tree`'s git SUBPROCESS for the same
        // repo, which dominates it by orders of magnitude; the coverage-log
        // rate floor in `auth::coverage_log_due` handles the one effect that
        // did scale badly here (a summary line every 25 calls).
        // coord-tenant-scope(device): canonical trees are device-scoped; payload.tenant_id was already set to publisher_tenant at :3155 and coord reads no bearer on /coord/trees/upsert.
        let upsert_ok = match crate::auth::attach_device_auth(client.post(&url).json(&payload))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                posted += 1;
                true
            }
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                let excerpt: String = body.chars().take(200).collect();
                warn!(
                    "fleet::tree_publisher: coord returned {status} for {repo}: {excerpt}",
                    repo = payload.repo
                );
                false
            }
            Err(e) => {
                warn!(
                    "fleet::tree_publisher: POST {url} for {repo} failed: {}",
                    error_chain(&e),
                    repo = payload.repo
                );
                false
            }
        };

        // repo_pull executor (plan §5): once the fresh tree state has landed in
        // coord, for a repo that is behind origin, request the pull verdict and
        // apply the safe action. ON by default (opt out via
        // COORD_PULL_EXECUTOR_ENABLED=0) — the apply mutates the working tree.
        //
        // chkguard Phase 3: ALSO request a verdict for a clean PRIMARY checkout
        // parked on a non-default named branch — the restore-candidate shape.
        // Such a tree reads behind_count 0 against its own (merged) branch's
        // static remote ref, so the behind>0 trigger alone never consults
        // coord about it. Primary-only (`.git` is a DIRECTORY): a linked
        // worktree shares the branch namespace with the primary, so a restore
        // switch there could collide with the primary's checked-out branch.
        let restore_candidate = !payload.dirty
            && !payload.head_detached.unwrap_or(false)
            && payload.branch != "main"
            && payload.branch != "master"
            && path.join(".git").is_dir();
        // behind_default_count covers the feature-branch-behind-origin/main
        // case: a checkout parked on a (possibly merged) named branch reads
        // behind_count 0 against its own static remote ref yet may be far
        // behind origin/<default>. coord answers that with a safe DefaultRefSync
        // (`git fetch origin <default>:<default>`, working tree untouched).
        if upsert_ok
            && pull_executor_enabled()
            && (payload.behind_count.unwrap_or(0) > 0
                || payload.behind_default_count.unwrap_or(0) > 0
                || restore_candidate)
        {
            request_and_apply_pull(&client, &base, device_id, path.clone(), &payload).await;
        }
    }

    if total > 0 {
        debug!("fleet::tree_publisher: published {posted}/{total} repos device_id={device_id}");
    }
    Ok(())
}

/// Spawn the periodic tree-state publisher on the ambient tokio runtime.
///
/// Interval read from `COORD_TREE_PUBLISH_INTERVAL_SECS` (default 60s,
/// floored at 5s). `MissedTickBehavior::Skip` mirrors `spawn_heartbeat`
/// above. Failures `warn!` and retry on the next tick; the loop never
/// panics.
pub fn spawn_tree_publisher() {
    // `coord.primary_trees` rows are keyed by this device and describe the repos
    // on the BOX, so they are machine-scoped by the same definition the budget is.
    if !machine_state_publish_allowed(crate::instance::owns_shared_root_state()) {
        return;
    }
    let secs: u64 = std::env::var("COORD_TREE_PUBLISH_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60)
        .max(5);

    info!(
        "fleet::tree_publisher: starting periodic tree-state publisher, interval={}s",
        secs
    );

    // Supervised (plan 2026-09-03-…-supervisor Phase 4); the instance gate
    // above runs once before the spawn, so a rebuild never double-runs.
    crate::worker_supervisor::spawn_supervised_with_heartbeat(
        "fleet.tree_publisher",
        move |hb| async move {
            // Startup: reap shared-branch allocation blocks a previous runner
            // left in the canonical checkouts' `.git/info/exclude`, whether or
            // not this box can publish (no coord base still reaps a block
            // whose branch is gone). Re-run on a supervised restart, which is
            // harmless: the sweep is idempotent and keeps anything live.
            crate::agent_worktree::shared_branch_restore::sweep_workspace(connected_coord_base())
                .await;
            let mut tick = tokio::time::interval(Duration::from_secs(secs));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Rebuilt with the loop on a supervised restart, so a restart
            // starts with no streak — a fresh loop has no episode to back off
            // from.
            let mut shed = crate::resource_guard::BackgroundShed::new(
                "tree_publisher",
                crate::resource_guard::ShedPolicy::ThrottleAndBackoff,
            );
            loop {
                tick.tick().await;
                // The heartbeat ticks whether or not the cycle is shed: a
                // deliberately idle loop is a live loop, and the supervisor must
                // not rebuild it for yielding.
                hb.tick();
                shed_gated_cycle(
                    &mut shed,
                    &crate::resource_guard::background_work_verdict(),
                    "fleet::tree_publisher",
                    publish_tree_state,
                )
                .await;
            }
        },
    );
}

/// One periodic tick of a fleet background loop, gated at its HEAD on the
/// background-work verdict.
///
/// Plan `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`,
/// Phase 3. Two loops go through here: the tree publisher (~9 `git` per repo
/// plus its `fetch_due` `git fetch`, every 60 s, across every `qontinui-*`
/// checkout) and the auto-fresh engine (`check_if_behind` /
/// `pull_and_update_app`, every 300 s). Both are periodic and idempotent — the
/// next cycle recomputes every row from scratch — so a shed cycle costs one
/// cycle of staleness and nothing else. What each does at Throttle vs Skip is
/// the [`crate::resource_guard::ShedPolicy`] its loop constructed `shed` with.
///
/// The gate sits on the LOOP, not in `publish_tree_state` or `git_trunk`:
/// those are reachable from on-demand paths an operator is waiting on, and a
/// memory-pressure verdict must never turn into a silently missing answer there.
///
/// `verdict` and `cycle` are injected so a test can prove a shed tick runs
/// nothing at all.
async fn shed_gated_cycle<F, Fut>(
    shed: &mut crate::resource_guard::BackgroundShed,
    verdict: &crate::resource_guard::BackgroundWork,
    loop_name: &str,
    cycle: F,
) where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    if !shed.admit(verdict) {
        return;
    }
    if let Err(e) = cycle().await {
        warn!("{loop_name}: {e}");
    }
}

/// P3 — Fleet-Wide Auto-Fresh Engine (fleet-fresh test-target routing)
///
/// Polls coord for designated test-targets and auto-refreshes app repositories
/// to keep their deployed/built versions at upstream HEAD. Runs on a background
/// loop similar to `spawn_tree_publisher`.
pub fn spawn_auto_fresh_engine() {
    let secs: u64 = std::env::var("AUTO_FRESH_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300)
        .max(60);

    info!(
        "fleet::auto_fresh_engine: starting periodic auto-fresh loop, interval={}s",
        secs
    );

    // Supervised (plan 2026-09-03-…-supervisor Phase 4): each cycle is
    // self-contained, so a rebuilt loop simply resumes the cadence.
    crate::worker_supervisor::spawn_supervised_with_heartbeat(
        "fleet.auto_fresh_engine",
        move |hb| async move {
            let mut tick = tokio::time::interval(Duration::from_secs(secs));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Phase 3 of plan 2026-09-23-…-ungated: `check_if_behind` reaches
            // the uncached `git_trunk` every cycle, so this loop is one of the
            // four that turned a commit exhaustion into a stream of
            // `git_trunk: git` failures. Skipped at WARN and CRITICAL with no
            // backoff — a handful of `git` calls every five minutes is not a
            // burst worth delaying recovery for.
            let mut shed = crate::resource_guard::BackgroundShed::new(
                "auto_fresh_engine",
                crate::resource_guard::ShedPolicy::SkipTick,
            );
            loop {
                tick.tick().await;
                hb.tick();
                shed_gated_cycle(
                    &mut shed,
                    &crate::resource_guard::background_work_verdict(),
                    "fleet::auto_fresh_engine",
                    run_auto_fresh_cycle,
                )
                .await;
            }
        },
    );
}

/// Single cycle of the auto-fresh engine: poll coord for test-targets,
/// check freshness, pull+build+restart as needed.
async fn run_auto_fresh_cycle() -> Result<(), String> {
    let device = match load_device_file() {
        Some(d) => d,
        None => {
            return Ok(()); // Device not initialized, skip silently
        }
    };

    let device_id = uuid::Uuid::parse_str(&device.device_id)
        .map_err(|e| format!("invalid device_id UUID: {e}"))?;

    let coord_base =
        connected_coord_base().ok_or_else(|| "no coord endpoint available".to_string())?;

    // Poll coord for test-targets designated for this device + auto_fresh enabled
    let url = format!(
        "{}/coord/trees/test-targets/by-device/{}",
        coord_base, device_id
    );

    let client = reqwest::Client::new();
    // coord-tenant-scope(device): device_id (:3310) is the only identity; read-only, and coord serves the union of this device's own bindings unless a tenant_id query param narrows it.
    let response = crate::auth::attach_device_auth(client.get(&url))
        .send()
        .await
        .map_err(|e| format!("GET {}: {e}", url))?;

    if !response.status().is_success() {
        return Err(format!("GET {} returned {}", url, response.status()));
    }

    #[derive(serde::Deserialize)]
    struct TestTarget {
        app_id: String,
        auto_fresh: bool,
    }

    #[derive(serde::Deserialize)]
    struct TestTargetsResponse {
        test_targets: Vec<TestTarget>,
    }

    let data: TestTargetsResponse = response
        .json()
        .await
        .map_err(|e| format!("parsing test-targets response: {e}"))?;

    // For each auto_fresh app, check if refresh is needed
    for target in data.test_targets {
        if !target.auto_fresh {
            continue;
        }

        // Spawn async task to process this app (non-blocking iteration)
        let app_id = target.app_id.clone();
        tokio::spawn(async move {
            if let Err(e) = process_auto_fresh_app(&app_id, device_id).await {
                warn!(
                    "fleet::auto_fresh_engine: failed to process app_id={}: {}",
                    app_id, e
                );
            }
        });
    }

    Ok(())
}

/// Check if THIS runner instance has active task-runs (idle-aware guard).
///
/// Asks our own HTTP API (`get_mcp_api_port()`, NOT a hardcoded 9876 — temp
/// runners bind 9877+) whether `/task-runs/running` has entries. Best-effort
/// with a 2s ceiling; any failure reads as idle so a wedged API can't
/// permanently starve auto-fresh.
async fn runner_has_active_tasks() -> bool {
    let port = crate::mcp::types::get_mcp_api_port();
    let probe = async move {
        let resp = reqwest::Client::new()
            .get(format!(
                "{}/task-runs/running",
                crate::mcp::types::runner_loopback_base(port)
            ))
            .send()
            .await
            .ok()?;
        let body: serde_json::Value = resp.json().await.ok()?;
        // The handler returns the scope envelope `{ scope, task_runs }`
        // (`mcp::task_runs::list_running_task_runs`). `data` is still tolerated
        // for the generic `ApiResponse` wrapper some sibling routes use.
        body.get("task_runs")
            .and_then(|d| d.as_array())
            .or_else(|| body.get("data").and_then(|d| d.as_array()))
            .map(|a| !a.is_empty())
    };
    match tokio::time::timeout(Duration::from_secs(2), probe).await {
        Ok(Some(has_tasks)) => has_tasks,
        _ => false, // timeout, HTTP error, or unexpected shape: assume idle
    }
}

/// Get current HEAD SHA via git rev-parse (blocking operation). Full
/// 40-char SHA — "fresh" means deployed_sha EQUALS upstream HEAD, so the
/// stored value must be comparable against a full rev, never a prefix.
fn get_current_head_sha(repo_path: &std::path::Path) -> Option<String> {
    let output = git_out(&["-C", repo_path.to_str().unwrap_or("."), "rev-parse", "HEAD"]).ok()?;

    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

/// In-flight auto-fresh apps — at most one refresh per app at a time. A
/// build can outlast the tick interval, and each tick DETACHES its per-app
/// task, so without this set a slow build races a second `git pull` +
/// build + start against the same repo_root. Same process-global pattern
/// as the fetch-interval map above.
fn auto_fresh_in_flight() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static IN_FLIGHT: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    IN_FLIGHT.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// RAII release for [`auto_fresh_in_flight`] — the removal must survive
/// every exit path (early return, `?`, panic inside the blocking pool),
/// or one wedged refresh permanently mutes auto-fresh for that app.
struct InFlightGuard(String);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = auto_fresh_in_flight().lock() {
            set.remove(&self.0);
        }
    }
}

/// Process a single auto_fresh app: fetch + behind-check, pull, build if
/// configured, restart via start_command; record the outcome to
/// `project.app_deploy_state`. Git/build work runs on the blocking pool —
/// a multi-minute `build_command` must never pin a tokio worker.
async fn process_auto_fresh_app(app_id: &str, device_id: uuid::Uuid) -> Result<(), String> {
    // In-flight guard: skip this tick if a previous refresh of this app is
    // still running (slow build). Insert-or-skip is atomic under the lock.
    {
        let mut in_flight = auto_fresh_in_flight()
            .lock()
            .map_err(|e| format!("in-flight lock poisoned: {e}"))?;
        if !in_flight.insert(app_id.to_string()) {
            debug!(
                "fleet::auto_fresh_engine::process_app: app_id={} skipping \
                 (previous refresh still in flight)",
                app_id
            );
            return Ok(());
        }
    }
    let _in_flight = InFlightGuard(app_id.to_string());

    let pg = match PgDb::try_global() {
        Some(db) => db,
        None => {
            debug!(
                "fleet::auto_fresh_engine::process_app: app_id={}: no runner DB available",
                app_id
            );
            return Ok(());
        }
    };

    // App config from the registry (update_strategy, build/start commands).
    let app = match pg.get_app(app_id).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            warn!(
                "fleet::auto_fresh_engine::process_app: app_id={} not found in project.apps",
                app_id
            );
            return Ok(());
        }
        Err(e) => {
            return Err(format!("get_app({}): {}", app_id, e));
        }
    };

    let repo_path = std::path::PathBuf::from(&app.repo_root);
    if !repo_path.exists() {
        warn!(
            "fleet::auto_fresh_engine::process_app: app_id={} repo_root does not exist: {}",
            app_id, app.repo_root
        );
        return Ok(());
    }

    // Idle-aware guard — never disturb a repo while THIS runner instance
    // has task-runs executing against it.
    if runner_has_active_tasks().await {
        debug!(
            "fleet::auto_fresh_engine::process_app: app_id={} skipping (active task-runs)",
            app_id
        );
        return Ok(());
    }

    // Phase 1 (blocking pool): fetch remote refs if due, then behind-check.
    // The explicit fetch matters for NON-qontinui repo_roots: the tree
    // publisher's periodic fetch walks only qontinui-root dirs, so an
    // arbitrary registered app's `origin/*` refs would otherwise go stale
    // and the app would never read as behind.
    let is_behind = {
        let repo = repo_path.clone();
        spawn_blocking_tracked(move || {
            if fetch_due(&repo, std::time::Instant::now()) {
                fetch_remote_refs_blocking(&repo);
            }
            check_if_behind(&repo)
        })
        .await
        .map_err(|e| format!("behind-check task panicked: {e}"))?
    };
    let is_behind = match is_behind {
        Ok(b) => b,
        Err(e) => {
            warn!(
                "fleet::auto_fresh_engine::process_app: app_id={} \
                 failed to check upstream: {}",
                app_id, e
            );
            return Ok(());
        }
    };
    if !is_behind {
        debug!(
            "fleet::auto_fresh_engine::process_app: app_id={} is up to date",
            app_id
        );
        return Ok(());
    }

    info!(
        "fleet::auto_fresh_engine::process_app: app_id={} is behind upstream, \
         update_strategy={}",
        app_id, app.update_strategy
    );

    // Visible 'building' marker while the pull(+build) runs. A crash
    // mid-refresh leaves 'building' with a stale updated_at — which reads
    // honestly as "wedged" on the dashboard rather than falsely fresh.
    pg.update_app_deploy_state_best_effort(device_id, app_id, None, "building", None)
        .await;

    // Phase 2 (blocking pool): pull, capture HEAD, then build + start for
    // the pull_build strategy. Outcome: (succeeded, message, sha_after_pull).
    let outcome = {
        let repo = repo_path.clone();
        let app_cl = app.clone();
        let app_id_cl = app_id.to_string();
        spawn_blocking_tracked(move || -> (bool, String, Option<String>) {
            let (pulled, msg) = match pull_and_update_app(&repo) {
                Ok(r) => r,
                Err(e) => return (false, e, None),
            };
            if !pulled {
                return (false, msg, None);
            }
            let sha = get_current_head_sha(&repo);
            if app_cl.update_strategy == "pull_build" {
                if let Err(e) = execute_build_and_restart(&app_cl, &app_id_cl) {
                    return (false, e, sha);
                }
            }
            (true, msg, sha)
        })
        .await
        .map_err(|e| format!("refresh task panicked: {e}"))?
    };

    match outcome {
        (true, _, deployed_sha) => {
            pg.update_app_deploy_state_best_effort(
                device_id,
                app_id,
                deployed_sha.as_deref(),
                "fresh",
                None,
            )
            .await;
            info!(
                "fleet::auto_fresh_engine::process_app: app_id={} refresh complete \
                 (strategy={}, deployed_sha={})",
                app_id,
                app.update_strategy,
                deployed_sha.as_deref().unwrap_or("unknown")
            );
        }
        (false, message, _) => {
            warn!(
                "fleet::auto_fresh_engine::process_app: app_id={} refresh failed: {}",
                app_id, message
            );
            pg.update_app_deploy_state_best_effort(
                device_id,
                app_id,
                None,
                "failed",
                Some(&message),
            )
            .await;
        }
    }

    Ok(())
}

/// Check if a git repository is behind upstream (origin/<default>).
fn check_if_behind(repo_path: &std::path::Path) -> Result<bool, String> {
    // First resolve the default branch
    let default_branch = resolve_default_branch(repo_path);

    // Check behind_count via git rev-list
    let output = git_out(&[
        "-C",
        repo_path.to_str().unwrap_or("."),
        "rev-list",
        "--count",
        &format!("HEAD..origin/{}", default_branch),
    ])
    .map_err(|e| format!("git rev-list failed: {}", e))?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).to_string());
    }

    let count_str = String::from_utf8_lossy(&output.stdout);
    let behind_count: i32 = count_str
        .trim()
        .parse()
        .map_err(|e| format!("parse behind_count: {}", e))?;

    Ok(behind_count > 0)
}

/// Pull updated source code from origin. Returns (success, message).
///
/// Enforces the /pull-scoped hard rules the repo's pull executor lives by:
/// the tree must be ON the default branch AND clean, or we refuse — an
/// auto-fresh engine must never disturb operator WIP or a parked feature
/// branch. `--ff-only` additionally refuses diverged history.
fn pull_and_update_app(repo_path: &std::path::Path) -> Result<(bool, String), String> {
    let repo_str = repo_path.to_str().unwrap_or(".");
    let default_branch = resolve_default_branch(repo_path);

    // Guard 1: must be parked on the default branch.
    let head = git_out(&["-C", repo_str, "symbolic-ref", "--short", "-q", "HEAD"])
        .map_err(|e| format!("git symbolic-ref failed: {}", e))?;
    let on_branch = String::from_utf8_lossy(&head.stdout).trim().to_string();
    if on_branch != default_branch {
        return Ok((
            false,
            format!(
                "refused: tree is on '{}' not default '{}' — auto-fresh never \
                 switches or pulls a non-default branch",
                on_branch, default_branch
            ),
        ));
    }

    // Guard 2: tree must be clean (uncommitted WIP is an implicit claim).
    let porcelain = git_out(&["-C", repo_str, "status", "--porcelain"])
        .map_err(|e| format!("git status failed: {}", e))?;
    if !porcelain.stdout.is_empty() {
        return Ok((
            false,
            "refused: working tree has uncommitted changes — auto-fresh never \
             pulls over WIP"
                .to_string(),
        ));
    }

    let output = git_out_net(&[
        "-C",
        repo_str,
        "pull",
        "--ff-only",
        "origin",
        &default_branch,
    ])
    .map_err(|e| format!("git pull failed: {}", e))?;

    let success = output.status.success();
    let message = String::from_utf8_lossy(if success {
        &output.stdout
    } else {
        &output.stderr
    });

    Ok((success, message.to_string()))
}

/// Build the platform shell invocation for an operator-configured command —
/// `cmd /C` on Windows, `sh -c` elsewhere (same split as agent_runtime's
/// spawn path).
///
/// **Do not assume `sh -c '<cmd>'` gives you a shell with the real tool as a
/// child.** `/bin/sh` is bash on macOS and on the RHEL family, and bash `exec`s
/// a single simple command: `bash -c "npm run dev"` has NO children — the
/// direct child *is* the server. dash forks instead. Nothing here may depend on
/// which of those it got, which is why the two callers below differ by WHICH
/// helper they hand this to, not by how hard they kill.
fn shell_command_in(cwd: &str, command: &str) -> std::process::Command {
    let mut cmd = if cfg!(target_os = "windows") {
        let mut c = crate::process_helpers::no_window("cmd");
        c.args(["/C", command]);
        c
    } else {
        let mut c = crate::process_helpers::no_window("sh");
        c.args(["-c", command]);
        c
    };
    cmd.current_dir(cwd);
    cmd
}

/// Run a configured `build_command` to completion, capturing its output.
///
/// Bounded, but generously: this runs an operator-configured BUILD command
/// (`pnpm install && pnpm build` and friends) from the 300s auto-fresh engine,
/// and a legitimate cold build genuinely takes many minutes — killing one at a
/// short budget would make auto-fresh never succeed. What the bound buys is
/// that a build which hangs (a package manager waiting on a credential prompt,
/// a wedged network fetch) cannot hold an auto-fresh blocking thread forever,
/// which is the 2026-08-30 defect class. A build that overran 30 minutes IS
/// wedged, and everything it spawned is garbage, so the whole tree is reaped.
fn run_build_command(cwd: &str, command: &str) -> std::io::Result<std::process::Output> {
    crate::process_helpers::output_with_timeout_labeled(
        shell_command_in(cwd, command),
        AUTO_FRESH_SHELL_TIMEOUT,
        "fleet: auto-fresh build_command",
    )
}

/// Start a configured `start_command`, which exists to LEAVE A SERVER RUNNING.
///
/// Goes through [`crate::process_helpers::start_detached`] — a different door
/// from the build command's, not a flag on the same one — because a captured
/// child cannot survive this call:
///
/// - the pipe reader threads are released when the CALL returns, which closes
///   the read ends; the server that inherited a write end then dies of SIGPIPE
///   on its next log line (`Command` resets SIGPIPE to `SIG_DFL` in the child).
///   Measured at ~2.25s after auto-fresh reported "started successfully" for
///   the common `sh -c 'npm run dev &'` shape;
/// - and where `/bin/sh` is bash, the shell `exec`s, so there is no "just the
///   shell" left to kill at the deadline — the direct child is the server.
///
/// So: stdio to `/dev/null`, and the child is never signalled. **The caller
/// therefore gets no stdout/stderr from it, ever** — see
/// [`execute_build_and_restart`] for what is reported instead.
fn start_app_command(
    cwd: &str,
    command: &str,
) -> std::io::Result<crate::process_helpers::DetachedStart> {
    crate::process_helpers::start_detached(
        shell_command_in(cwd, command),
        AUTO_FRESH_SHELL_TIMEOUT,
        "fleet: auto-fresh start_command",
    )
}

/// Execute build_command and start_command for pull_build strategy.
/// Blocking — runs a possibly-minutes-long build; call ONLY from the
/// blocking pool (`process_auto_fresh_app`'s phase-2 closure).
fn execute_build_and_restart(app: &qontinui_types::apps::App, app_id: &str) -> Result<(), String> {
    // Treat a BLANK command as absent, and refuse to report "built" when there
    // is nothing to run.
    //
    // Two ways a `pull_build` app can reach this function with no work to do,
    // and both used to return `Ok(())` — which `process_auto_fresh_app` writes
    // as `app_deploy_state = "fresh"` at the freshly-pulled SHA. That is a host
    // advertising itself to the `fresh_only` dispatcher as running the latest
    // code while it still serves the previous artifact:
    //
    //   1. a stored empty/whitespace command — `cmd /C ""` and `sh -c '   '`
    //      both exit 0, so the old `output.status.success()` check passed;
    //   2. both commands NULL — neither `if let Some` arm ran at all.
    //
    // `Some("")` should no longer reach the DB (`pg/apps.rs::normalize_command`
    // clears it at both write doors), but rows predating that fix exist, and
    // qontinui-web writes this table directly — so the check belongs here too.
    // This is the only mechanism that corrects an already-stored blank.
    let build_cmd = app
        .build_command
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    let start_cmd = app
        .start_command
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());

    if build_cmd.is_none() && start_cmd.is_none() {
        return Err(format!(
            "app '{}' is configured pull_build but has no build_command or \
             start_command — refusing to report a successful build. Set a \
             command, or switch the app to pull_only if its source tree is \
             the deployment.",
            app_id
        ));
    }

    // Execute build_command if present
    if let Some(ref build_cmd) = build_cmd {
        info!(
            "fleet::auto_fresh_engine::execute_build: app_id={} \
             running build_command: {}",
            app_id, build_cmd
        );

        let output = run_build_command(&app.repo_root, build_cmd)
            .map_err(|e| format!("build_command failed: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("build_command error: {}", stderr));
        }

        debug!("fleet::auto_fresh_engine::execute_build: build_command succeeded");
    }

    // Execute start_command if present
    if let Some(ref start_cmd) = start_cmd {
        info!(
            "fleet::auto_fresh_engine::execute_start: app_id={} \
             running start_command: {}",
            app_id, start_cmd
        );

        // A start_command exists to leave a server running, so it is started
        // DETACHED: no pipes (an abandoned reader would SIGPIPE the server) and
        // no kill (where /bin/sh is bash the shell execs, so "the child" IS the
        // server). The cost is that there is no stderr to quote here, and the
        // report below says so rather than printing an empty string as though
        // the command had been silent.
        match start_app_command(&app.repo_root, start_cmd)
            .map_err(|e| format!("start_command failed to spawn: {}", e))?
        {
            // The foreground shape (`npm run dev`): still running at the
            // deadline is exactly what was asked for, and it is left alive.
            crate::process_helpers::DetachedStart::StillRunning { pid } => {
                info!(
                    "fleet::auto_fresh_engine::execute_start: app_id={} \
                     start_command still running (pid={}) — left alive",
                    app_id, pid
                );
            }
            // The backgrounding shape (`npm run dev &`): the shell exits 0 and
            // whatever it started keeps running.
            crate::process_helpers::DetachedStart::Exited(status) if status.success() => {
                debug!("fleet::auto_fresh_engine::execute_start: start_command exited 0");
            }
            crate::process_helpers::DetachedStart::Exited(status) => {
                return Err(format!(
                    "start_command exited {} — its stdout/stderr were not captured \
                     (a start_command runs detached so this call cannot kill the server \
                     it starts), so check the app's own log, or redirect inside the \
                     command itself",
                    status
                ));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reconcile runs on a heartbeat with no user action, so a changed
    /// binding set has to reach the UI from here or it never does, and an
    /// unchanged pass (every 30 s heartbeat) must not reach it at all.
    #[test]
    fn only_a_changed_binding_reconcile_tells_the_ui() {
        use qontinui_runner_lib::pair::BindingReconcileReport;
        let notified = |report: BindingReconcileReport| {
            let mut count = 0;
            apply_binding_reconcile_report(report, || count += 1);
            count
        };
        let tenant = uuid::Uuid::from_u128(7);
        assert_eq!(notified(BindingReconcileReport::default()), 0);
        assert_eq!(
            notified(BindingReconcileReport {
                held: vec![(tenant, 1)],
                ..Default::default()
            }),
            0,
            "a held binding changed nothing"
        );
        for changed in [
            BindingReconcileReport {
                dropped: vec![tenant],
                ..Default::default()
            },
            BindingReconcileReport {
                dropped_slots: vec![tenant],
                ..Default::default()
            },
            BindingReconcileReport {
                default_repointed: Some(None),
                ..Default::default()
            },
        ] {
            assert_eq!(notified(changed.clone()), 1, "{changed:?}");
        }
    }

    /// The heartbeat hands its report to the function the test above drives,
    /// with the event that the tenant list listens for.
    #[test]
    fn the_heartbeat_reconcile_notifies_with_the_bindings_event() {
        // Whitespace is collapsed on both sides, so a reformat cannot fail this.
        // The needle cannot match its own spelling here: the `\` continuation
        // stays in the squashed source between `report,` and `crate::`.
        let squash = |s: &str| s.split_whitespace().collect::<String>();
        let needle = "Ok(report) => apply_binding_reconcile_report( report, \
                      crate::commands::web_integration::notify_tenant_bindings_changed,";
        let source = squash(include_str!("fleet.rs"));
        assert!(source.contains(&squash(needle)));
        // The legacy backfill announces only when it reports a rewrite.
        assert!(source.contains(&squash(
            "Ok(true) => crate::commands::web_integration::notify_tenant_bindings_changed(), \
             Ok(false) => {}"
        )));
    }

    /// Phase 3 (plan 2026-09-23-…-ungated): at a CRITICAL verdict the tree
    /// publisher's tick never calls `publish_tree_state` — so no `capture_tree`
    /// and no `fetch_due` `git fetch`, zero `git` spawns — across repeated
    /// ticks, and logs the skip exactly once. After the capped backoff it
    /// publishes again.
    #[test]
    fn tree_publisher_tick_sheds_capture_at_critical_and_logs_once() {
        use crate::resource_guard::{
            capture_logs, test_skip_verdict, BackgroundShed, BackgroundWork, ShedPolicy,
            SHED_BACKOFF_MAX_CYCLES,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let publishes = AtomicUsize::new(0);
        let counter = &publishes;
        let publish = move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let ((), logs) = capture_logs(|| {
            rt.block_on(async {
                let mut shed =
                    BackgroundShed::new("tree_publisher", ShedPolicy::ThrottleAndBackoff);
                let skip = test_skip_verdict();
                for _ in 0..10 {
                    shed_gated_cycle(&mut shed, &skip, "fleet::tree_publisher", publish).await;
                }
                assert_eq!(
                    publishes.load(Ordering::SeqCst),
                    0,
                    "a shed tick captures nothing"
                );
                for _ in 0..SHED_BACKOFF_MAX_CYCLES {
                    shed_gated_cycle(
                        &mut shed,
                        &BackgroundWork::Run,
                        "fleet::tree_publisher",
                        publish,
                    )
                    .await;
                }
                assert_eq!(publishes.load(Ordering::SeqCst), 0, "still holding off");
                shed_gated_cycle(
                    &mut shed,
                    &BackgroundWork::Run,
                    "fleet::tree_publisher",
                    publish,
                )
                .await;
                assert_eq!(publishes.load(Ordering::SeqCst), 1);
            })
        });
        assert_eq!(
            logs.matches("skipping tree_publisher's background work")
                .count(),
            1,
            "{logs}"
        );
    }

    /// Sustained WARN thins the tree publisher to one publish every fourth
    /// tick rather than stopping it.
    #[test]
    fn tree_publisher_tick_runs_one_tick_in_four_at_sustained_warn() {
        use crate::resource_guard::{test_throttle_verdict, BackgroundShed, ShedPolicy};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let publishes = AtomicUsize::new(0);
        let counter = &publishes;
        let publish = move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut shed = BackgroundShed::new("tree_publisher", ShedPolicy::ThrottleAndBackoff);
            let throttle = test_throttle_verdict();
            for _ in 0..8 {
                shed_gated_cycle(&mut shed, &throttle, "fleet::tree_publisher", publish).await;
            }
        });
        assert_eq!(publishes.load(Ordering::SeqCst), 2);
    }

    /// The auto-fresh engine skips at WARN as well as CRITICAL, and resumes on
    /// the very next `Run` tick — no backoff. A `Run` verdict (which is what an
    /// UNKNOWN reading produces) runs every tick, exactly as before.
    #[test]
    fn auto_fresh_tick_skips_at_warn_and_critical_and_resumes_immediately() {
        use crate::resource_guard::{
            test_skip_verdict, test_throttle_verdict, BackgroundShed, BackgroundWork, ShedPolicy,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cycles = AtomicUsize::new(0);
        let counter = &cycles;
        let cycle = move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut shed = BackgroundShed::new("auto_fresh_engine", ShedPolicy::SkipTick);
            let name = "fleet::auto_fresh_engine";
            shed_gated_cycle(&mut shed, &test_throttle_verdict(), name, cycle).await;
            shed_gated_cycle(&mut shed, &test_skip_verdict(), name, cycle).await;
            assert_eq!(cycles.load(Ordering::SeqCst), 0);
            shed_gated_cycle(&mut shed, &BackgroundWork::Run, name, cycle).await;
            shed_gated_cycle(&mut shed, &BackgroundWork::Run, name, cycle).await;
            assert_eq!(cycles.load(Ordering::SeqCst), 2);
        });
    }

    /// The production half of a module's source, with the test module cut off.
    ///
    /// A pin must never scan `#[cfg(test)]` code: a call site written inside a
    /// test would otherwise satisfy "the writer is guarded" while production
    /// code had none, and a negative assertion would match its own string
    /// literal. The first version of the pin below failed exactly that way.
    ///
    /// Splits on the test MODULE header, not on a bare `#[cfg(test)]`. Several
    /// of the modules scanned here carry test-only helpers in production
    /// position — `census.rs`'s `publish_census_for_test` sits ~1200 lines
    /// above the writers — so splitting on the attribute alone would silently
    /// truncate the scan to a prefix containing no call sites at all, and the
    /// pin would then pass or fail for reasons unrelated to the guard.
    fn prod_part(src: &str) -> &str {
        src.split_once(
            "
#[cfg(test)]
mod tests {",
        )
        .map(|(before, _)| before)
        .unwrap_or(src)
    }

    /// Collapse all whitespace so the pin matches a call site regardless of how
    /// `rustfmt` wrapped it. The guard call is ~90 columns before indentation,
    /// so it sits right at the wrap boundary — a pin that required it on one
    /// physical line would fail the day a writer moved one nesting level in,
    /// reporting a missing guard that is in fact present.
    fn squeezed(src: &str) -> String {
        src.chars().filter(|c| !c.is_whitespace()).collect()
    }

    /// Every machine-scoped writer must consult the guard.
    ///
    /// Pinned at the SOURCE level because the predicate reads `QONTINUI_PORT`,
    /// which other harness threads mutate — an env-driven assertion here would
    /// flake, as `instance::primary_keeps_the_unscoped_path` records. What this
    /// catches is the regression that matters: a writer added or refactored
    /// without the guard travelling with it.
    ///
    /// Deliberately ONE pin spanning every module that hosts such a writer,
    /// rather than a per-module pin. The rule being defended is that the guard
    /// generalises; a pin that stops at `fleet.rs` re-creates in the TEST layer
    /// the single-place keying that caused the outage in the first place, and
    /// the sibling writers (`census`, `fs_backstop`) would be unpinned exactly
    /// because they live elsewhere.
    #[test]
    fn every_machine_scoped_writer_consults_the_guard() {
        const GUARD: &str =
            "machine_state_publish_allowed(crate::instance::owns_shared_root_state())";

        // (module under src/, minimum guarded call sites, what they are). Each
        // module is read at run time, as `every_phase4_entry_point_is_classified`
        // reads its own, so a tree that lacks one fails THIS pin by name
        // instead of failing the whole test build.
        let modules = [
            (
                "fleet.rs",
                5,
                "the boot budget publish, the republisher, the heartbeat, and the tree \
                 publisher at BOTH its spawn and its write (`publish_tree_state`, which is \
                 `pub` and so reachable past the spawn guard)",
            ),
            (
                "agent_worktree/census.rs",
                1,
                "`runs_machine_census`, the module's one spelling of the rule. Its call \
                 sites — the periodic walk spawn, `ChunkPoster::resolve_dest` (the POST \
                 chokepoint every walk trigger routes through) and the volume probe — are \
                 pinned by census.rs's own `the_census_post_chokepoint_carries_the_guard` and \
                 `the_walk_spawn_and_the_volume_probe_ask_runs_machine_census`",
            ),
            (
                "agent_worktree/fs_backstop.rs",
                1,
                "the canonical-drift tick, which scans the shared canonical checkouts and \
                 POSTs device-keyed",
            ),
            (
                "main.rs",
                1,
                "the plan adapter's `ScanReportGate`, handed to `spawn_if_configured` — the \
                 scan-root reading is one web row per device, so a secondary's report would \
                 flip the machine's row (the lib crate cannot call the guard itself)",
            ),
            (
                "fleet/database_report.rs",
                2,
                "the `runner_database` publisher's spawn and EVERY tick (`publish_once`): a \
                 temp runner shares the primary's device_id, so its report would raise or \
                 clear a database alert on the primary's device",
            ),
            (
                "fleet/status_report.rs",
                1,
                "`post_runner_report`, the one door every runner-report key leaves through \
                 (`POST /coord/status`)",
            ),
        ];

        let src_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for (name, want, what) in modules {
            let src = std::fs::read_to_string(src_root.join(name))
                .unwrap_or_else(|e| panic!("{name}: cannot read the module ({e})"));
            let found = squeezed(prod_part(&src)).matches(GUARD).count();
            assert!(
                found >= want,
                "{name}: expected at least {want} guarded call site(s) — {what} — but found \
                 {found}. A machine-scoped writer lost its instance guard."
            );
        }
    }

    use crate::test_env::{env_lock, EnvVarRestore};

    // ---- periodic budget re-publish ----

    /// The cadence knob, including the floor. A misconfigured `0` must not
    /// turn the re-assert into a hot loop hammering coord's budget endpoint —
    /// `tokio::time::interval` with a zero period never yields.
    ///
    /// Holds `env_lock` for the whole body and restores via `EnvVarRestore`,
    /// per the convention in `main.rs::test_env`: this binary's tests run in
    /// parallel and `std::env` is process-global, so an unsynchronized
    /// set/read pair is the flake class fixed 2026-07-11. The hand-rolled
    /// save/restore this replaces also leaked the var on the panic path,
    /// because an `assert!` failure skipped the restore at the end.
    #[test]
    fn budget_republish_interval_defaults_and_floors() {
        let _env = env_lock();
        let _restore = EnvVarRestore::capture(&["COORD_BUDGET_REPUBLISH_SECS"]);

        std::env::remove_var("COORD_BUDGET_REPUBLISH_SECS");
        assert_eq!(budget_republish_secs(), BUDGET_REPUBLISH_DEFAULT_SECS);

        std::env::set_var("COORD_BUDGET_REPUBLISH_SECS", "120");
        assert_eq!(budget_republish_secs(), 120);

        // Below the floor, and unparseable, both fall back to something sane.
        std::env::set_var("COORD_BUDGET_REPUBLISH_SECS", "0");
        assert_eq!(budget_republish_secs(), 60, "0 must floor to 60s");
        std::env::set_var("COORD_BUDGET_REPUBLISH_SECS", "not-a-number");
        assert_eq!(
            budget_republish_secs(),
            BUDGET_REPUBLISH_DEFAULT_SECS,
            "garbage must fall back to the default, not to 0"
        );
    }

    // ---- who may write the shared device row ----

    /// The 2026-07-28 outage in one assertion: a runner that does not own
    /// shared machine-wide state must not publish the budget, because
    /// `coord.devices` is keyed by the machine-wide `device_id` every instance
    /// shares. A secondary's publish is not an insert, it is an overwrite —
    /// and coord's `upsert_budget` sets `max_concurrent_builds` with no
    /// COALESCE, so a `test-*` runner that reads `ci_node.enabled` as false in
    /// its own instance settings zeroes the primary's capacity and un-elects
    /// the machine from the shadow lane.
    ///
    /// Pinned on the pure core rather than through the env, because
    /// `owns_shared_root_state` reads `QONTINUI_PORT` — which
    /// `scheduler_service`'s tests mutate on other harness threads.
    #[test]
    fn only_the_shared_state_owner_publishes_the_budget() {
        assert!(
            machine_state_publish_allowed(true),
            "the primary owns the machine's device row and must keep publishing"
        );
        assert!(
            !machine_state_publish_allowed(false),
            "a secondary must never write the shared device row — this is the \
             2026-07-28 six-day shadow-lane outage"
        );
    }

    /// The guard must be the SAME predicate the republisher uses, not just the
    /// boot path. Re-asserting on a timer from an instance that may not write
    /// would replace a one-shot clobber with a permanent flap: the secondary's
    /// zero and the primary's real capacity alternating every interval, which
    /// is strictly harder to diagnose than the original bug.
    ///
    /// This pins the coupling that makes that impossible — both entry points
    /// funnel through `machine_state_publish_allowed`, so a secondary contributes no
    /// writes at all rather than half of them.
    #[test]
    fn republisher_and_boot_publish_share_one_ownership_predicate() {
        for owns in [true, false] {
            assert_eq!(
                machine_state_publish_allowed(owns),
                owns,
                "both call sites must gate on shared-state ownership alone"
            );
        }
    }

    // ---- who owns which budget column ----

    /// `ci_node` settings for the tests below. Written out field-by-field
    /// rather than via a `..Default::default()` so a future field addition
    /// surfaces here as a compile error instead of being silently defaulted
    /// into a payload assertion.
    fn ci_settings(enabled: bool, max_concurrent_builds: u32) -> crate::settings::CiNodeSettings {
        crate::settings::CiNodeSettings {
            enabled,
            max_concurrent_builds: Some(max_concurrent_builds),
            repo_allowlist: Vec::new(),
            min_free_disk_gb: 50,
            canonical_converge: false,
            last_directive_id: None,
            last_directive_requested_at: None,
            local_edited_at: None,
        }
    }

    /// A fixed host for the budget tests: 48 cores / 368 GiB (merytshost), so
    /// the unset-capacity suggestion is a known 12.
    fn test_host() -> crate::ci_node::host_sizing::HostCapacity {
        crate::ci_node::host_sizing::HostCapacity {
            mem_bytes: Some(368 * 1024 * 1024 * 1024),
            cpus: 48,
        }
    }

    fn budget_json(ci: &crate::settings::CiNodeSettings) -> serde_json::Value {
        serde_json::to_value(build_budget_request(
            "test-host",
            MachineRole::Agent,
            Resources {
                cpu_cores: 8,
                memory_gb: 32,
                disk_total_gb: 1000,
            },
            0,
            ci,
            test_host(),
            crate::ci_node::host_sizing::suggested_concurrent_builds(test_host()),
            CiReservation::Bounded(0),
        ))
        .expect("budget payload must serialize")
    }

    /// The 2026-07-28 outage, retired at its root.
    ///
    /// A runner that has not opted in as a CI node has no opinion about build
    /// capacity — the SUPERVISOR owns that column. Under coord's
    /// `COALESCE($n, column)` write semantics the only way to say "not mine"
    /// is to leave the field OFF the wire; a `0` is a write of zero, which is
    /// precisely the value that un-elected this machine from the shadow lane
    /// for six days.
    ///
    /// Asserted on `serde_json::to_value` rather than through a live request
    /// because `skip_serializing_if` is the mechanism under test: an
    /// `Option::None` that still serializes as `null` would satisfy a
    /// struct-level assertion and STILL clobber the column.
    #[test]
    fn budget_payload_omits_max_concurrent_builds_when_ci_node_disabled() {
        let json = budget_json(&ci_settings(false, 4));
        assert!(
            json.get("max_concurrent_builds").is_none(),
            "a non-CI runner must OMIT the build column it does not own — \
             sending 0 (or null) is the 2026-07-28 clobber. Payload: {json}"
        );
        // Post capacity-split: the runner's own CI slot count is a SEPARATE
        // column, and a disabled ci_node asserts an explicit zero into it
        // rather than going silent. Silence is how this payload says "not
        // mine", and that column IS this publisher's.
        assert_eq!(
            json.get("max_concurrent_ci_jobs").and_then(|v| v.as_i64()),
            Some(0),
            "a disabled ci_node OWNS its CI slot count and must assert zero, \
             not omit it — omission would leave a stale non-zero standing: {json}"
        );
        // The agent count is coord's derivation from the sizes and the CI
        // reservation below, so the Agent role sends none: an omitted field is
        // what lets coord derive it, and a non-zero number here would be a
        // second copy of coord's formula.
        assert!(
            json.get("max_concurrent_agents").is_none(),
            "the Agent role leaves the agent count to coord: {json}"
        );
        assert_eq!(
            json.get("ci_reserved_gib").and_then(|v| v.as_i64()),
            Some(0),
            "the CI reservation coord derives the agent count from must stay on the wire: {json}"
        );
        // Machine-resource fields describe the BOX, not this process — both
        // publishers mean the same thing by them, so there is nothing to
        // disagree about and nothing to omit.
        for owned in ["hostname", "cpu_cores", "memory_gb", "disk_total_gb"] {
            assert!(
                json.get(owned).is_some(),
                "{owned} describes the machine and must stay on the wire: {json}"
            );
        }
    }

    /// `role` must never leave this process, whatever the CI-node setting or
    /// the declared [`MachineRole`].
    ///
    /// `coord.devices.role` is one scalar shared with the supervisor, which
    /// publishes `build`. Every `agent` the runner sent overwrote that and hid
    /// the box from `build_dispatcher`'s `WHERE role = 'build'`. Asserted for
    /// BOTH roles and both CI settings so a future edit cannot re-arm the
    /// write through some conditional branch.
    #[test]
    fn budget_payload_never_publishes_role() {
        for role in [MachineRole::Agent, MachineRole::Build] {
            for enabled in [true, false] {
                let json = serde_json::to_value(build_budget_request(
                    "test-host",
                    role,
                    Resources {
                        cpu_cores: 8,
                        memory_gb: 32,
                        disk_total_gb: 1000,
                    },
                    0,
                    &ci_settings(enabled, 2),
                    test_host(),
                    12,
                    CiReservation::Bounded(0),
                ))
                .expect("budget payload must serialize");
                assert!(
                    json.get("role").is_none(),
                    "the supervisor owns coord.devices.role; the runner asserting \
                     {:?} into it is what hides this box from build_dispatcher: {json}",
                    role
                );
                // The agent count is now optional on the wire: the Agent role
                // leaves it to coord's derivation, the Build role must still
                // assert an explicit 0, or coord would derive a non-zero agent
                // cap for a build box.
                match role {
                    MachineRole::Agent => assert!(
                        json.get("max_concurrent_agents").is_none(),
                        "the Agent role leaves max_concurrent_agents to coord: {json}"
                    ),
                    MachineRole::Build => assert_eq!(
                        json.get("max_concurrent_agents"),
                        Some(&serde_json::json!(0)),
                        "the Build role must publish an explicit 0: {json}"
                    ),
                }
            }
        }
    }

    /// The other direction: an opted-in CI node DOES own its CI slot count and
    /// must send it, including a deliberate `0`. An omission-always change
    /// would leave a CI node unable to advertise (or to withdraw) capacity —
    /// the same outage with the sign flipped.
    ///
    /// Post capacity-split this reads `max_concurrent_ci_jobs`. The VALUE is
    /// unchanged — still the runner's `ci_node.max_concurrent_builds` setting —
    /// but it now lands in a column with ONE consumer (`ci_dispatch`) and ONE
    /// publisher, instead of sharing `max_concurrent_builds` with
    /// `build_dispatcher` and the supervisor. That sharing is the defect: two
    /// consumers meaning two different things by one column, two publishers
    /// each correct about their own, alternating. Caught live on 2026-08-14 at
    /// 08:51Z — `spaceship` read `max_concurrent_builds = 1` (this runner's
    /// number) on a box where the supervisor derives 8.
    #[test]
    fn budget_payload_includes_max_concurrent_ci_jobs_when_ci_node_enabled() {
        let json = budget_json(&ci_settings(true, 3));
        assert_eq!(
            json.get("max_concurrent_ci_jobs").and_then(|v| v.as_i64()),
            Some(3),
            "an enabled ci_node owns its CI slot count and must publish it: {json}"
        );

        let zero = budget_json(&ci_settings(true, 0));
        assert_eq!(
            zero.get("max_concurrent_ci_jobs").and_then(|v| v.as_i64()),
            Some(0),
            "an enabled ci_node configured to 0 is an OPINION of zero and must \
             reach the wire — omission would make capacity un-withdrawable"
        );
    }

    /// Review round 5 on qontinui-runner#2921: a failed boot publish records
    /// nothing (`-1`), and an ENABLED node then owes its capacity on the next
    /// tick instead of waiting a budget period; a disabled one does not.
    #[test]
    fn a_failed_boot_publish_is_owed_on_the_next_tick_for_an_enabled_node() {
        assert!(ci_jobs_publish_owed(CI_JOBS_NEVER_PUBLISHED, 4, true));
        assert!(!ci_jobs_publish_owed(CI_JOBS_NEVER_PUBLISHED, 0, false));
        // Nowhere to publish to: not re-run every tick.
        assert!(!ci_jobs_publish_owed(CI_JOBS_UNPUBLISHABLE, 4, true));
        assert!(!ci_jobs_publish_owed(4, 4, true));
        assert!(ci_jobs_publish_owed(4, 5, true));
        assert!(ci_jobs_publish_owed(4, 0, false), "disabling is a change");
        assert!(!ci_jobs_publish_owed(i64::from(i32::MAX), u32::MAX, true));
    }

    /// Plan `2026-09-22-ci-capacity-is-hand-typed-...` Phase 2: an enabled
    /// node that was never configured publishes the HOST suggestion for the
    /// supplied capacity, not a flat 1; a disabled one still publishes 0.
    #[test]
    fn budget_payload_publishes_the_host_suggestion_when_capacity_is_unset() {
        let mut ci = ci_settings(true, 0);
        ci.max_concurrent_builds = None;
        assert_eq!(
            budget_json(&ci)
                .get("max_concurrent_ci_jobs")
                .and_then(|v| v.as_i64()),
            Some(12),
            "48c/368GiB suggests 12 slots"
        );
        ci.enabled = false;
        assert_eq!(
            budget_json(&ci)
                .get("max_concurrent_ci_jobs")
                .and_then(|v| v.as_i64()),
            Some(0),
            "disabled ⇒ 0 is unchanged"
        );
    }

    /// **The capacity split's wire guard.** The runner must NEVER put
    /// `max_concurrent_builds` on the wire again — not a value, not a zero, not
    /// a `null` — whatever the ci_node setting.
    ///
    /// Before the split this publisher wrote its CI slot count into that column
    /// whenever `ci_node` was enabled, because that is what coord's
    /// `ci_dispatch` read. The same column carries build-POOL slots for
    /// `build_dispatcher`, whose publisher is the supervisor (deriving
    /// `min(memory_gb/4, cpu_cores/4)` = 8 on this box). So the two alternated,
    /// each writing a number that was correct for its own consumer.
    ///
    /// Asserted across BOTH ci_node states and several capacities, because the
    /// pre-split write was conditional on exactly that flag: a partial revert
    /// would re-arm it on the enabled branch only, which is the branch that
    /// matters. This is the runner-side counterpart to the sibling assertion
    /// that `role` never reaches the wire — same ownership rule, second column.
    #[test]
    fn budget_payload_never_publishes_the_supervisor_owned_build_column() {
        for enabled in [true, false] {
            for capacity in [0, 1, 8] {
                let json = budget_json(&ci_settings(enabled, capacity));
                assert!(
                    json.get("max_concurrent_builds").is_none(),
                    "the supervisor owns coord.devices.max_concurrent_builds; \
                     this runner writing its CI slot count there is the \
                     alternation the capacity split exists to end \
                     (enabled={enabled}, capacity={capacity}): {json}"
                );
            }
        }
    }

    // ---- coord data-plane authentication ----
    //
    // `every_fleet_coord_writer_attaches_device_auth` used to live here,
    // scoped to `fleet.rs` + `bin/qontinui_profile.rs`. It has been WIDENED,
    // not deleted: `crates/runner-repo-tests/tests/repo_lints/coord_auth_pin.rs` runs the same predicate
    // over every coord-touching file in `src-tauri/src`, so the publishers
    // below are still pinned — along with the ~24 bare coord writers that the
    // file-scoped version explicitly disclaimed covering.
    //
    // One predicate, one allowlist, one place to review. A second test with
    // overlapping scope would mean two allowlists that can disagree, and the
    // narrower one going green is exactly the false comfort this plan is about.

    // ---- repo-freshness Layer 1 — fetch interval gate ----

    #[test]
    fn fetch_due_first_call_true_then_immediate_false() {
        // Unique path so the process-global last-fetch map can't collide with
        // another test. The interval is >= 5s for any env config, so an
        // immediately-following call is never due regardless of the knob.
        let p = std::path::PathBuf::from(format!(
            "/tmp/freshness-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let t0 = std::time::Instant::now();
        // Never-fetched repo is due, and records the attempt.
        assert!(fetch_due(&p, t0), "first call should be due");
        // A call right after (well inside the >=5s interval) is not due.
        assert!(
            !fetch_due(&p, std::time::Instant::now()),
            "immediate re-call should not be due"
        );
    }

    #[test]
    fn tree_fetch_interval_floored_at_5s() {
        // Even with no env set the default is 60s; the floor guarantees >= 5s.
        assert!(tree_fetch_interval() >= Duration::from_secs(5));
    }

    // ---- chkguard Phase 3 — restore_default executor (real temp git) ----

    /// Run git in `dir`, asserting success. Identity pinned per-invocation so
    /// the temp repos commit without global config.
    fn tgit(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} in {dir:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn ensure_repo_info_exclude_heals_existing_untracked_artifacts() {
        let dir =
            std::env::temp_dir().join(format!("fleet-exclude-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        tgit(&dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        tgit(&dir, &["add", "."]);
        tgit(&dir, &["commit", "-m", "A"]);

        // A NESTED entry (`.claude/worktrees/`) needs its parent to contain a
        // TRACKED file, or `git status --porcelain` collapses the whole
        // untracked tree to `?? .claude/` and the per-entry precondition below
        // cannot see the nested path -- it would fail on `.claude/worktrees/`
        // with a message about the wrong thing. Real repos always have that
        // tracked sibling (`.claude/commands/*.md`); a scratch fixture does
        // not, so build it. Only the PRECONDITION needs this: the post-heal
        // "porcelain is empty" assert passes either way, because git stops
        // reporting the collapsed `?? .claude/` once everything under it is
        // excluded.
        //
        // `Path::parent()` yields `Some("")` for a single-component relative
        // path, so the four flat entries are skipped and only genuinely nested
        // ones build a sibling. `--allow-empty` keeps this honest if the roster
        // ever holds no nested entry at all: an empty commit is a no-op, where
        // a bare `git commit` would abort and `tgit`'s success assert would
        // panic about "nothing to commit".
        for pat in MANAGED_REPO_EXCLUDES {
            if let Some(parent) = std::path::Path::new(pat.trim_end_matches('/')).parent() {
                if parent.as_os_str().is_empty() {
                    continue;
                }
                let pd = dir.join(parent);
                std::fs::create_dir_all(&pd).unwrap();
                std::fs::write(pd.join("tracked-sibling"), "t").unwrap();
            }
        }
        tgit(&dir, &["add", "."]);
        tgit(
            &dir,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "tracked siblings for nested roster entries",
            ],
        );

        // The stray machine artifacts already present BEFORE we exclude — the
        // retroactive-heal case that obviates a `.gitignore` sweep.
        // Materialize a stray artifact for EVERY roster entry, so the
        // "porcelain is empty afterwards" assertion below proves each pattern
        // is actually honored by git -- not merely that its text reached the
        // file. A future entry spelled `/target-agent` or `target-agent/**`
        // would land in the exclude file and exclude nothing; only a fixture
        // derived from the roster catches that.
        // A glob entry is materialized as one concrete name it matches (`*`
        // is not a legal filename character on Windows).
        let concrete = |pat: &str| pat.trim_end_matches('/').replace('*', "x");
        for pat in MANAGED_REPO_EXCLUDES {
            let p = dir.join(concrete(*pat));
            if pat.ends_with('/') {
                std::fs::create_dir_all(&p).unwrap();
                std::fs::write(p.join("x"), "x").unwrap();
            } else {
                std::fs::write(&p, "x").unwrap();
            }
        }
        let before = tgit(&dir, &["status", "--porcelain"]);
        // Each entry must read dirty in its OWN right before the heal --
        // otherwise a pattern could "pass" the post-heal check by never having
        // been reported in the first place (a global core.excludesFile already
        // covering it, say), and the test would prove nothing.
        //
        // Matched per-LINE and exactly, not with `before.contains(pat)`: roster
        // entries alias as substrings of one another (`agent-worktrees/` is a
        // substring of `?? .agent-worktrees/`), so a substring check would let
        // an entry that stopped being reported ride on a sibling's line and the
        // assert would silently stop asserting.
        for pat in MANAGED_REPO_EXCLUDES {
            let want = concrete(*pat);
            assert!(
                before.lines().any(|l| {
                    l.split_whitespace()
                        .nth(1)
                        .is_some_and(|path| path.trim_end_matches('/') == want)
                }),
                "precondition: {pat:?} must make the tree dirty before excluding \
                 (porcelain was: {before:?})"
            );
        }

        ensure_repo_info_exclude(&dir);

        assert!(
            tgit(&dir, &["status", "--porcelain"]).is_empty(),
            "tree must read clean once artifacts are excluded"
        );
        let exclude =
            std::fs::read_to_string(dir.join(".git").join("info").join("exclude")).unwrap();
        // Every roster entry reached the file, matched as a WHOLE line -- the
        // substring form this function's own comment warns about would accept
        // `.mcp.json.bak` as covering `.mcp.json`.
        for pat in MANAGED_REPO_EXCLUDES {
            assert!(
                exclude.lines().any(|l| l.trim() == *pat),
                "roster entry {pat:?} missing from .git/info/exclude"
            );
        }

        // Idempotent: a second pass changes nothing (no duplicate lines/marker).
        let first = exclude;
        ensure_repo_info_exclude(&dir);
        let second =
            std::fs::read_to_string(dir.join(".git").join("info").join("exclude")).unwrap();
        assert_eq!(first, second, "second call must be a no-op");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A `.git/info/exclude` that is not UTF-8 is left byte-identical: the heal
    /// used to read it with `read_to_string(..).unwrap_or_default()` and then
    /// rewrite it from an EMPTY string, deleting every operator line.
    #[test]
    fn ensure_repo_info_exclude_leaves_a_non_utf8_file_byte_identical() {
        let dir = tempfile::tempdir().expect("tempdir");
        let info = dir.path().join(".git").join("info");
        std::fs::create_dir_all(&info).unwrap();
        let before = b"operator-line\n\xff not utf-8\n".to_vec();
        std::fs::write(info.join("exclude"), &before).unwrap();

        ensure_repo_info_exclude(dir.path());

        assert_eq!(std::fs::read(info.join("exclude")).unwrap(), before);
    }

    #[test]
    fn ensure_repo_info_exclude_skips_linked_worktree() {
        // A dir whose `.git` is a FILE (linked-worktree shape) is skipped so we
        // never write into a shared/foreign git dir.
        let dir = std::env::temp_dir().join(format!(
            "fleet-exclude-wt-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".git"), "gitdir: /somewhere/else").unwrap();
        ensure_repo_info_exclude(&dir); // must not panic
        assert!(!dir.join(".git").join("info").join("exclude").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A parked-on-squash-merged-branch fixture: a bare origin whose `main`
    /// advanced past the merge while the work tree sits clean on `feat/x`.
    /// Returns `(tempdir, work_path, feat_head_sha)`.
    fn parked_fixture(name: &str) -> (std::path::PathBuf, std::path::PathBuf, String) {
        let base = std::env::temp_dir().join(format!(
            "chkguard-restore-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let origin = base.join("origin.git");
        let work = base.join("work");
        std::fs::create_dir_all(&origin).unwrap();
        tgit(&base, &["init", "--bare", "-b", "main", "origin.git"]);
        std::fs::create_dir_all(&work).unwrap();
        tgit(
            &base,
            &["clone", origin.to_str().unwrap(), work.to_str().unwrap()],
        );
        std::fs::write(work.join("a.txt"), "a").unwrap();
        tgit(&work, &["add", "."]);
        tgit(&work, &["commit", "-m", "A"]);
        tgit(&work, &["push", "origin", "HEAD:main"]);
        // Feature branch with one commit (the PR head).
        tgit(&work, &["switch", "-c", "feat/x"]);
        std::fs::write(work.join("b.txt"), "b").unwrap();
        tgit(&work, &["add", "."]);
        tgit(&work, &["commit", "-m", "B"]);
        let feat_head = tgit(&work, &["rev-parse", "HEAD"]);
        // Simulate the squash-merge landing on origin/main (content of B as a
        // single new commit C), pushed from a scratch clone so the work tree
        // stays parked on feat/x with a stale origin/main ref.
        let scratch = base.join("scratch");
        tgit(
            &base,
            &["clone", origin.to_str().unwrap(), scratch.to_str().unwrap()],
        );
        std::fs::write(scratch.join("b.txt"), "b").unwrap();
        tgit(&scratch, &["add", "."]);
        tgit(&scratch, &["commit", "-m", "C (squash of feat/x)"]);
        tgit(&scratch, &["push", "origin", "HEAD:main"]);
        (base, work, feat_head)
    }

    fn restore_params(feat_head: &str) -> RestoreParams {
        RestoreParams {
            parked_branch: "feat/x".to_string(),
            expected_head_sha: feat_head.to_string(),
            pr_number: Some(42),
        }
    }

    #[test]
    fn restore_default_happy_path_switches_ffs_and_deletes_branch() {
        let (base, work, feat_head) = parked_fixture("happy");
        let out = apply_restore_default_blocking(
            &work,
            work.to_str().unwrap(),
            "main",
            &restore_params(&feat_head),
        );
        assert_eq!(
            out.chosen_option, "restored",
            "reasoning: {}",
            out.reasoning
        );
        // On main, fast-forwarded to the squash-merge commit.
        assert_eq!(tgit(&work, &["symbolic-ref", "--short", "HEAD"]), "main");
        assert_eq!(
            tgit(&work, &["rev-parse", "HEAD"]),
            tgit(&work, &["rev-parse", "origin/main"])
        );
        // Parked branch safe-deleted (-D: squash-merged tips never pass -d).
        let branches = tgit(&work, &["branch", "--list", "feat/x"]);
        assert!(
            branches.is_empty(),
            "feat/x must be deleted, got {branches:?}"
        );
        // The squashed content is present.
        assert!(work.join("b.txt").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_default_refuses_on_head_sha_mismatch() {
        // The 4/26 calibration shape: local head != merged PR head (e.g. a
        // commit landed on the parked branch after the PR merged).
        let (base, work, _feat_head) = parked_fixture("shamismatch");
        let p = restore_params("0000000000000000000000000000000000000000");
        let out = apply_restore_default_blocking(&work, work.to_str().unwrap(), "main", &p);
        assert_eq!(out.chosen_option, "restore_skipped_recheck");
        // Untouched: still parked on feat/x.
        assert_eq!(tgit(&work, &["symbolic-ref", "--short", "HEAD"]), "feat/x");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_default_refuses_dirty_tree() {
        let (base, work, feat_head) = parked_fixture("dirty");
        std::fs::write(work.join("wip.txt"), "uncommitted").unwrap();
        let out = apply_restore_default_blocking(
            &work,
            work.to_str().unwrap(),
            "main",
            &restore_params(&feat_head),
        );
        assert_eq!(out.chosen_option, "restore_skipped_recheck");
        assert_eq!(tgit(&work, &["symbolic-ref", "--short", "HEAD"]), "feat/x");
        assert!(work.join("wip.txt").exists(), "WIP must never be touched");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_default_refuses_branch_moved_since_verdict() {
        let (base, work, feat_head) = parked_fixture("moved");
        tgit(&work, &["switch", "-c", "other-branch"]);
        let out = apply_restore_default_blocking(
            &work,
            work.to_str().unwrap(),
            "main",
            &restore_params(&feat_head),
        );
        assert_eq!(out.chosen_option, "restore_skipped_recheck");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_default_refuses_non_primary_checkout() {
        // A linked worktree's `.git` is a FILE — restore must refuse before
        // any git call (branch switches there collide with the primary).
        let base = std::env::temp_dir().join(format!(
            "chkguard-restore-wt-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join(".git"), "gitdir: ../somewhere/.git/worktrees/x").unwrap();
        let p = restore_params("abc");
        let out = apply_restore_default_blocking(&base, base.to_str().unwrap(), "main", &p);
        assert_eq!(out.chosen_option, "restore_skipped_recheck");
        assert!(out.reasoning.contains("not a primary checkout"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Phase 2 unknown-tenant warn-once dedupe: across N successive
    /// invocations the gate must return `true` exactly once (the first
    /// caller) and `false` thereafter. We assert on the atomic gate rather
    /// than the `warn!` side effect for determinism. Reset the flag first so
    /// the test is independent of any earlier in-process call.
    #[test]
    fn unknown_tenant_warn_fires_exactly_once() {
        UNKNOWN_TENANT_WARNED.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut fired = 0usize;
        for _ in 0..5 {
            if should_warn_unknown_tenant() {
                fired += 1;
            }
        }
        assert_eq!(
            fired, 1,
            "expected the warn gate to open exactly once across 5 calls"
        );
        // Reset so we don't leak state into other tests sharing the process.
        UNKNOWN_TENANT_WARNED.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// A cgroup v2 fixture. An empty `high` / `max` string leaves that file
    /// ABSENT, so a slice missing one (or both) bound files can be built.
    fn cgroup_fixture(slices: &[(&str, &str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("cgroup.controllers"), "memory cpu\n").unwrap();
        for (name, high, max) in slices {
            let p = dir.path().join(name);
            std::fs::create_dir_all(&p).unwrap();
            if !high.is_empty() {
                std::fs::write(p.join("memory.high"), format!("{high}\n")).unwrap();
            }
            if !max.is_empty() {
                std::fs::write(p.join("memory.max"), format!("{max}\n")).unwrap();
            }
        }
        dir
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn ci_reservation_edge_cases() {
        // memory.high file absent, memory.max numeric: max answers.
        let d = cgroup_fixture(&[
            ("ci.slice", "max", "max"),
            ("ci.slice/ci-a.slice", "", &(10 * GIB).to_string()),
        ]);
        assert_eq!(
            ci_reservation_from_root(d.path()),
            CiReservation::Bounded(10)
        );
        // A child slice with no memory files at all is unbounded: unknown.
        let d = cgroup_fixture(&[("ci.slice", "max", "max"), ("ci.slice/ci-a.slice", "", "")]);
        assert_eq!(ci_reservation_from_root(d.path()), CiReservation::Unbounded);
        // A parent bound tighter than its children's sum caps it.
        let d = cgroup_fixture(&[
            ("ci.slice", &(50 * GIB).to_string(), "max"),
            ("ci.slice/ci-a.slice", &(40 * GIB).to_string(), "max"),
            ("ci.slice/ci-b.slice", &(40 * GIB).to_string(), "max"),
        ]);
        assert_eq!(
            ci_reservation_from_root(d.path()),
            CiReservation::Bounded(50)
        );
        // A bounded parent covers an unbounded child.
        let d = cgroup_fixture(&[
            ("ci.slice", &(64 * GIB).to_string(), "max"),
            ("ci.slice/ci-a.slice", "max", "max"),
        ]);
        assert_eq!(
            ci_reservation_from_root(d.path()),
            CiReservation::Bounded(64)
        );
        // ci.slice with no children: its own bound, else UNKNOWN (never zero).
        let d = cgroup_fixture(&[("ci.slice", "max", &(8 * GIB).to_string())]);
        assert_eq!(
            ci_reservation_from_root(d.path()),
            CiReservation::Bounded(8)
        );
        let d = cgroup_fixture(&[("ci.slice", "max", "max")]);
        assert_eq!(ci_reservation_from_root(d.path()), CiReservation::Unbounded);
        // One byte over a GiB rounds up.
        let d = cgroup_fixture(&[
            ("ci.slice", "max", "max"),
            ("ci.slice/ci-a.slice", &(GIB + 1).to_string(), "max"),
        ]);
        assert_eq!(
            ci_reservation_from_root(d.path()),
            CiReservation::Bounded(2)
        );
    }

    #[test]
    fn a_ci_node_with_no_cgroup_publishes_its_job_slots_times_16() {
        let ci = ci_settings(true, 2);
        let json = serde_json::to_value(build_budget_request(
            "test-host",
            MachineRole::Agent,
            Resources {
                cpu_cores: 16,
                memory_gb: 64,
                disk_total_gb: 1000,
            },
            0,
            &ci,
            test_host(),
            12,
            CiReservation::NoCgroup,
        ))
        .unwrap();
        let jobs = json["max_concurrent_ci_jobs"].as_i64().expect("ci jobs");
        assert_eq!(json["ci_reserved_gib"].as_i64(), Some(jobs * 16));
    }

    /// Plan 2026-11-05 Phase 7: an unset capacity ADVERTISES the suggestion it
    /// is handed (the capacity model's answer), but the reservation published
    /// for a host with no cgroup — which the plan makes a model input — is sized from
    /// the static partition, so a loaded box's falling model total cannot
    /// shrink its reservation and raise its agent cap.
    #[test]
    fn the_reservation_is_the_static_partition_not_the_models_answer() {
        let mut ci = ci_settings(true, 0);
        ci.max_concurrent_builds = None;
        let mk = |suggested| {
            serde_json::to_value(build_budget_request(
                "test-host",
                MachineRole::Agent,
                Resources {
                    cpu_cores: 16,
                    memory_gb: 64,
                    disk_total_gb: 1000,
                },
                0,
                &ci,
                test_host(),
                suggested,
                CiReservation::NoCgroup,
            ))
            .unwrap()
        };
        let busy = mk(1);
        let idle = mk(12);
        assert_eq!(busy["max_concurrent_ci_jobs"].as_i64(), Some(1));
        assert_eq!(idle["max_concurrent_ci_jobs"].as_i64(), Some(12));
        // 48c/368 GiB's static partition is 12 slots: 12 × 16 GiB either way.
        assert_eq!(busy["ci_reserved_gib"].as_i64(), Some(192));
        assert_eq!(
            busy["ci_reserved_gib"], idle["ci_reserved_gib"],
            "the reservation coord derives the agent cap from must not move with the model's answer"
        );
    }

    /// nawa's tree as read 2026-11-04: `ci-runners.slice` high 230.4 GiB,
    /// `ci-winvm.slice` high `max` / max 96 GiB -> 327 GiB (rounded up).
    #[test]
    fn ci_reservation_sums_each_slice_high_else_max() {
        let d = cgroup_fixture(&[
            ("ci.slice", "max", "max"),
            ("ci.slice/ci-runners.slice", "247389487104", "274877906944"),
            ("ci.slice/ci-winvm.slice", "max", "103079215104"),
        ]);
        assert_eq!(
            ci_reservation_from_root(d.path()),
            CiReservation::Bounded(327)
        );
    }

    #[test]
    fn an_unbounded_ci_slice_is_unknown_and_omitted() {
        let d = cgroup_fixture(&[
            ("ci.slice", "max", "max"),
            ("ci.slice/ci-runners.slice", "247389487104", "max"),
            ("ci.slice/ci-other.slice", "max", "max"),
        ]);
        assert_eq!(ci_reservation_from_root(d.path()), CiReservation::Unbounded);
        assert_eq!(published_ci_reserved_gib(CiReservation::Unbounded, 4), None);
    }

    #[test]
    fn no_ci_slice_is_zero_and_no_cgroup_falls_back_to_ci_jobs() {
        let d = cgroup_fixture(&[]);
        assert_eq!(
            ci_reservation_from_root(d.path()),
            CiReservation::Bounded(0)
        );
        let bare = tempfile::tempdir().unwrap();
        assert_eq!(
            ci_reservation_from_root(bare.path()),
            CiReservation::NoCgroup
        );
        assert_eq!(
            published_ci_reserved_gib(CiReservation::NoCgroup, 2),
            Some(32)
        );
        assert_eq!(
            published_ci_reserved_gib(CiReservation::NoCgroup, 0),
            Some(0)
        );
    }

    #[test]
    fn budget_payload_omits_an_unknown_ci_reservation() {
        let ci = ci_settings(false, 2);
        let mk = |r| {
            serde_json::to_value(build_budget_request(
                "test-host",
                MachineRole::Agent,
                Resources {
                    cpu_cores: 128,
                    memory_gb: 503,
                    disk_total_gb: 1000,
                },
                0,
                &ci,
                test_host(),
                12,
                r,
            ))
            .unwrap()
        };
        let known = mk(CiReservation::Bounded(327));
        assert_eq!(known["ci_reserved_gib"].as_i64(), Some(327));
        assert!(known.get("max_concurrent_agents").is_none());
        assert!(mk(CiReservation::Unbounded)
            .get("ci_reserved_gib")
            .is_none());
    }

    #[test]
    fn detect_resources_returns_non_zero_on_dev_host() {
        // Smoke test: we shouldn't be able to run any CI without at
        // least 1 core, 1 GiB RAM, and 1 GiB disk. If this fails the
        // sysinfo / available_parallelism path is broken.
        let r = detect_resources();
        assert!(
            r.cpu_cores >= 1,
            "expected ≥1 cpu_core, got {}",
            r.cpu_cores
        );
        assert!(r.memory_gb >= 1, "expected ≥1 GiB RAM, got {}", r.memory_gb);
        assert!(
            r.disk_total_gb >= 1,
            "expected ≥1 GiB disk, got {}",
            r.disk_total_gb
        );
    }

    // ---- PR Merge Orchestrator Phase 8 D8.0 — claude probe -----------

    /// `error_chain` must surface every nested `source()` — the whole
    /// point is recovering the connect/DNS/TLS detail that `Display` on
    /// the outermost error hides. (NB: `io::Error::new(kind, payload)`
    /// does NOT expose the payload via `source()` — it forwards the
    /// payload's own source — so the fixture needs a real wrapper type.)
    #[test]
    fn error_chain_walks_sources() {
        #[derive(Debug)]
        struct Outer(std::io::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "error sending request")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let outer = Outer(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "os error 10061",
        ));
        let rendered = error_chain(&outer);
        assert_eq!(
            rendered, "error sending request: os error 10061",
            "full source chain must be rendered"
        );
    }

    /// Smoke: the probe never panics; whether `claude` is on PATH varies
    /// per host so we only assert the function returns a `bool`. This
    /// also exercises the cache-fill path (first call) + cache-hit path
    /// (second call) without spawning twice.
    ///
    /// Runs inside an [`crate::test_env::IsolatedAmbient`]: an npm-installed
    /// `claude` is a `node` image, so its `--version` child is a JS-runtime
    /// candidate to the registry read behind `PaneLook::take_fresh`, which
    /// sweeps that pid's inherited `CLAUDE_CONFIG_DIR`
    /// (`session::npm_claude_fixture`). `PATH` is untouched, so the sandbox
    /// changes which `claude` the probe finds only for a launcher that
    /// resolves its target through `HOME` (a version-manager shim) — and this
    /// test asserts cache stability, not the answer.
    #[test]
    fn claude_code_probe_smoke() {
        let _ambient = crate::test_env::isolated_ambient();
        // Clear any inherited cache state from earlier tests in the
        // same process.
        if let Ok(mut g) = CLAUDE_PROBE_CACHE.lock() {
            *g = None;
        }
        let first = claude_code_probe();
        let second = claude_code_probe();
        // Cache invariant — two back-to-back calls must agree.
        assert_eq!(
            first, second,
            "claude_code_probe must be cache-stable across consecutive calls"
        );
    }

    /// The heartbeat payload's `claude_code_available` field is
    /// `#[serde(skip_serializing_if = "is_false")]` so devices without
    /// claude installed continue to serialize the same wire shape as
    /// pre-Phase-8 (no regression for the long-tail of fleet hosts).
    /// Devices WITH claude flip the field to `true` and it appears on
    /// the wire.
    #[test]
    fn heartbeat_payload_omits_false_claude_field() {
        let p = HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "test".into(),
            claude_code_available: false,
            tenant_id: uuid::Uuid::nil(),
            tenant_ids: vec![uuid::Uuid::nil()],
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha: None,
            main_sha: None,
            commits_behind: None,
            github_user_budget: None,
            app_runtime_starved: None,
            ..Default::default()
        };
        let body = serde_json::to_value(&p).unwrap();
        assert!(
            body.get("claude_code_available").is_none(),
            "false value should be omitted from heartbeat wire"
        );
    }

    /// Plan 2026-10-30-…, Phase 4: the user-bucket block rides the register
    /// body under coord's key, snake_case inside, and is ABSENT (not `null`)
    /// when there is nothing honest to report.
    #[test]
    fn heartbeat_payload_carries_the_github_user_budget_block_only_when_present() {
        let payload = |github_user_budget| HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "test".into(),
            claude_code_available: false,
            tenant_id: uuid::Uuid::nil(),
            tenant_ids: vec![uuid::Uuid::nil()],
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha: None,
            main_sha: None,
            commits_behind: None,
            github_user_budget,
            app_runtime_starved: None,
            ..Default::default()
        };
        let absent = serde_json::to_value(payload(None)).unwrap();
        assert!(
            absent.get("github_user_budget").is_none(),
            "no reading/login ⇒ the key is omitted, never null or a guess"
        );

        let report = crate::github_budget::UserBudgetReport {
            login: "jspinak".into(),
            limit: 5000,
            remaining: 4100,
            used: Some(900),
            reset_at_unix: 1_763_560_000,
            resource: "core".into(),
            charged_by_consumer: [("session_pr_reconciler".to_string(), 4350_u64)]
                .into_iter()
                .collect(),
            process_started_at_unix: Some(1_763_500_000),
        };
        let body = serde_json::to_value(payload(Some(report))).unwrap();
        assert_eq!(
            body["github_user_budget"],
            serde_json::json!({
                "login": "jspinak",
                "limit": 5000,
                "remaining": 4100,
                "used": 900,
                "reset_at_unix": 1_763_560_000_i64,
                "resource": "core",
                "charged_by_consumer": {"session_pr_reconciler": 4350},
                "process_started_at_unix": 1_763_500_000_i64,
            })
        );
    }

    #[test]
    fn heartbeat_payload_includes_true_claude_field() {
        let p = HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "test".into(),
            claude_code_available: true,
            tenant_id: uuid::Uuid::nil(),
            tenant_ids: vec![uuid::Uuid::nil()],
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha: None,
            main_sha: None,
            commits_behind: None,
            github_user_budget: None,
            app_runtime_starved: None,
            ..Default::default()
        };
        let body = serde_json::to_value(&p).unwrap();
        assert_eq!(
            body.get("claude_code_available").and_then(|v| v.as_bool()),
            Some(true),
            "true value must appear on the heartbeat wire"
        );
    }

    /// `tenant_id` is REQUIRED by coord — `post_device_register` rejects
    /// with `400 tenant_id_required` if the field is absent. Pin that the
    /// serialized wire shape includes the field as a UUID string.
    /// Phase 2 of the default-tenant-propagation plan.
    #[test]
    fn heartbeat_payload_serializes_with_tenant_id() {
        let tenant = uuid::Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        let p = HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "test".into(),
            claude_code_available: true,
            tenant_id: tenant,
            tenant_ids: vec![tenant],
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha: None,
            main_sha: None,
            commits_behind: None,
            github_user_budget: None,
            app_runtime_starved: None,
            ..Default::default()
        };
        let body = serde_json::to_value(&p).unwrap();
        assert_eq!(
            body.get("tenant_id").and_then(|v| v.as_str()),
            Some("11111111-2222-3333-4444-555555555555"),
            "tenant_id must serialize as a UUID string on the heartbeat wire"
        );
    }

    /// Regression guard against future refactors that drop
    /// `claude_code_available` when extending `HeartbeatPayload`. PR #216
    /// shipped this field; the auditor spawn path depends on it.
    #[test]
    fn heartbeat_payload_still_includes_claude_code_available() {
        let p = HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "test".into(),
            claude_code_available: true,
            tenant_id: uuid::Uuid::nil(),
            tenant_ids: vec![uuid::Uuid::nil()],
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha: None,
            main_sha: None,
            commits_behind: None,
            github_user_budget: None,
            app_runtime_starved: None,
            ..Default::default()
        };
        let body = serde_json::to_value(&p).unwrap();
        assert_eq!(
            body.get("claude_code_available").and_then(|v| v.as_bool()),
            Some(true),
            "claude_code_available must remain on the heartbeat wire (PR #216 shape)"
        );
    }

    /// Capture-backend telemetry (plan 2026-06-07-fleet-capture-backend-
    /// telemetry.md D1): the two counters always serialize (even at 0, the
    /// honest "no captures yet" baseline) so coord can straight-write them;
    /// `last_capture_fallback_at` is omitted when `None` (skip_serializing_if)
    /// so coord COALESCE-preserves the last observed fallback. Coord ingest
    /// tolerates absent fields via COALESCE for legacy compatibility.
    #[test]
    fn heartbeat_payload_serializes_capture_backend_counters() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-06-07T12:34:56Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let p = HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "test".into(),
            claude_code_available: false,
            tenant_id: uuid::Uuid::nil(),
            tenant_ids: vec![uuid::Uuid::nil()],
            capture_preview_count: 7,
            monitor_crop_count: 3,
            last_capture_fallback_at: Some(at),
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha: None,
            main_sha: None,
            commits_behind: None,
            github_user_budget: None,
            app_runtime_starved: None,
            ..Default::default()
        };
        let body = serde_json::to_value(&p).unwrap();
        assert_eq!(
            body.get("capture_preview_count").and_then(|v| v.as_u64()),
            Some(7),
            "capture_preview_count must ride the heartbeat wire"
        );
        assert_eq!(
            body.get("monitor_crop_count").and_then(|v| v.as_u64()),
            Some(3),
            "monitor_crop_count must ride the heartbeat wire"
        );
        assert!(
            body.get("last_capture_fallback_at")
                .and_then(|v| v.as_str())
                .is_some(),
            "last_capture_fallback_at must serialize when present"
        );

        // Absent fallback timestamp is omitted (COALESCE-preserve coord-side);
        // counters still present at 0.
        let p0 = HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "test".into(),
            claude_code_available: false,
            tenant_id: uuid::Uuid::nil(),
            tenant_ids: vec![uuid::Uuid::nil()],
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha: None,
            main_sha: None,
            commits_behind: None,
            github_user_budget: None,
            app_runtime_starved: None,
            ..Default::default()
        };
        let body0 = serde_json::to_value(&p0).unwrap();
        assert!(
            body0.get("last_capture_fallback_at").is_none(),
            "absent last_capture_fallback_at must be omitted from the wire"
        );
        assert_eq!(
            body0.get("capture_preview_count").and_then(|v| v.as_u64()),
            Some(0),
            "capture_preview_count must serialize even at 0 (honest baseline)"
        );
        assert_eq!(
            body0.get("monitor_crop_count").and_then(|v| v.as_u64()),
            Some(0),
            "monitor_crop_count must serialize even at 0 (honest baseline)"
        );
    }

    /// The soft-heal write-back depends on extracting the authoritative
    /// `tenant_id` from coord's `DeviceStateRow` response. Verify the pure
    /// parse: a real response shape yields the UUID; junk / missing /
    /// non-UUID values yield `None` (caller treats as "nothing to heal").
    #[test]
    fn response_tenant_id_extracts_from_device_state_row() {
        // Minimal DeviceStateRow-shaped body (coord serializes more fields,
        // but the heal only reads tenant_id).
        let body = r#"{
            "device_id": "00000000-0000-0000-0000-000000000001",
            "hostname": "spaceship",
            "state": "healthy",
            "last_seen_at": "2026-05-30T00:00:00Z",
            "tenant_id": "c231d9da-1111-2222-3333-444455556666"
        }"#;
        assert_eq!(
            response_tenant_id(body),
            uuid::Uuid::parse_str("c231d9da-1111-2222-3333-444455556666").ok(),
            "valid response tenant_id must parse"
        );

        assert_eq!(response_tenant_id("not json"), None, "non-JSON → None");
        assert_eq!(
            response_tenant_id(r#"{"hostname":"x"}"#),
            None,
            "missing tenant_id → None"
        );
        assert_eq!(
            response_tenant_id(r#"{"tenant_id":"not-a-uuid"}"#),
            None,
            "non-UUID tenant_id → None"
        );
    }

    /// Phase 8a wire shape: the register heartbeat carries the whole
    /// binding set as `tenant_ids` alongside the legacy single
    /// `tenant_id` (today's coord ignores the new field — its
    /// `DeviceRegisterRequest` has no `deny_unknown_fields`).
    #[test]
    fn heartbeat_payload_serializes_binding_set() {
        let a = uuid::Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
        let b = uuid::Uuid::parse_str("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb").unwrap();
        let p = HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "test".into(),
            claude_code_available: false,
            tenant_id: a,
            tenant_ids: vec![a, b],
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha: None,
            main_sha: None,
            commits_behind: None,
            github_user_budget: None,
            app_runtime_starved: None,
            ..Default::default()
        };
        let body = serde_json::to_value(&p).unwrap();
        assert_eq!(
            body.get("tenant_id").and_then(|v| v.as_str()),
            Some(a.to_string().as_str()),
            "legacy single tenant_id (the DEFAULT binding) must stay on the wire"
        );
        let ids: Vec<String> = body
            .get("tenant_ids")
            .and_then(|v| v.as_array())
            .expect("tenant_ids array on the wire")
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        assert_eq!(ids, vec![a.to_string(), b.to_string()]);
    }

    /// Served-code observability (plan 2026-07-20-coord-runner-served-sha-
    /// observability-and-gate). When present, `git_sha` / `main_sha` /
    /// `commits_behind` ride the heartbeat wire so coord can straight-write
    /// `coord.devices.served_git_sha` / `served_main_sha` /
    /// `served_commits_behind`. A `"unknown"`-fallback build sends NO
    /// `git_sha` (the None/skip path), so a repo-less source-tarball build
    /// never poisons the column with a junk SHA.
    #[test]
    fn heartbeat_payload_serializes_served_sha_and_drift() {
        let p = HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "test".into(),
            claude_code_available: false,
            tenant_id: uuid::Uuid::nil(),
            tenant_ids: vec![uuid::Uuid::nil()],
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha: Some("dc7aa9c5aaaa"),
            main_sha: Some("dc7aa9c5aaaabbbbccccddddeeeeffff00001111".into()),
            commits_behind: Some(4),
            github_user_budget: None,
            app_runtime_starved: None,
            ..Default::default()
        };
        let body = serde_json::to_value(&p).unwrap();
        assert_eq!(
            body.get("git_sha").and_then(|v| v.as_str()),
            Some("dc7aa9c5aaaa"),
            "git_sha must ride the heartbeat wire when present"
        );
        assert_eq!(
            body.get("main_sha").and_then(|v| v.as_str()),
            Some("dc7aa9c5aaaabbbbccccddddeeeeffff00001111"),
            "main_sha must ride the heartbeat wire when present"
        );
        assert_eq!(
            body.get("commits_behind").and_then(|v| v.as_u64()),
            Some(4),
            "commits_behind must ride the heartbeat wire when present"
        );
    }

    /// The `"unknown"` build.rs fallback resolves to `git_sha: None` at the
    /// construction site, which `skip_serializing_if = "Option::is_none"`
    /// omits — a source-tarball build with no git must send NO `git_sha`
    /// key (never the literal string `"unknown"`). Same omission holds for
    /// the drift fields before the first periodic check.
    #[test]
    fn heartbeat_payload_omits_unknown_served_sha_and_absent_drift() {
        // Mirror the production resolution: env!("QONTINUI_GIT_SHA") ==
        // "unknown" collapses to None before construction.
        let git_sha = {
            let s = "unknown";
            if s == "unknown" {
                None
            } else {
                Some(s)
            }
        };
        let p = HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "test".into(),
            claude_code_available: false,
            tenant_id: uuid::Uuid::nil(),
            tenant_ids: vec![uuid::Uuid::nil()],
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities: Vec::new(),
            ci_runner_labels: Vec::new(),
            git_sha,
            main_sha: None,
            commits_behind: None,
            github_user_budget: None,
            app_runtime_starved: None,
            ..Default::default()
        };
        let body = serde_json::to_value(&p).unwrap();
        assert!(
            body.get("git_sha").is_none(),
            "an 'unknown' embedded SHA must be omitted from the wire, got {body}"
        );
        assert!(
            body.get("main_sha").is_none(),
            "absent main_sha (no drift check yet) must be omitted, got {body}"
        );
        assert!(
            body.get("commits_behind").is_none(),
            "absent commits_behind (no drift check yet) must be omitted, got {body}"
        );
    }

    // ---- behind_default_count (stale-primary-checkout guard, Phase 1c) ----

    /// The gating helper: `behind_default_count` is only meaningful when
    /// parked on a non-default named branch. On the default branch
    /// `behind_count` already covers the distance, and detached/empty
    /// branch states can't name a comparison branch.
    #[test]
    fn behind_default_compare_branch_only_on_nondefault_named_branch() {
        // Non-default named branch → compare against the default.
        assert_eq!(
            behind_default_compare_branch("chkguard/foo", "main"),
            Some("main"),
            "a feature branch must compare against origin/<default>"
        );
        // On the default branch → None (behind_count already covers it).
        assert_eq!(
            behind_default_compare_branch("main", "main"),
            None,
            "on the default branch there's nothing extra to compute"
        );
        // Detached HEAD → None (no meaningful comparison branch).
        assert_eq!(
            behind_default_compare_branch("(detached)", "main"),
            None,
            "detached HEAD has no comparison branch"
        );
        // Empty branch (defensive) → None.
        assert_eq!(
            behind_default_compare_branch("", "main"),
            None,
            "empty branch name has no comparison branch"
        );
        // Non-`main` default is honored.
        assert_eq!(
            behind_default_compare_branch("topic", "develop"),
            Some("develop"),
            "the configured default branch is what we compare against"
        );
    }

    /// `behind_default_count` is `#[serde(skip_serializing_if = Option::is_none)]`
    /// so the default-branch case (where it's `None`) keeps the same wire
    /// shape as before this field existed — no regression for coord ingest.
    #[test]
    fn tree_payload_omits_none_behind_default_count() {
        let p = TreeStatePayload {
            device_id: uuid::Uuid::nil(),
            repo: "qontinui-runner".into(),
            branch: "main".into(),
            head_sha: "deadbeef".into(),
            dirty: false,
            dirty_files: None,
            last_edit_at: None,
            behind_count: Some(0),
            head_detached: Some(false),
            untracked_count: Some(0),
            local_ahead: Some(0),
            behind_default_count: None,
            dirty_total: None,
            tenant_id: None,
            app_id: None,
        };
        let body = serde_json::to_value(&p).unwrap();
        assert!(
            body.get("behind_default_count").is_none(),
            "None behind_default_count must be omitted from the upsert wire"
        );
    }

    /// When set (the stale-feature-branch case), `behind_default_count`
    /// appears on the wire as a number so coord's watcher can consume it.
    #[test]
    fn tree_payload_serializes_behind_default_count() {
        let p = TreeStatePayload {
            device_id: uuid::Uuid::nil(),
            repo: "qontinui-runner".into(),
            branch: "chkguard/stale".into(),
            head_sha: "deadbeef".into(),
            dirty: false,
            dirty_files: None,
            last_edit_at: None,
            behind_count: Some(0),
            head_detached: Some(false),
            untracked_count: Some(0),
            local_ahead: Some(0),
            behind_default_count: Some(42),
            dirty_total: None,
            tenant_id: None,
            app_id: None,
        };
        let body = serde_json::to_value(&p).unwrap();
        assert_eq!(
            body.get("behind_default_count").and_then(|v| v.as_i64()),
            Some(42),
            "a set behind_default_count must appear on the upsert wire"
        );
        // Phase 8b item 7 — a None tenant_id is omitted (pre-8b wire shape
        // preserved for unpaired runners)…
        assert!(
            body.get("tenant_id").is_none(),
            "None tenant_id must be omitted from the upsert wire"
        );
    }

    /// Phase 8b item 7 — the tree upsert goes EXPLICIT: a resolved default
    /// binding appears as `tenant_id` on the wire.
    #[test]
    fn tree_payload_serializes_explicit_tenant_id() {
        let t = uuid::Uuid::from_bytes([0x5A; 16]);
        let p = TreeStatePayload {
            device_id: uuid::Uuid::nil(),
            repo: "qontinui-runner".into(),
            branch: "main".into(),
            head_sha: "deadbeef".into(),
            dirty: false,
            dirty_files: None,
            last_edit_at: None,
            behind_count: Some(0),
            head_detached: Some(false),
            untracked_count: Some(0),
            local_ahead: Some(0),
            behind_default_count: None,
            dirty_total: None,
            tenant_id: Some(t),
            app_id: None,
        };
        let body = serde_json::to_value(&p).unwrap();
        assert_eq!(
            body.get("tenant_id").and_then(|v| v.as_str()),
            Some(t.to_string().as_str()),
            "an explicit tenant_id must appear on the upsert wire"
        );
    }

    // ── CI-node heartbeat advertisement (runner-as-CI-node Phase 0) ──

    fn heartbeat_payload_with_ci(
        capabilities: Vec<String>,
        ci_runner_labels: Vec<String>,
    ) -> HeartbeatPayload {
        HeartbeatPayload {
            device_id: uuid::Uuid::nil(),
            hostname: "host".into(),
            claude_code_available: false,
            tenant_id: uuid::Uuid::nil(),
            tenant_ids: vec![uuid::Uuid::nil()],
            capture_preview_count: 0,
            monitor_crop_count: 0,
            last_capture_fallback_at: None,
            capabilities,
            ci_runner_labels,
            git_sha: None,
            main_sha: None,
            commits_behind: None,
            github_user_budget: None,
            app_runtime_starved: None,
            ..Default::default()
        }
    }

    /// WIRE-SHAPE GUARD, and the half that makes a capability RETRACTABLE
    /// (plan `2026-09-01-gate-continuation-dispatch-is-capability-blind`,
    /// Phase 3).
    ///
    /// `capabilities` is AUTHORITATIVE, so an empty set must be SENT as `[]`,
    /// not omitted. This assertion is deliberately the inverse of the one it
    /// replaces (`"capabilities must be omitted when empty"`): under coord's
    /// old `COALESCE($7::jsonb, coord.devices.capabilities)` upsert, an
    /// omitted field PRESERVED the stored value, so a capability advertised
    /// once was never withdrawn. Coord's matching change is
    /// `capabilities = EXCLUDED.capabilities`, and the two are each unsound
    /// alone — they land together.
    ///
    /// `ci_runner_labels` keeps its omission-when-empty: it is consumed only
    /// alongside a live `ci_node` capability, which is now itself retractable,
    /// so a stale label set cannot be reached by any CI filter.
    #[test]
    fn heartbeat_always_sends_capabilities_but_omits_empty_ci_labels() {
        // Assembled, not hand-built: CI-node mode OFF with a populated
        // allowlist must still put `[]` on the wire — no `ci_node`, and no
        // `ci_repo:` token either.
        let caps = build_device_capabilities(false, &["qontinui/qontinui-runner".to_string()], &[]);
        let body = serde_json::to_value(heartbeat_payload_with_ci(caps, Vec::new())).unwrap();
        assert_eq!(
            body.get("capabilities"),
            Some(&serde_json::json!([])),
            "capabilities must be sent as [] when empty (authoritative, not \
             additive — an omitted field is COALESCE'd into 'keep what you \
             had' coord-side), got {body}"
        );
        assert!(
            body.get("ci_runner_labels").is_none(),
            "ci_runner_labels must be omitted when empty, got {body}"
        );
    }

    /// Plan 2026-10-13-coord-expedited-land-lever-for-agents Phase 3b: the
    /// review capability is advertised only when the skill is served AND the
    /// heartbeat's bearer is a live device JWT — each half alone is not enough,
    /// so a device that cannot post a verdict is never dispatched a review.
    #[test]
    fn expedite_review_capability_needs_served_skill_and_live_jwt() {
        assert_eq!(
            skill_capabilities(true, true),
            vec![EXPEDITE_REVIEW_CAPABILITY.to_string()]
        );
        assert!(skill_capabilities(true, false).is_empty(), "no live JWT");
        assert!(
            skill_capabilities(false, true).is_empty(),
            "skill not served"
        );
        assert!(skill_capabilities(false, false).is_empty());
        assert_eq!(EXPEDITE_REVIEW_CAPABILITY, "skill:expedite-review");
    }

    /// The heartbeat asks the served corpus about exactly `expedite-review`.
    #[test]
    fn skill_capability_tokens_look_up_the_expedite_review_skill() {
        let asked = std::cell::RefCell::new(Vec::new());
        let served = |name: &str| {
            asked.borrow_mut().push(name.to_string());
            name == "expedite-review"
        };
        assert_eq!(
            skill_capability_tokens(served, true),
            vec![EXPEDITE_REVIEW_CAPABILITY.to_string()]
        );
        assert_eq!(asked.borrow().as_slice(), ["expedite-review".to_string()]);
        assert!(skill_capability_tokens(|_| false, true).is_empty());
    }

    /// The populated wire shape: every advertised token appears verbatim, in
    /// the assembled order, with `ci_node` still a BARE token (not `ci:node`)
    /// so coord's eight `capabilities @> '["ci_node"]'::jsonb` filters keep
    /// matching.
    #[test]
    fn heartbeat_sends_host_capability_tokens_verbatim() {
        let caps = build_device_capabilities(
            true,
            &[],
            &build_host_capabilities("windows", true, true, true, Some(48 * GIB_BYTES)),
        );
        let body = serde_json::to_value(heartbeat_payload_with_ci(caps, Vec::new())).unwrap();
        assert_eq!(
            body.get("capabilities"),
            Some(&serde_json::json!([
                "ci_node",
                "os:windows",
                "shell:powershell",
                "runtime:docker",
                "runtime:webview",
                "mem_ge_8",
                "mem_ge_16",
                "mem_ge_32"
            ])),
            "populated capabilities must ride the wire verbatim, got {body}"
        );
    }

    /// When enabled, the capability is exactly `ci_node` — NEVER `ci_runner`
    /// (which would inflate coord's merge-probe capacity, plan §7.1).
    #[test]
    fn heartbeat_advertises_ci_node_not_ci_runner() {
        let body = serde_json::to_value(heartbeat_payload_with_ci(
            vec!["ci_node".into()],
            vec!["repo:qontinui-runner".into(), "os:windows".into()],
        ))
        .unwrap();
        let caps = body.get("capabilities").unwrap().as_array().unwrap();
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].as_str(), Some("ci_node"));
        assert_ne!(caps[0].as_str(), Some("ci_runner"));
        let labels = body.get("ci_runner_labels").unwrap().as_array().unwrap();
        assert_eq!(labels.len(), 2);
    }

    #[test]
    fn ci_node_label_assembly_full_set() {
        let labels = build_ci_node_labels(
            &["qontinui-coord".to_string(), "qontinui-runner".to_string()],
            "windows",
            Some("1.95.0".to_string()),
            Some(20),
        );
        assert_eq!(
            labels,
            vec![
                "repo:qontinui-coord",
                "repo:qontinui-runner",
                "os:windows",
                "rust:1.95.0",
                "node:20",
            ]
        );
    }

    /// Missing toolchain/node degrade to fewer labels, never an error.
    #[test]
    fn ci_node_label_assembly_degrades_gracefully() {
        let labels = build_ci_node_labels(&[], "linux", None, None);
        assert_eq!(labels, vec!["os:linux"]);
    }

    #[test]
    fn rust_toolchain_channel_parses() {
        assert_eq!(
            parse_rust_toolchain_channel("[toolchain]\nchannel = \"1.95.0\"\n"),
            Some("1.95.0".to_string())
        );
        assert_eq!(parse_rust_toolchain_channel("[toolchain]\n"), None);
        assert_eq!(parse_rust_toolchain_channel("not toml at all ==="), None);
    }

    #[test]
    fn node_major_parses() {
        assert_eq!(parse_node_major("v20.11.1\n"), Some(20));
        assert_eq!(parse_node_major("22.0.0"), Some(22));
        assert_eq!(parse_node_major("weird"), None);
        assert_eq!(parse_node_major(""), None);
    }

    // ── Host capability advertisement (plan
    //    2026-09-01-gate-continuation-dispatch-is-capability-blind, Phase 3) ──

    /// The POSITIVE path, exercised through synthetic probe results rather
    /// than the live probes — this dev box has neither `pwsh` nor a reachable
    /// Docker daemon, so the live probes can only ever produce the negative.
    /// Same `key:value` grammar `build_ci_node_labels` emits.
    #[test]
    fn host_capability_assembly_full_set() {
        assert_eq!(
            build_host_capabilities("windows", true, true, true, Some(64 * GIB_BYTES)),
            vec![
                "os:windows",
                "shell:powershell",
                "runtime:docker",
                "runtime:webview",
                "mem_ge_8",
                "mem_ge_16",
                "mem_ge_32",
                "mem_ge_64"
            ]
        );
    }

    // ── Memory-tier tokens (plan
    //    2026-10-02-fleet-machine-roles-workhorse-bench-ci-node A6 / D10) ──

    const GIB_BYTES: u64 = 1024 * 1024 * 1024;

    /// The tokens are CUMULATIVE: a host advertises every tier it meets, so a
    /// repo requiring `mem_ge_32` matches a 48 GiB host through plain `@>`.
    #[test]
    fn memory_tiers_are_cumulative() {
        assert_eq!(
            memory_tier_capabilities(Some(48 * GIB_BYTES)),
            vec!["mem_ge_8", "mem_ge_16", "mem_ge_32"]
        );
        assert_eq!(
            memory_tier_capabilities(Some(256 * GIB_BYTES)),
            vec![
                "mem_ge_8",
                "mem_ge_16",
                "mem_ge_32",
                "mem_ge_64",
                "mem_ge_128",
                "mem_ge_256"
            ]
        );
        assert_eq!(
            memory_tier_capabilities(Some(u64::MAX)),
            vec![
                "mem_ge_8",
                "mem_ge_16",
                "mem_ge_32",
                "mem_ge_64",
                "mem_ge_128",
                "mem_ge_256"
            ],
            "no overflow at the top of the range"
        );
    }

    /// The case the tolerance exists for: a nominal "16 GB" machine reports
    /// `MemTotal` 16,375,488 KiB (~15.6 GiB). It must land in the 16 GiB tier,
    /// not alongside 8 GiB machines.
    #[test]
    fn nominal_16gb_host_reporting_15_6_gib_meets_mem_ge_16() {
        let total = 16_375_488 * 1024;
        assert!(total < 16 * GIB_BYTES, "fixture must be under nominal");
        assert_eq!(
            memory_tier_capabilities(Some(total)),
            vec!["mem_ge_8", "mem_ge_16"]
        );
    }

    /// The threshold sits at exactly 90% of the tier's nominal size, and
    /// non-power-of-two configurations stay in the tier below.
    #[test]
    fn memory_tier_threshold_boundaries() {
        // 90% of 16 GiB = 14.4 GiB is not a whole number of bytes; `line` is
        // the first byte at or above it, which meets the tier...
        let line = (16 * GIB_BYTES * 9).div_ceil(10);
        assert!(memory_tier_capabilities(Some(line)).contains(&"mem_ge_16".to_string()));
        // ...one byte under does not.
        assert_eq!(memory_tier_capabilities(Some(line - 1)), vec!["mem_ge_8"]);
        // A ~7.44 GiB "8 GB" box meets mem_ge_8 (its line is 7.2 GiB).
        assert_eq!(
            memory_tier_capabilities(Some(7_800_000 * 1024)),
            vec!["mem_ge_8"]
        );
        // 12 / 24 / 48 GiB stay in the tier below the next power of two.
        assert_eq!(
            memory_tier_capabilities(Some(12 * GIB_BYTES)),
            vec!["mem_ge_8"]
        );
        assert_eq!(
            memory_tier_capabilities(Some(24 * GIB_BYTES)),
            vec!["mem_ge_8", "mem_ge_16"]
        );
        assert!(!memory_tier_capabilities(Some(48 * GIB_BYTES)).contains(&"mem_ge_64".to_string()));
        // A small host meets no tier at all.
        assert!(memory_tier_capabilities(Some(4 * GIB_BYTES)).is_empty());
        assert!(memory_tier_capabilities(Some(0)).is_empty());
    }

    /// Unreadable memory advertises NO tier — never a guess. For a repo that
    /// requires a tier, that fails closed (the device is not electable).
    #[test]
    fn unreadable_memory_advertises_no_tier() {
        assert!(memory_tier_capabilities(None).is_empty());
        let caps = build_host_capabilities("linux", false, false, false, None);
        assert_eq!(caps, vec!["os:linux"]);
        assert!(!caps
            .iter()
            .any(|c| c.starts_with(MEMORY_TIER_CAPABILITY_PREFIX)));
    }

    /// The spelling is a wire contract with `ci_node_required_capabilities`
    /// seeds: pin the exact bytes of every tier token.
    #[test]
    fn memory_tier_token_spelling_is_pinned() {
        assert_eq!(MEMORY_TIER_CAPABILITY_PREFIX, "mem_ge_");
        assert_eq!(MEMORY_TIERS_GIB, [8, 16, 32, 64, 128, 256]);
    }

    /// The live probe path: this process can read its own memory, and the
    /// assembled host set carries exactly the tiers its `MemTotal` meets,
    /// agreeing with the shared resource-guard probe. No particular tier is
    /// asserted, so the test does not depend on the host's size.
    #[test]
    fn live_host_capabilities_carry_the_probed_memory_tiers() {
        let mem = crate::resource_guard::host_capacity().mem_bytes;
        assert!(mem.is_some(), "a test host must be able to read its memory");
        let expected = memory_tier_capabilities(mem);
        let caps = host_capabilities();
        let got: Vec<&String> = caps
            .iter()
            .filter(|c| c.starts_with(MEMORY_TIER_CAPABILITY_PREFIX))
            .collect();
        assert_eq!(got, expected.iter().collect::<Vec<_>>());
    }

    /// Each probe contributes independently.
    #[test]
    fn host_capability_assembly_partial_sets() {
        assert_eq!(
            build_host_capabilities("linux", true, false, false, None),
            vec!["os:linux", "shell:powershell"]
        );
        assert_eq!(
            build_host_capabilities("macos", false, true, false, None),
            vec!["os:macos", "runtime:docker"]
        );
        assert_eq!(
            build_host_capabilities("linux", false, false, true, None),
            vec!["os:linux", "runtime:webview"],
            "a headless-OS box WITH a webview runtime still advertises it — the \
             token is probed, never inferred from the OS"
        );
    }

    /// A failed probe costs a TOKEN, never an error — the same posture as
    /// `build_ci_node_labels`. This is the shape the observed incident's
    /// Debian host produces: no PowerShell, no reachable Docker daemon, so
    /// coord must NOT see `shell:powershell` for it.
    #[test]
    fn host_capability_assembly_degrades_to_os_only() {
        let caps = build_host_capabilities("linux", false, false, false, None);
        assert_eq!(caps, vec!["os:linux"]);
        assert!(
            !caps.iter().any(|c| c == "shell:powershell"),
            "a host without PowerShell must never advertise shell:powershell"
        );
    }

    /// The headless runner of plan
    /// `2026-09-09-continuation-dispatch-fails-silently-three-times-in-four`:
    /// a Linux systemd user service with no display. It must NOT advertise
    /// `runtime:webview` — the precondition for a future
    /// `required_capabilities: ["runtime:webview"]` registration to exclude it.
    /// No registration names the token today, so this pins the advertise half
    /// only; it does not assert that anything is excluded yet.
    ///
    /// The inverse — advertising the token on a box where
    /// `tauri_app_handle::current()` is `None` — is the failure with teeth: it
    /// re-creates the dispatch that consumes a gate row and then cannot spawn.
    #[test]
    fn headless_host_never_advertises_the_webview_token() {
        for (os, powershell, docker) in [
            ("linux", false, false),
            ("linux", true, true),
            ("windows", true, true),
            ("macos", false, true),
        ] {
            let caps = build_host_capabilities(os, powershell, docker, false, None);
            assert!(
                !caps.iter().any(|c| c == WEBVIEW_RUNTIME_CAPABILITY),
                "os={os} with no webview runtime must not advertise \
                 {WEBVIEW_RUNTIME_CAPABILITY}, got {caps:?}"
            );
        }
    }

    /// The token is a WIRE CONTRACT with coord's `required_capabilities`
    /// containment matcher. Pin the exact bytes: a respelling silently
    /// un-targets every continuation registered against the old string, and
    /// nothing else in either repo would go red.
    #[test]
    fn webview_capability_token_spelling_is_pinned() {
        assert_eq!(WEBVIEW_RUNTIME_CAPABILITY, "runtime:webview");
        assert!(
            build_host_capabilities("linux", false, false, true, None)
                .iter()
                .any(|c| c == "runtime:webview"),
            "the advertised token must be the pinned literal, not a near-miss"
        );
    }

    /// The probe reads the process-global Tauri slot rather than guessing from
    /// the OS. A `cargo test` process never calls `tauri_app_handle::set`, so
    /// the honest answer here is `false` on every platform — which is also the
    /// fail-closed direction.
    #[test]
    fn webview_probe_is_false_without_a_tauri_runtime() {
        assert!(
            !webview_runtime_available(),
            "a unit-test process holds no AppHandle; the probe must fail closed"
        );
        assert!(
            !host_capabilities()
                .iter()
                .any(|c| c == WEBVIEW_RUNTIME_CAPABILITY),
            "and the assembled set must not carry the token either"
        );
    }

    /// Plan
    /// `2026-11-06-a-regression-test-run-is-judged-by-what-it-covered-and-a-silent-run-reads-unknown`
    /// Phase 13 (D-D7a): `condition:secret_substitution` is advertised only
    /// when this runner can launch a condition-check session, a webview
    /// runtime AND a launchable `claude`, because coord's placement verdict
    /// reads the token and not `claude_code_available`.
    #[test]
    fn condition_secrets_capability_is_advertised_only_when_a_condition_check_can_launch() {
        assert_eq!(
            CONDITION_SECRET_SUBSTITUTION_CAPABILITY,
            "condition:secret_substitution"
        );
        assert_eq!(
            condition_secret_substitution_capability(true, true).as_deref(),
            Some("condition:secret_substitution")
        );
        for (webview, claude) in [(true, false), (false, true), (false, false)] {
            assert_eq!(
                condition_secret_substitution_capability(webview, claude),
                None,
                "webview={webview} claude={claude}: no condition-check session can launch"
            );
        }
        // The assembled set reads BOTH probes: every combination a host can
        // produce, through the same assembly `host_capabilities` runs.
        for (webview, claude) in [(true, true), (true, false), (false, true), (false, false)] {
            let slow = SlowHostProbes {
                powershell: false,
                docker: false,
                claude,
            };
            assert_eq!(
                assemble_host_capabilities("linux", slow, webview, None)
                    .iter()
                    .any(|c| c == CONDITION_SECRET_SUBSTITUTION_CAPABILITY),
                webview && claude,
                "webview={webview} claude={claude}"
            );
        }
        // A unit-test process holds no Tauri runtime, so the live set must not
        // carry the token whatever PATH holds.
        assert!(!webview_runtime_available());
        assert!(
            !host_capabilities()
                .iter()
                .any(|c| c == CONDITION_SECRET_SUBSTITUTION_CAPABILITY),
            "the token was advertised by a runner that cannot launch a condition check"
        );
    }

    /// `claude` counts as launchable only when it is an absolute, regular,
    /// executable file: `resolve_claude_bin` hands an explicit
    /// `QONTINUI_CLAUDE_BIN` back as it is, and a launch of a non-executable
    /// one would fail.
    #[cfg(unix)]
    #[test]
    fn condition_secrets_a_claude_without_its_execute_bit_is_not_launchable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("a temp dir");
        let bin = dir.path().join("claude");
        std::fs::write(&bin, "#!/bin/sh\n").expect("written");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).expect("mode");
        assert!(!is_launchable_file(&bin), "no execute bit");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("mode");
        assert!(
            is_launchable_file(&bin),
            "anti-vacuity: an executable file is"
        );
        assert!(!is_launchable_file(dir.path()), "a directory is not");
        assert!(
            !is_launchable_file(std::path::Path::new("claude")),
            "a bare name is not"
        );
    }

    /// Host facts ride the heartbeat WHETHER OR NOT CI-node mode is on —
    /// continuation dispatch is not a CI concern, and most of the fleet is
    /// not a CI node. `ci_node` alone is conditional, and stays a BARE token.
    #[test]
    fn device_capabilities_advertise_host_facts_without_ci_node() {
        let host = build_host_capabilities("linux", true, false, false, None);
        let allow = vec![
            "qontinui/qontinui-runner".to_string(),
            "qontinui-coord".to_string(),
        ];
        assert_eq!(
            build_device_capabilities(false, &allow, &host),
            vec!["os:linux", "shell:powershell"],
            "host facts must be advertised with CI-node mode DISABLED — and \
             an allowlist must advertise NO ci_repo: token while it is off, \
             or coord would keep electing a device that has left the lane"
        );
        assert_eq!(
            build_device_capabilities(true, &[], &host),
            vec!["ci_node", "os:linux", "shell:powershell"],
            "CI-node mode adds the bare ci_node token, it does not replace \
             the host facts"
        );
        assert_eq!(
            build_device_capabilities(true, &allow, &host),
            vec![
                "ci_node",
                "ci_repo:qontinui/qontinui-runner",
                "ci_repo:qontinui-coord",
                "os:linux",
                "shell:powershell"
            ],
            "CI-node mode advertises one verbatim ci_repo: token per allowlist \
             entry, between ci_node and the host facts"
        );
    }

    /// Empty and duplicate allowlist entries advertise nothing extra, and
    /// entries ride VERBATIM — coord matches the slug or the basename exactly
    /// as `admission::repo_allowed` does, so no normalisation here.
    #[test]
    fn ci_repo_tokens_skip_empty_and_duplicate_entries_and_stay_verbatim() {
        let allow = vec![
            "qontinui-runner".to_string(),
            String::new(),
            "qontinui-runner".to_string(),
            "Qontinui/Qontinui-Web".to_string(),
        ];
        assert_eq!(
            build_device_capabilities(true, &allow, &[]),
            vec![
                "ci_node",
                "ci_repo:qontinui-runner",
                "ci_repo:Qontinui/Qontinui-Web"
            ]
        );
    }

    /// The token set and admission agree: every repo admission accepts is
    /// named by a token coord can match (slug or basename), and one it
    /// rejects is named by none.
    ///
    /// The `electable` predicate below is the RUNNER-side restatement of
    /// coord's selection filter (plan
    /// `2026-09-27-ci-node-shadow-dispatch-never-passes-checkout-race-lost-leases-unfiltered-selection`
    /// Phase 4c: `capabilities @> ['ci_repo:' || slug] OR
    /// capabilities @> ['ci_repo:' || basename]` in `select_ci_node_device`).
    /// Changing the token shape here without changing that SQL, or the reverse,
    /// makes devices unelectable for repos they accept.
    #[test]
    fn ci_repo_tokens_match_exactly_what_admission_accepts() {
        let allow = vec![
            "qontinui/qontinui-runner".to_string(),
            "qontinui-coord".to_string(),
        ];
        let caps = build_device_capabilities(true, &allow, &[]);
        for repo in [
            "qontinui/qontinui-runner",
            "qontinui/qontinui-coord",
            "qontinui/qontinui-web",
        ] {
            let basename = crate::agent_runtime::local_repo_name(repo);
            let electable = caps.iter().any(|c| {
                c == &format!("{CI_REPO_CAPABILITY_PREFIX}{repo}")
                    || c == &format!("{CI_REPO_CAPABILITY_PREFIX}{basename}")
            });
            assert_eq!(
                electable,
                crate::ci_node::admission::repo_allowed(&allow, repo),
                "coord's electability of {repo} must equal admission's verdict"
            );
        }
    }

    /// A huge allowlist is capped, in order, and duplicates do not consume the
    /// budget.
    #[test]
    fn ci_repo_tokens_are_capped() {
        let mut allow: Vec<String> = vec!["dup".to_string(), "dup".to_string()];
        allow.extend((0..100).map(|i| format!("repo-{i}")));
        let caps = build_device_capabilities(true, &allow, &["os:linux".to_string()]);
        let repo_caps: Vec<&String> = caps
            .iter()
            .filter(|c| c.starts_with(CI_REPO_CAPABILITY_PREFIX))
            .collect();
        assert_eq!(repo_caps.len(), MAX_CI_REPO_CAPABILITIES);
        assert_eq!(repo_caps[0], "ci_repo:dup");
        assert_eq!(repo_caps[1], "ci_repo:repo-0");
        assert_eq!(caps.last().map(String::as_str), Some("os:linux"));
    }

    /// With nothing probed and CI-node mode off the set is empty — and an
    /// empty set is still SENT (see
    /// `heartbeat_always_sends_capabilities_but_omits_empty_ci_labels`),
    /// which is what lets coord's write-through retract a capability.
    #[test]
    fn device_capabilities_can_be_empty() {
        assert!(build_device_capabilities(false, &[], &[]).is_empty());
        assert!(
            build_device_capabilities(false, &["qontinui-runner".to_string()], &[]).is_empty(),
            "an allowlist alone, with CI-node mode off, advertises nothing"
        );
    }

    /// Serializes the tests that seed the process-global
    /// [`CRED_FAMILY_CACHE`], so one test's seeded state never leaks into
    /// another's reads.
    static CRED_FAMILY_CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Cache invariant: two back-to-back calls agree, and the OS fact is
    /// always present (it is `cfg!`-derived, so it cannot fail to probe).
    /// Also records what THIS host actually advertises.
    ///
    /// M1 is NON-vacuous: [`CRED_FAMILY_CACHE`] is seeded with an advertised
    /// `cred:gh` first (it is otherwise always empty under test, since the
    /// refresh is suppressed), so the "host facts exclude the cred family"
    /// assertion is made against a cache that HAS cred tokens to leak, and
    /// [`heartbeat_capabilities`] is shown to carry them. The prior cache
    /// state is restored on every exit, panics included.
    #[test]
    fn host_capabilities_probe_smoke() {
        let _serial = CRED_FAMILY_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        struct Restore(Option<CredFamilyState>);
        impl Drop for Restore {
            fn drop(&mut self) {
                if let Some(prior) = self.0.take() {
                    *CRED_FAMILY_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = prior;
                }
            }
        }
        let _restore = {
            let mut g = CRED_FAMILY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            let mut seeded = CredFamilyState::new();
            // Fresh (ran_at = now), so `cred_capabilities` sees it as not
            // stale and serves it as-is.
            seeded.apply(
                &[(CRED_GH_CAPABILITY, CredState::Present)],
                std::time::Instant::now(),
                HOST_PROBE_TTL,
            );
            Restore(Some(std::mem::replace(&mut *g, seeded)))
        };

        if let Ok(mut g) = SLOW_HOST_PROBE_CACHE.lock() {
            *g = None;
        }
        let heartbeat = heartbeat_capabilities();
        assert!(
            heartbeat.iter().any(|c| c == CRED_PROBES_MARKER)
                && heartbeat.iter().any(|c| c == CRED_GH_CAPABILITY),
            "anti-vacuity: heartbeat_capabilities must carry the seeded cred family, got {heartbeat:?}"
        );
        // `gpu:*` tokens are excluded: the GPU reading is a shared,
        // single-flight cache another test may be filling concurrently, so
        // two calls can legitimately straddle its first measurement.
        let non_gpu = |v: Vec<String>| -> Vec<String> {
            v.into_iter().filter(|c| !c.starts_with("gpu:")).collect()
        };
        let first = non_gpu(host_capabilities());
        let second = non_gpu(host_capabilities());
        assert!(
            !first
                .iter()
                .any(|c| c.starts_with("cred:") || c == CRED_PROBES_MARKER),
            "host_capabilities must not carry the cred family (heartbeat-only), got {first:?}"
        );
        assert_eq!(
            first, second,
            "host_capabilities must be cache-stable across consecutive calls"
        );
        assert!(
            first
                .iter()
                .any(|c| c == &format!("os:{}", current_os_label())),
            "the OS fact must always be advertised, got {first:?}"
        );
        eprintln!("host_capabilities() on this host = {first:?}");
    }

    /// The heartbeat's join-failure arm (`heartbeat_to_coord`'s `unwrap_or_else`
    /// over the blocking assembly) keeps the credential family. The vector is
    /// authoritative, so dropping it there would retract every `cred:*` token
    /// and the `probes:cred` marker because an unrelated host probe panicked.
    #[test]
    fn a_join_failure_heartbeat_keeps_the_credential_family() {
        let _serial = CRED_FAMILY_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        struct Restore(Option<CredFamilyState>);
        impl Drop for Restore {
            fn drop(&mut self) {
                if let Some(prior) = self.0.take() {
                    *CRED_FAMILY_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = prior;
                }
            }
        }
        let mut seeded = CredFamilyState::new();
        seeded.apply(
            &[(CRED_GH_CAPABILITY, CredState::Present)],
            std::time::Instant::now(),
            HOST_PROBE_TTL,
        );
        let _restore = {
            let mut g = CRED_FAMILY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            Restore(Some(std::mem::replace(&mut *g, seeded)))
        };
        let allow = vec!["qontinui-runner".to_string()];
        let caps = heartbeat_join_failure_capabilities(true, &allow);
        for token in [
            "ci_node",
            "ci_repo:qontinui-runner",
            CRED_PROBES_MARKER,
            CRED_GH_CAPABILITY,
        ] {
            assert!(caps.iter().any(|c| c == token), "{token} missing: {caps:?}");
        }
        assert!(caps
            .iter()
            .any(|c| c == &format!("os:{}", current_os_label())));
        // And the heartbeat really routes its join failure through it.
        let src = include_str!("fleet.rs");
        let prod = prod_part(src);
        let (_, from_fn) = prod
            .split_once("pub async fn heartbeat_to_coord(")
            .expect("heartbeat_to_coord is defined in fleet.rs");
        let (body, _) = from_fn
            .split_once("\n}\n")
            .expect("heartbeat_to_coord ends");
        assert!(
            squeezed(body).contains(
                ".unwrap_or_else(|_|{heartbeat_join_failure_capabilities(ci.enabled,&ci.repo_allowlist)})"
            ),
            "heartbeat_to_coord's join-failure arm must call heartbeat_join_failure_capabilities"
        );
        // That arm runs on the async worker, so the helper must reach no
        // blocking probe — the same banned set the blocking-pool pin uses.
        let (_, helper) = prod
            .split_once("fn heartbeat_join_failure_capabilities(")
            .expect("the helper is defined in fleet.rs");
        let (helper, _) = helper.split_once("\n}\n").expect("the helper ends");
        let helper = squeezed(helper);
        for blocking in [
            "heartbeat_device_capabilities",
            "heartbeat_capabilities",
            "host_capabilities",
            "capability_tokens",
            "host_gpus_for_capabilities",
            "host_gpus_cached",
            "slow_host_probes",
            "claude_code_probe",
        ] {
            assert!(
                !calls_fn(&helper, blocking),
                "heartbeat_join_failure_capabilities runs on the async worker and must not call {blocking}(..)"
            );
        }
    }

    /// ARMING test at the heartbeat seam (plan
    /// 2026-10-09-coord-knows-which-box-holds-which-credential, Phase 2).
    ///
    /// Enters exactly where the population enters: the capability vector
    /// `heartbeat_to_coord` puts on the register payload is
    /// `heartbeat_device_capabilities(ci_enabled, &repo_allowlist)` (copies of
    /// the CI-node settings, run on the blocking pool), and
    /// this test calls that same function (CI-node off and on) with the
    /// family cache seeded as a
    /// finished probe run would leave it. It never runs a probe: the cache is
    /// seeded by value, and the background refresh is suppressed under
    /// `cfg(test)`. The prior cache state is restored on every exit.
    #[test]
    fn heartbeat_payload_capabilities_carry_seeded_cred_tokens() {
        let _serial = CRED_FAMILY_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        struct Restore(Option<CredFamilyState>);
        impl Drop for Restore {
            fn drop(&mut self) {
                if let Some(prior) = self.0.take() {
                    *CRED_FAMILY_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = prior;
                }
            }
        }
        let now = std::time::Instant::now();
        let mut memos = std::collections::BTreeMap::new();
        for token in [CRED_GH_CAPABILITY, CRED_AWS_STS_CAPABILITY] {
            memos.insert(
                token,
                CredMemo {
                    present: true,
                    unknown_since: None,
                },
            );
        }
        let regional_token = "cred:aws-ssm:eu-central-1";
        let seeded = CredFamilyState {
            ran_at: Some(now),
            memos,
            regional: std::iter::once((
                regional_token.to_string(),
                CredMemo {
                    present: true,
                    unknown_since: None,
                },
            ))
            .collect(),
            regional_measured: false,
        };
        let _restore = {
            let mut g = CRED_FAMILY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            Restore(Some(std::mem::replace(&mut *g, seeded)))
        };

        for (ci_enabled, allowlist) in [
            (false, Vec::<String>::new()),
            (true, vec!["qontinui-runner".to_string()]),
        ] {
            let payload_caps = heartbeat_device_capabilities(ci_enabled, &allowlist);
            for token in [
                CRED_PROBES_MARKER,
                CRED_GH_CAPABILITY,
                CRED_AWS_STS_CAPABILITY,
                regional_token,
            ] {
                assert!(
                    payload_caps.iter().any(|c| c == token),
                    "the heartbeat payload's capabilities (ci_node={ci_enabled}) must carry \
                     `{token}` from a seeded cred cache, got {payload_caps:?}"
                );
            }
            assert!(
                payload_caps
                    .iter()
                    .any(|c| c == &format!("os:{}", current_os_label())),
                "the host facts must still ride beside the cred family, got {payload_caps:?}"
            );
        }
    }

    // ── Credential-presence family (plan
    //    2026-10-09-coord-knows-which-box-holds-which-credential, Phase 2) ──

    /// A fake secret the shims print on BOTH streams and plant in gh's
    /// `hosts.yml`. It must never surface in a log, the heartbeat payload, a
    /// verdict's Debug rendering or a panic message.
    pub(super) const CRED_FAKE_SECRET: &str = "FAKE-SECRET-ghp_credprobecanary0123456789";

    pub(super) const CRED_TEST_TTL: Duration = Duration::from_secs(300);

    /// A listed token that was never earned and still is not held says nothing
    /// in the logs, so a long list of unmeasured catalogue rows cannot bypass the
    /// refusal-log cap. The token that IS newly advertised in the same fold is the
    /// control that shows the capture sees this family's lines.
    #[test]
    fn an_unearned_listed_token_folds_without_a_log_line() {
        const NEVER: &str = "cred:aws-ecs:ap-south-1";
        const SEEN: &str = "cred:aws-ecs:eu-central-1";
        let (held, logs) = capture_cred_logs(|| {
            let mut state = CredFamilyState::new();
            let cycle = super::cred_probe_specs::RegionalCycle::Answered {
                verdicts: vec![(SEEN.to_string(), CredState::Present)],
                not_run: vec![NEVER.to_string()],
                unreadable_rows: false,
                refused_tokens: Vec::new(),
                skipped_rows: false,
            };
            state.apply_regional(&cycle, std::time::Instant::now(), CRED_TEST_TTL);
            state.regional.contains_key(NEVER)
        });
        assert!(!held, "an unmeasured token is not memoized");
        assert!(
            logs.contains(SEEN),
            "control: the capture saw the fold: {logs}"
        );
        assert!(!logs.contains(NEVER), "{logs}");
    }

    /// `probes:cred-regional` says THIS box measured every token of an answered
    /// catalogue on its last regional cycle — the evidence coord needs before it
    /// may read a regional token's absence as measured (plan
    /// `2026-11-20-regional-cred-absence-is-measured-only-where-the-regional-probe-ran`;
    /// `probes:cred` attests only the built-in probes). Any cycle that left a
    /// catalogued token unmeasured withdraws it.
    #[test]
    fn the_regional_marker_is_advertised_only_after_a_fully_measured_answered_cycle() {
        const SSM: &str = "cred:aws-ssm:eu-central-1";
        const ECS: &str = "cred:aws-ecs:eu-central-1";
        let now = std::time::Instant::now();
        let answered = |verdicts: Vec<(&str, CredState)>,
                        not_run: Vec<&str>,
                        unreadable_rows: bool,
                        refused: Vec<&str>| {
            super::cred_probe_specs::RegionalCycle::Answered {
                verdicts: verdicts
                    .into_iter()
                    .map(|(t, s)| (t.to_string(), s))
                    .collect(),
                not_run: not_run.into_iter().map(str::to_string).collect(),
                unreadable_rows,
                refused_tokens: refused.into_iter().map(str::to_string).collect(),
                skipped_rows: false,
            }
        };
        let has_marker = |s: &CredFamilyState| {
            s.advertised()
                .iter()
                .any(|c| c == CRED_REGIONAL_PROBES_MARKER)
        };

        let mut state = CredFamilyState::new();
        // Before the family's first run nothing is advertised, marker included.
        state.apply_regional(
            &answered(vec![(SSM, CredState::Absent)], vec![], false, vec![]),
            now,
            CRED_TEST_TTL,
        );
        assert!(state.advertised().is_empty());
        state.apply(&[], now, CRED_TEST_TTL);
        // Every listed token measured (an Absent verdict is a measurement): marker.
        assert!(has_marker(&state), "{:?}", state.advertised());
        assert_eq!(
            state.advertised()[..2],
            [
                CRED_PROBES_MARKER.to_string(),
                CRED_REGIONAL_PROBES_MARKER.to_string()
            ]
        );
        // An answered EMPTY catalogue leaves nothing unmeasured.
        state.apply_regional(&answered(vec![], vec![], false, vec![]), now, CRED_TEST_TTL);
        assert!(has_marker(&state));

        // Each way a cycle leaves a catalogued token unmeasured withdraws it.
        let unmeasured = [
            (
                "no answer",
                super::cred_probe_specs::RegionalCycle::NoAnswer,
            ),
            (
                "an inconclusive verdict",
                answered(
                    vec![(SSM, CredState::Present), (ECS, CredState::Unknown)],
                    vec![],
                    false,
                    vec![],
                ),
            ),
            (
                "a spec past the run cap",
                answered(vec![(SSM, CredState::Absent)], vec![ECS], false, vec![]),
            ),
            (
                "an unreadable row",
                answered(vec![(SSM, CredState::Absent)], vec![], true, vec![]),
            ),
            (
                "a refused spec",
                answered(vec![(SSM, CredState::Absent)], vec![], false, vec![ECS]),
            ),
            (
                // A skipped row whose token was not kept (off-grammar) leaves no
                // trace in the lists above; the flag still withdraws the marker.
                "a skipped row with no kept token",
                super::cred_probe_specs::RegionalCycle::Answered {
                    verdicts: vec![(SSM.to_string(), CredState::Absent)],
                    not_run: Vec::new(),
                    unreadable_rows: false,
                    refused_tokens: Vec::new(),
                    skipped_rows: true,
                },
            ),
        ];
        for (why, cycle) in unmeasured {
            state.apply_regional(
                &answered(vec![(SSM, CredState::Absent)], vec![], false, vec![]),
                now,
                CRED_TEST_TTL,
            );
            assert!(has_marker(&state), "control before {why}");
            state.apply_regional(&cycle, now, CRED_TEST_TTL);
            assert!(!has_marker(&state), "{why}: {:?}", state.advertised());
            // The built-in marker is never touched by a regional cycle.
            assert!(
                state.advertised().iter().any(|c| c == CRED_PROBES_MARKER),
                "{why}"
            );
        }
    }

    /// Single-tenant needs BOTH reads to say exactly one tenant: a local set of one
    /// beside a coord set of two (the legacy-slot / stale-file shape) withholds the
    /// regional marker, and so does any unresolved or UNKNOWN read.
    #[test]
    fn the_regional_marker_needs_both_binding_reads_to_name_one_tenant() {
        use qontinui_runner_lib::pair::CoordBoundTenantsRead as Coord;
        let a = uuid::Uuid::from_u128(1);
        let b = uuid::Uuid::from_u128(2);
        let local = |ids: Vec<uuid::Uuid>| LocalBindingSet {
            default_tenant: ids[0],
            tenant_ids: ids,
            source: BindingSource::LegacySlotClaim,
        };
        let one = local(vec![a]);
        let two = local(vec![a, b]);
        assert!(binding_is_single_tenant(Some(&one), &Coord::Known(vec![a])));
        assert!(!binding_is_single_tenant(
            Some(&one),
            &Coord::Known(vec![a, b])
        ));
        assert!(!binding_is_single_tenant(
            Some(&two),
            &Coord::Known(vec![a])
        ));
        assert!(!binding_is_single_tenant(
            Some(&one),
            &Coord::Unknown("unread")
        ));
        assert!(!binding_is_single_tenant(None, &Coord::Known(vec![a])));
        // One tenant each, but not the same one (a rebind with a stale local file).
        assert!(!binding_is_single_tenant(
            Some(&one),
            &Coord::Known(vec![b])
        ));
        assert!(!binding_is_single_tenant(
            Some(&one),
            &Coord::Known(Vec::new())
        ));
    }

    /// What a shim does when run.
    #[derive(Clone, Copy)]
    pub(super) enum Shim {
        /// Print the fake secret on stdout and stderr, then exit with this code.
        Exit(i32),
        /// Print the fake secret, then hang far past any test budget.
        Hang,
    }

    /// Write an executable shim named `name` into `dir` and return its path.
    pub(super) fn write_cred_shim(dir: &std::path::Path, name: &str, shim: Shim) -> PathBuf {
        #[cfg(windows)]
        {
            let path = dir.join(format!("{name}.cmd"));
            let tail = match shim {
                Shim::Exit(code) => format!("exit /b {code}\r\n"),
                Shim::Hang => "ping -n 60 127.0.0.1 >nul\r\nexit /b 0\r\n".to_string(),
            };
            let body = format!(
                "@echo off\r\necho {CRED_FAKE_SECRET}\r\necho {CRED_FAKE_SECRET} 1>&2\r\n{tail}"
            );
            std::fs::write(&path, body).unwrap();
            path
        }
        #[cfg(not(windows))]
        {
            let path = dir.join(name);
            let tail = match shim {
                Shim::Exit(code) => format!("exit {code}\n"),
                Shim::Hang => "exec sleep 60\n".to_string(),
            };
            let body =
                format!("#!/bin/sh\necho {CRED_FAKE_SECRET}\necho {CRED_FAKE_SECRET} >&2\n{tail}");
            write_executable_script(&path, &body);
            path
        }
    }

    /// Write `body` to `path` as a mode-755 script WITHOUT this process ever
    /// holding a write descriptor on it, so an exec of it can never fail
    /// ETXTBSY. Every shim this module's tests exec is written through here.
    ///
    /// Why the plain `fs::write` + `set_permissions` this replaced flaked (CI
    /// job 123922633970, `cred_absent_aws_retracts_on_next_heartbeat_payload`):
    /// while this thread's write fd is open, a sibling test thread that forks
    /// copies it into its child, where it stays open until that child execs
    /// (`O_CLOEXEC` closes it only then). The file's write count is held for
    /// that window, and an exec of the shim inside it is refused ETXTBSY —
    /// which `command_exit_within` reads as `SpawnFailed`, i.e. `Unknown`.
    ///
    /// Write-to-temp + `rename` does NOT close this: the leaked descriptor
    /// pins the INODE, and `rename` moves that same inode into place. Handing
    /// the write to a child `sh` does: the descriptor then exists only in that
    /// child's fd table, which no fork of this process copies, and it is gone
    /// once the child is reaped — before this returns.
    #[cfg(not(windows))]
    pub(super) fn write_executable_script(path: &std::path::Path, body: &str) {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut writer = Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"cat >"$1" && chmod 755 "$1""#)
            .arg("sh")
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn /bin/sh to write the shim");
        // A writer that died early (say, the directory is missing) closes the
        // pipe: let the exit-status assert below report its stderr instead.
        if let Err(e) = writer
            .stdin
            .take()
            .expect("the writer's stdin is piped")
            .write_all(body.as_bytes())
        {
            assert_eq!(
                e.kind(),
                std::io::ErrorKind::BrokenPipe,
                "feed the shim body to its writer: {e}"
            );
        }
        let out = writer.wait_with_output().expect("reap the shim writer");
        assert!(
            out.status.success(),
            "writing the shim {} failed ({}): {}",
            path.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Iterations of [`cred_shim_is_execable_while_other_threads_fork`].
    const CRED_SHIM_STRESS_ITERS: usize = 300;

    /// REGRESSION (CI job 123922633970, `cred_absent_aws_retracts_on_next_heartbeat_payload`
    /// at step 3): a shim the fixture just wrote must exec, even while other
    /// threads fork. Four threads spawn `true` in a loop for the whole run —
    /// the shape of a parallel `cargo test` — while this thread rewrites the
    /// same shim path (step 3's shape) and spawns it. Any spawn refused with
    /// ETXTBSY is the fixture leaking its write descriptor into a sibling
    /// fork, which the cred probe reads as `SpawnFailed` -> Unknown. Against
    /// the old `fs::write` + `set_permissions` fixture this goes red at 300
    /// iterations on a many-core box (see the PR that added it for counts).
    #[cfg(unix)]
    #[test]
    fn cred_shim_is_execable_while_other_threads_fork() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        /// Stops the forkers however this test exits — a panic in the loop
        /// must not leave them forking under every later test in the binary.
        struct StopOnDrop(std::sync::Arc<AtomicBool>);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_guard = StopOnDrop(stop.clone());
        let forkers: Vec<_> = (0..4)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = std::process::Command::new("true")
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status();
                    }
                })
            })
            .collect();
        let mut busy = 0usize;
        let mut other = Vec::new();
        for i in 0..CRED_SHIM_STRESS_ITERS {
            let shim = write_cred_shim(&bin, "aws", Shim::Exit(0));
            match std::process::Command::new(&shim)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
            {
                Ok(s) if s.code() == Some(0) => {}
                Ok(s) => other.push(format!("iteration {i}: exit {s:?}")),
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => busy += 1,
                Err(e) => other.push(format!("iteration {i}: {e}")),
            }
        }
        drop(stop_guard);
        for f in forkers {
            f.join().unwrap();
        }
        eprintln!(
            "cred shim stress: {CRED_SHIM_STRESS_ITERS} writes+execs, {busy} ETXTBSY, {} other",
            other.len()
        );
        assert!(other.is_empty(), "unexpected shim outcomes: {other:?}");
        assert_eq!(
            busy, 0,
            "{busy} of {CRED_SHIM_STRESS_ITERS} freshly written shims were refused \
             with ETXTBSY — the fixture's write descriptor leaked into a sibling fork"
        );
    }

    /// A shim that, before printing the fake secret and exiting 0, records
    /// into `report` (a side file — never its own stdout) its arguments and
    /// where its stdout/stderr point:
    ///
    /// * Linux: `readlink /proc/$$/fd/{1,2}` — the SHELL's fds (`$$`), not
    ///   readlink's own, whose fd 1 is the redirect into `report`.
    /// * Windows: a PowerShell helper inherits the `.cmd` shim's std handles
    ///   and records `GetFileType` + whether `GetConsoleMode` succeeds for
    ///   each. The null device is `FILE_TYPE_CHAR` (2) with no console mode;
    ///   an inherited console is 2 WITH a console mode, a pipe is 3, a file 1.
    #[cfg(any(windows, target_os = "linux"))]
    pub(super) fn write_stdio_report_shim(
        dir: &std::path::Path,
        name: &str,
        report: &std::path::Path,
    ) -> PathBuf {
        #[cfg(windows)]
        {
            let ps1 = dir.join(format!("{name}-stdio.ps1"));
            std::fs::write(
                &ps1,
                r#"param([string]$Out)
$sig = '[DllImport("kernel32.dll")] public static extern System.IntPtr GetStdHandle(int n);
[DllImport("kernel32.dll")] public static extern uint GetFileType(System.IntPtr h);
[DllImport("kernel32.dll")] public static extern bool GetConsoleMode(System.IntPtr h, out uint m);'
$k = Add-Type -MemberDefinition $sig -Name StdioProbe -Namespace CredShim -PassThru
$lines = foreach ($n in @(-11, -12)) {
  $h = $k::GetStdHandle($n)
  $m = [uint32]0
  $c = $k::GetConsoleMode($h, [ref]$m)
  "type=$($k::GetFileType($h)) console=$c"
}
Add-Content -LiteralPath $Out -Value $lines
"#,
            )
            .unwrap();
            let path = dir.join(format!("{name}.cmd"));
            let body = format!(
                "@echo off\r\n\
                 >>\"{report}\" echo args=%*\r\n\
                 \"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{ps1}\" \"{report}\"\r\n\
                 echo {CRED_FAKE_SECRET}\r\n\
                 echo {CRED_FAKE_SECRET} 1>&2\r\n\
                 exit /b 0\r\n",
                report = report.display(),
                ps1 = ps1.display(),
            );
            std::fs::write(&path, body).unwrap();
            path
        }
        #[cfg(not(windows))]
        {
            let path = dir.join(name);
            let report = report.display();
            let body = format!(
                "#!/bin/sh\n\
                 echo \"args=$*\" >>'{report}'\n\
                 echo \"fd1=$(readlink /proc/$$/fd/1)\" >>'{report}'\n\
                 echo \"fd2=$(readlink /proc/$$/fd/2)\" >>'{report}'\n\
                 echo {CRED_FAKE_SECRET}\n\
                 echo {CRED_FAKE_SECRET} >&2\n\
                 exit 0\n"
            );
            write_executable_script(&path, &body);
            path
        }
    }

    /// A probe environment rooted in `home`, touching nothing of the real
    /// machine: no binary resolved (both tools "not on PATH"), gh's config dir
    /// pinned under `home`, no aws variables.
    pub(super) fn hermetic_cred_env(home: &std::path::Path) -> CredProbeEnv {
        CredProbeEnv {
            gh: None,
            aws: None,
            gh_config_dir: Some(home.join("gh")),
            xdg_config_home: None,
            appdata: None,
            home: Some(home.to_path_buf()),
            aws_profile_set: false,
            aws_config_file_set: false,
            aws_shared_credentials_file_set: false,
            windows: cfg!(windows),
            budget: Duration::from_secs(15),
        }
    }

    /// Plant gh's `hosts.yml` under the hermetic gh config dir, carrying an
    /// `oauth_token` that is the fake secret — the read must keep one bit.
    fn plant_gh_hosts(home: &std::path::Path, with_github_login: bool) {
        let dir = home.join("gh");
        std::fs::create_dir_all(&dir).unwrap();
        let host = if with_github_login {
            "github.com"
        } else {
            "ghe.example.internal"
        };
        std::fs::write(
            dir.join("hosts.yml"),
            format!("{host}:\n    oauth_token: {CRED_FAKE_SECRET}\n    user: someone\n"),
        )
        .unwrap();
    }

    /// One heartbeat tick of the family, exactly as production schedules it:
    /// re-probe only when stale, then fold.
    fn cred_tick(state: &mut CredFamilyState, env: &CredProbeEnv, now: std::time::Instant) {
        if state.is_stale(now, CRED_TEST_TTL) {
            let verdicts = probe_cred_family(env);
            state.apply(&verdicts, now, CRED_TEST_TTL);
        }
    }

    /// The `capabilities` array of the heartbeat payload built from this
    /// family state — through the same assembly `heartbeat_to_coord` runs
    /// (`build_host_capabilities` + the family's tokens, then
    /// `build_device_capabilities`, then the payload's serialization).
    pub(super) fn cred_payload_capabilities(state: &CredFamilyState) -> (Vec<String>, String) {
        let mut host = build_host_capabilities("linux", false, false, false, None);
        host.extend(state.advertised());
        let caps = build_device_capabilities(false, &[], &host);
        let body = serde_json::to_value(heartbeat_payload_with_ci(caps, Vec::new())).unwrap();
        let wire = body.to_string();
        let list = body
            .get("capabilities")
            .and_then(|v| v.as_array())
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        (list, wire)
    }

    /// Run `f` with every `tracing` event on this thread captured (at TRACE,
    /// so `debug!` lines are included) and return the captured text.
    pub(super) fn capture_cred_logs<R>(f: impl FnOnce() -> R) -> (R, String) {
        #[derive(Clone, Default)]
        struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let out = crate::resource_guard::with_log_capture(subscriber, f);
        let text = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
        (out, text)
    }

    /// D2's gh table, row by row (census `probe_gh`).
    #[test]
    fn cred_gh_classification_follows_the_census_table() {
        let never = || -> GhLogin { panic!("login consulted outside exit 1/4") };
        assert_eq!(classify_gh(None, never), CredState::Absent, "not on PATH");
        assert_eq!(
            classify_gh(Some(ProbeExit::Code(0)), never),
            CredState::Present
        );
        for code in [1, 4] {
            assert_eq!(
                classify_gh(Some(ProbeExit::Code(code)), || GhLogin::None),
                CredState::Absent,
                "exit {code} with no github.com host is a measured absence"
            );
            for login in [
                GhLogin::Configured,
                GhLogin::Unreadable,
                GhLogin::Unlocatable,
            ] {
                assert_eq!(
                    classify_gh(Some(ProbeExit::Code(code)), || login),
                    CredState::Unknown,
                    "exit {code} with {login:?}: invalid token vs unreachable is not separable"
                );
            }
        }
        for exit in [
            ProbeExit::TimedOut,
            ProbeExit::SpawnFailed,
            ProbeExit::WaitFailed,
            ProbeExit::NoCode,
            ProbeExit::Code(2),
            ProbeExit::Code(127),
        ] {
            assert_eq!(
                classify_gh(Some(exit), never),
                CredState::Unknown,
                "{exit:?}"
            );
        }
    }

    /// D2's aws table, row by row (census `probe_aws`).
    #[test]
    fn cred_aws_sts_classification_follows_the_census_table() {
        let never = || -> bool { panic!("config consulted outside exit 253") };
        assert_eq!(
            classify_aws_sts(None, never),
            CredState::Absent,
            "not on PATH"
        );
        assert_eq!(
            classify_aws_sts(Some(ProbeExit::Code(0)), never),
            CredState::Present
        );
        assert_eq!(
            classify_aws_sts(Some(ProbeExit::Code(253)), || false),
            CredState::Absent,
            "253 with nothing configured is a measured absence"
        );
        assert_eq!(
            classify_aws_sts(Some(ProbeExit::Code(253)), || true),
            CredState::Unknown,
            "253 with a config (SSO / process source) is not separable"
        );
        for exit in [
            ProbeExit::Code(254),
            ProbeExit::Code(255),
            ProbeExit::Code(1),
            ProbeExit::TimedOut,
            ProbeExit::SpawnFailed,
            ProbeExit::NoCode,
        ] {
            assert_eq!(
                classify_aws_sts(Some(exit), never),
                CredState::Unknown,
                "{exit:?}"
            );
        }
    }

    /// "Memoize an answer, never a failure": an Unknown keeps the last answer
    /// while it has been unknown for under one TTL, then drops it; an Absent
    /// replaces a Present at once; an Unknown with no answer stays unanswered.
    #[test]
    fn cred_unknown_holds_the_last_answer_for_one_ttl_then_drops() {
        let t0 = std::time::Instant::now();
        let ttl = CRED_TEST_TTL;
        let present = fold_cred_memo(None, CredState::Present, t0, ttl);
        assert_eq!(present.map(|m| m.present), Some(true));
        let held = fold_cred_memo(present, CredState::Unknown, t0 + ttl, ttl);
        assert_eq!(held.map(|m| m.present), Some(true), "first Unknown holds");
        let still = fold_cred_memo(held, CredState::Unknown, t0 + ttl + ttl / 2, ttl);
        assert_eq!(still.map(|m| m.present), Some(true), "held within one TTL");
        assert_eq!(
            fold_cred_memo(still, CredState::Unknown, t0 + ttl + ttl, ttl),
            None,
            "unknown for a whole TTL drops the answer"
        );
        assert_eq!(
            fold_cred_memo(present, CredState::Absent, t0 + ttl, ttl).map(|m| m.present),
            Some(false),
            "a definitive Absent retracts immediately"
        );
        assert_eq!(fold_cred_memo(None, CredState::Unknown, t0, ttl), None);
        let recovered = fold_cred_memo(held, CredState::Present, t0 + ttl + ttl / 2, ttl);
        assert_eq!(
            recovered,
            Some(CredMemo {
                present: true,
                unknown_since: None
            }),
            "an answer after an Unknown resets the hold window"
        );
    }

    /// gh's config lookup order, and the one-bit read of `hosts.yml`.
    #[test]
    fn gh_hosts_lookup_order_and_one_line_match() {
        let base = PathBuf::from("base");
        let mut env = CredProbeEnv {
            home: Some(base.join("home")),
            appdata: Some(base.join("appdata")),
            xdg_config_home: Some(base.join("xdg")),
            gh_config_dir: Some(base.join("ghcfg")),
            windows: true,
            ..CredProbeEnv::default()
        };
        assert_eq!(
            gh_hosts_file(&env),
            Some(base.join("ghcfg").join("hosts.yml"))
        );
        env.gh_config_dir = None;
        assert_eq!(
            gh_hosts_file(&env),
            Some(base.join("xdg").join("gh").join("hosts.yml"))
        );
        env.xdg_config_home = None;
        assert_eq!(
            gh_hosts_file(&env),
            Some(base.join("appdata").join("GitHub CLI").join("hosts.yml"))
        );
        env.appdata = None;
        assert_eq!(
            gh_hosts_file(&env),
            None,
            "Windows without APPDATA is unlocatable"
        );
        env.windows = false;
        assert_eq!(
            gh_hosts_file(&env),
            Some(
                base.join("home")
                    .join(".config")
                    .join("gh")
                    .join("hosts.yml")
            )
        );
        env.home = None;
        assert_eq!(gh_login_config(&env), GhLogin::Unlocatable);

        assert!(hosts_yml_has_github_login(b"github.com:\n    user: x\n"));
        assert!(hosts_yml_has_github_login(
            b"ghe.example:\n  u: y\ngithub.com:\n"
        ));
        assert!(
            !hosts_yml_has_github_login(b"  github.com:\n"),
            "indented is not a key line"
        );
        assert!(!hosts_yml_has_github_login(
            b"ghe.example:\n  host: github.com:\n"
        ));
        assert!(!hosts_yml_has_github_login(b""));

        let tmp = tempfile::tempdir().unwrap();
        let env = hermetic_cred_env(tmp.path());
        assert_eq!(gh_login_config(&env), GhLogin::None, "no file is no login");
        plant_gh_hosts(tmp.path(), false);
        assert_eq!(gh_login_config(&env), GhLogin::None);
        plant_gh_hosts(tmp.path(), true);
        let verdict = gh_login_config(&env);
        assert_eq!(verdict, GhLogin::Configured);
        assert!(!format!("{verdict:?}").contains(CRED_FAKE_SECRET));
    }

    /// The aws 253 split reads PRESENCE only: the files' existence, or the
    /// three pointer variables being set.
    #[test]
    fn aws_config_is_presence_only() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = hermetic_cred_env(tmp.path());
        assert!(!aws_has_config(&env), "an empty home has no aws config");
        let setters: [fn(&mut CredProbeEnv); 3] = [
            |e| e.aws_profile_set = true,
            |e| e.aws_config_file_set = true,
            |e| e.aws_shared_credentials_file_set = true,
        ];
        for set in setters {
            let mut e = env.clone();
            set(&mut e);
            assert!(aws_has_config(&e));
        }
        std::fs::create_dir_all(tmp.path().join(".aws")).unwrap();
        assert!(!aws_has_config(&env), "an empty ~/.aws is not a config");
        std::fs::write(
            tmp.path().join(".aws").join("credentials"),
            CRED_FAKE_SECRET,
        )
        .unwrap();
        assert!(aws_has_config(&env));
        std::fs::remove_file(tmp.path().join(".aws").join("credentials")).unwrap();
        std::fs::write(tmp.path().join(".aws").join("config"), "[default]\n").unwrap();
        assert!(aws_has_config(&env));
        env.home = None;
        assert!(
            aws_has_config(&env),
            "no home: cannot tell, so never an Absent"
        );
    }

    /// The child a probe runs gets the token variables REMOVED, aws's pager
    /// and gh's prompts off — pinned through the command's own env table.
    #[test]
    fn cred_probe_command_withholds_tokens_and_disables_prompts() {
        let cmd = cred_probe_command(std::path::Path::new("gh"), &["auth", "status"]);
        let envs: std::collections::HashMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for name in CRED_PROBE_WITHHELD_ENV {
            assert_eq!(
                envs.get(name),
                Some(&None),
                "{name} must be withheld from the probe"
            );
        }
        for name in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
        ] {
            assert!(
                CRED_PROBE_WITHHELD_ENV.contains(&name),
                "{name} is in the census's set"
            );
        }
        assert_eq!(envs.get("AWS_PAGER"), Some(&Some(String::new())));
        assert_eq!(envs.get("GH_PROMPT_DISABLED"), Some(&Some("1".to_string())));
    }

    /// The marker rides whenever the family RAN — even when every probe was
    /// Unknown — and never before it ran.
    #[test]
    fn cred_family_marker_rides_even_when_every_probe_is_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        plant_gh_hosts(tmp.path(), true);
        let mut env = hermetic_cred_env(tmp.path());
        env.gh = Some(write_cred_shim(&bin, "gh", Shim::Exit(1)));
        env.aws = Some(write_cred_shim(&bin, "aws", Shim::Exit(255)));

        let mut state = CredFamilyState::new();
        assert!(state.advertised().is_empty(), "unprobed advertises nothing");
        let (caps, _) = cred_payload_capabilities(&state);
        assert!(!caps.iter().any(|c| c == CRED_PROBES_MARKER));

        cred_tick(&mut state, &env, std::time::Instant::now());
        assert_eq!(state.advertised(), vec![CRED_PROBES_MARKER.to_string()]);
        let (caps, _) = cred_payload_capabilities(&state);
        assert_eq!(caps, vec!["os:linux", "probes:cred"]);
    }

    /// The no-leak test (D2 / Risks "A probe that leaks"): both shims print
    /// the fake secret on stdout AND stderr, and gh's `hosts.yml` carries it
    /// as an `oauth_token`. Nothing the family logs, sends or renders may
    /// contain it — checked on the captured `tracing` output (TRACE level),
    /// the serialized heartbeat payload, the state's Debug rendering and the
    /// panic boundary. The log assertion is anti-vacuous: the capture must
    /// hold the family's own `cred:gh` line.
    #[test]
    fn cred_probe_shim_secret_never_reaches_logs_payload_or_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        plant_gh_hosts(tmp.path(), true);
        let mut env = hermetic_cred_env(tmp.path());
        // The gh shim also reports where its stdout/stderr point, so a
        // regression from `Stdio::null()` to `inherit()` / a pipe fails here
        // even though the secret would then only reach the test's own output.
        let stdio_report = tmp.path().join("gh-stdio-report.txt");
        #[cfg(any(windows, target_os = "linux"))]
        {
            env.gh = Some(write_stdio_report_shim(&bin, "gh", &stdio_report));
            // The Windows report spins up PowerShell + Add-Type.
            env.budget = Duration::from_secs(90);
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = &stdio_report;
            env.gh = Some(write_cred_shim(&bin, "gh", Shim::Exit(0)));
        }
        env.aws = Some(write_cred_shim(&bin, "aws", Shim::Exit(254)));

        let (outcome, logs) = capture_cred_logs(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut state = CredFamilyState::new();
                cred_tick(&mut state, &env, std::time::Instant::now());
                // Exit 1 with the secret-bearing hosts.yml: the streaming scan.
                env.gh = Some(write_cred_shim(&bin, "gh-again", Shim::Exit(1)));
                let gh_again = probe_gh(&env);
                (state, gh_again)
            }))
        });
        let (state, gh_again) = match outcome {
            Ok(v) => v,
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                assert!(
                    !msg.contains(CRED_FAKE_SECRET),
                    "a panic message carried the probe's secret"
                );
                panic!("the cred family panicked: {msg}");
            }
        };
        assert_eq!(
            gh_again,
            CredState::Unknown,
            "exit 1 with a configured login"
        );

        let (caps, wire) = cred_payload_capabilities(&state);
        assert_eq!(caps, vec!["os:linux", "probes:cred", "cred:gh"]);

        #[cfg(any(windows, target_os = "linux"))]
        {
            let report = std::fs::read_to_string(&stdio_report)
                .expect("anti-vacuity: the gh shim must have written its stdio report");
            let lines: Vec<&str> = report.lines().map(str::trim).collect();
            // Two invocations: the value-free `--active` capability check,
            // then (the shim accepting it) the `--active` status probe.
            let args: Vec<&str> = lines
                .iter()
                .copied()
                .filter(|l| l.starts_with("args="))
                .collect();
            assert_eq!(
                args,
                vec![
                    "args=auth status --active --help",
                    "args=auth status --active --hostname github.com"
                ],
                "gh must be capability-checked, then probed as \
                 `auth status --active --hostname github.com`, got {report:?}"
            );
            #[cfg(target_os = "linux")]
            for fd in ["fd1", "fd2"] {
                let prefix = format!("{fd}=");
                let seen: Vec<&str> = lines
                    .iter()
                    .copied()
                    .filter(|l| l.starts_with(&prefix))
                    .collect();
                assert_eq!(
                    seen.len(),
                    2,
                    "one {fd} line per invocation, got {report:?}"
                );
                assert!(
                    seen.iter().all(|l| *l == format!("{fd}=/dev/null")),
                    "every probe child's {fd} must be the null device, got {report:?}"
                );
            }
            #[cfg(windows)]
            {
                let handles: Vec<&&str> = lines.iter().filter(|l| l.starts_with("type=")).collect();
                assert_eq!(
                    handles.len(),
                    4,
                    "one stdout + one stderr line per invocation expected, got {report:?}"
                );
                for h in handles {
                    assert_eq!(
                        *h, "type=2 console=False",
                        "the probe child's stdout/stderr must be the NUL device \
                         (FILE_TYPE_CHAR, no console mode), got {report:?}"
                    );
                }
            }
        }

        assert!(
            logs.contains("cred:gh"),
            "anti-vacuity: the capture must hold the family's own log line, got {logs:?}"
        );
        for (surface, text) in [
            ("log", logs.clone()),
            ("heartbeat payload", wire.clone()),
            ("state Debug", format!("{state:?}")),
            ("verdict Debug", format!("{gh_again:?}")),
            ("probe env Debug", format!("{env:?}")),
        ] {
            assert!(
                !text.contains(CRED_FAKE_SECRET) && !text.contains("FAKE-SECRET"),
                "the probe's secret reached the {surface}: {text}"
            );
        }
    }

    /// ARMING (enters through the heartbeat builder): `aws` present and
    /// answering, then ABSENT from PATH — the next payload retracts
    /// `cred:aws-sts` while keeping the marker. Then the 253-with-no-config
    /// arm retracts the same way.
    #[test]
    fn cred_absent_aws_retracts_on_next_heartbeat_payload() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut env = hermetic_cred_env(tmp.path());
        env.aws = Some(write_cred_shim(&bin, "aws", Shim::Exit(0)));

        let t0 = std::time::Instant::now();
        let mut state = CredFamilyState::new();
        cred_tick(&mut state, &env, t0);
        let (caps, _) = cred_payload_capabilities(&state);
        assert_eq!(caps, vec!["os:linux", "probes:cred", "cred:aws-sts"]);

        // aws uninstalled: not on PATH is a definitive Absent.
        env.aws = None;
        cred_tick(&mut state, &env, t0 + CRED_TEST_TTL);
        let (caps, wire) = cred_payload_capabilities(&state);
        assert_eq!(
            caps,
            vec!["os:linux", "probes:cred"],
            "an Absent must retract on the next payload, got {wire}"
        );

        // Back, answering, then 253 with nothing configured: Absent again.
        env.aws = Some(write_cred_shim(&bin, "aws", Shim::Exit(0)));
        cred_tick(&mut state, &env, t0 + CRED_TEST_TTL * 2);
        assert!(state
            .advertised()
            .iter()
            .any(|c| c == CRED_AWS_STS_CAPABILITY));
        env.aws = Some(write_cred_shim(&bin, "aws253", Shim::Exit(253)));
        cred_tick(&mut state, &env, t0 + CRED_TEST_TTL * 3);
        let (caps, _) = cred_payload_capabilities(&state);
        assert_eq!(caps, vec!["os:linux", "probes:cred"]);
    }

    /// ARMING (enters through the heartbeat builder): a probe that HANGS past
    /// its budget is killed and reads Unknown; the last answer is held for one
    /// TTL (and the family is not re-probed inside it), then dropped.
    #[test]
    fn cred_hung_probe_holds_one_ttl_then_drops() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut env = hermetic_cred_env(tmp.path());
        env.aws = Some(write_cred_shim(&bin, "aws", Shim::Exit(0)));

        let t0 = std::time::Instant::now();
        let mut state = CredFamilyState::new();
        cred_tick(&mut state, &env, t0);
        assert!(state
            .advertised()
            .iter()
            .any(|c| c == CRED_AWS_STS_CAPABILITY));

        env.aws = Some(write_cred_shim(&bin, "aws-hang", Shim::Hang));
        env.budget = Duration::from_millis(600);
        let started = std::time::Instant::now();
        assert_eq!(probe_aws_sts(&env), CredState::Unknown, "a hang is Unknown");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the hung probe must be killed at its budget"
        );

        cred_tick(&mut state, &env, t0 + CRED_TEST_TTL);
        let (caps, _) = cred_payload_capabilities(&state);
        assert_eq!(
            caps,
            vec!["os:linux", "probes:cred", "cred:aws-sts"],
            "the first Unknown holds the last answer"
        );
        // Inside the TTL the family is not re-run, so nothing moves.
        cred_tick(&mut state, &env, t0 + CRED_TEST_TTL + CRED_TEST_TTL / 2);
        assert!(state
            .advertised()
            .iter()
            .any(|c| c == CRED_AWS_STS_CAPABILITY));

        cred_tick(&mut state, &env, t0 + CRED_TEST_TTL * 2);
        let (caps, _) = cred_payload_capabilities(&state);
        assert_eq!(
            caps,
            vec!["os:linux", "probes:cred"],
            "unknown for a whole TTL drops the token; the marker stays"
        );
    }

    /// `svc:imagegen` rides the heartbeat's host set exactly when the image
    /// probe's verdict is positive (plan
    /// `2026-10-13-image-generation-and-visual-judgment`, Phase 25). The
    /// verdict is forced on this test's thread, so this pins the WIRING into
    /// `host_capabilities`, independent of whether this host runs llama-swap;
    /// the probe's own verdicts are tested in `fleet::imagegen_probe`.
    #[test]
    fn host_capabilities_append_the_imagegen_probe() {
        let token = imagegen_probe::IMAGEGEN_CAPABILITY;
        imagegen_probe::force_verdict_for_test(Some(true));
        let with = host_capabilities();
        imagegen_probe::force_verdict_for_test(Some(false));
        let without = host_capabilities();
        imagegen_probe::force_verdict_for_test(None);
        assert!(
            with.iter().any(|c| c == token),
            "a positive image probe must advertise {token}, got {with:?}"
        );
        assert!(
            !without.iter().any(|c| c == token),
            "a negative image probe must advertise nothing, got {without:?}"
        );
        assert!(
            with.iter()
                .any(|c| c == &format!("os:{}", current_os_label())),
            "the token is appended to the host facts, never in place of them"
        );
        // And it reaches the heartbeat's vector whether or not CI-node mode is on.
        for ci in [false, true] {
            assert!(build_device_capabilities(ci, &[], &with)
                .iter()
                .any(|c| c == token));
        }
    }

    /// `device:android` rides the heartbeat's host set exactly when the adb
    /// scanner's last pass counts a reachable device (plan
    /// `2026-12-09-a-phone-bound-verification-is-dispatched-to-boxes-with-no-android-device`,
    /// Phase 1). The snapshot is forced on this test's thread, so this pins the
    /// WIRING, independent of whether a phone is attached to this host.
    #[test]
    fn host_capabilities_append_the_android_device_probe() {
        let token = android_device_probe::ANDROID_DEVICE_CAPABILITY;
        android_device_probe::force_ready_for_test(Some(1));
        let with = host_capabilities();
        android_device_probe::force_ready_for_test(Some(0));
        let without = host_capabilities();
        android_device_probe::force_ready_for_test(None);
        assert!(
            with.iter().any(|c| c == token),
            "a reachable device must advertise {token}, got {with:?}"
        );
        assert!(
            !without.iter().any(|c| c == token),
            "no reachable device must advertise nothing, got {without:?}"
        );
        for ci in [false, true] {
            assert!(build_device_capabilities(ci, &[], &with)
                .iter()
                .any(|c| c == token));
        }
    }

    /// The heartbeat runs the host probes on the blocking pool, never inline
    /// on its async worker: `host_capabilities` blocks on a cache miss (a
    /// `docker version` fork, the image probe's HTTP request, a bounded
    /// `nvidia-smi` run), and the heartbeat reaches it through
    /// `heartbeat_device_capabilities`. A source contract, because a blocking
    /// call inline in an async fn compiles and passes every behavioural test
    /// while it stalls a runtime worker.
    ///
    /// Only the PRODUCTION half of the file is scanned (cut at the test module
    /// header, via `prod_part`), so the string literals in this test can never
    /// satisfy or trip it. Whitespace is squeezed out so a rustfmt rewrap does
    /// not hide a call. The body must make exactly ONE call that reaches the
    /// host probes, the blocking-pool assembly of the capability base,
    /// `spawn_blocking_tracked(move || heartbeat_device_capabilities(..))`.
    /// With that call cut out, the rest must not call
    /// `heartbeat_device_capabilities`, `heartbeat_capabilities`,
    /// `host_capabilities`, or the blocking probes those wrap,
    /// `slow_host_probes`, the image probe's `capability_tokens` and the GPU
    /// probe's `host_gpus_for_capabilities` / `host_gpus_cached`. A name
    /// counts as a call only where it is not the tail of a longer identifier
    /// ([`calls_fn`]), so the heartbeat's own `skill_capability_tokens(...)`
    /// is not mistaken for the image probe, while `imagegen_probe::capability_tokens(`
    /// and a bare `capability_tokens(` after a `use` both are caught.
    #[test]
    fn heartbeat_runs_the_host_probes_on_the_blocking_pool() {
        let src = include_str!("fleet.rs");
        let prod = prod_part(src);
        assert!(
            prod.len() < src.len(),
            "the test module header must be found"
        );
        let (_, from_fn) = prod
            .split_once("pub async fn heartbeat_to_coord(")
            .expect("heartbeat_to_coord is defined in fleet.rs");
        let (body, _) = from_fn
            .split_once("\n}\n")
            .expect("heartbeat_to_coord ends");
        let body = squeezed(body);
        // The ONE sanctioned call that reaches the host probes: the capability
        // base, assembled on the blocking pool.
        let offload = "spawn_blocking_tracked(move||heartbeat_device_capabilities(ci_enabled,&repo_allowlist))";
        assert_eq!(
            body.matches(offload).count(),
            1,
            "heartbeat_to_coord must assemble its capability base exactly once, via \
             spawn_blocking_tracked(move || heartbeat_device_capabilities(ci_enabled, &repo_allowlist))"
        );
        let rest = body.replacen(offload, "", 1);
        for inline in [
            "heartbeat_device_capabilities",
            "heartbeat_capabilities",
            "host_capabilities",
            "capability_tokens",
            "host_gpus_for_capabilities",
            "host_gpus_cached",
            "slow_host_probes",
            "claude_code_probe",
        ] {
            assert!(
                !calls_fn(&rest, inline),
                "heartbeat_to_coord must not call {inline}(..) inline on its async worker"
            );
        }
        // The matcher itself: a path-qualified or bare call counts; a longer
        // identifier ending in the name does not.
        assert!(calls_fn(
            "x=imagegen_probe::capability_tokens();",
            "capability_tokens"
        ));
        assert!(calls_fn(
            "x.extend(capability_tokens());",
            "capability_tokens"
        ));
        assert!(!calls_fn(
            "x.extend(skill_capability_tokens(a,b));",
            "capability_tokens"
        ));
        assert!(!calls_fn(
            "spawn_blocking_tracked(host_capabilities)",
            "host_capabilities"
        ));
    }

    /// True when `src` contains `name(` where `name` is a whole identifier, not
    /// the tail of a longer one (`skill_capability_tokens(` does not call
    /// `capability_tokens`). A `::` path prefix still counts as a call.
    fn calls_fn(src: &str, name: &str) -> bool {
        let needle = format!("{name}(");
        src.match_indices(&needle).any(|(at, _)| {
            src.get(..at)
                .and_then(|before| before.chars().next_back())
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
        })
    }

    /// PATH resolution must not hallucinate. A name that cannot exist
    /// resolves to false; on unix `sh` is guaranteed present.
    #[test]
    fn binary_on_path_resolves_only_real_executables() {
        assert!(!binary_on_path("qontinui-definitely-not-a-real-binary-xyz"));
        #[cfg(unix)]
        assert!(binary_on_path("sh"), "`sh` must resolve on any unix PATH");
    }

    /// Windows PATH semantics: an extensionless file beside `gh.cmd` (an MSYS
    /// shell script `CreateProcess` cannot run) never wins — even when it
    /// sits in an EARLIER directory; a name already carrying a `PATHEXT`
    /// extension resolves as given; and Unix semantics stay bare-name.
    /// Platform-independent: `pathext` selects the semantics.
    #[test]
    fn path_resolution_prefers_pathext_and_skips_unspawnable_bare_names() {
        let tmp = tempfile::tempdir().unwrap();
        let early = tmp.path().join("early");
        let late = tmp.path().join("late");
        std::fs::create_dir_all(&early).unwrap();
        std::fs::create_dir_all(&late).unwrap();
        let make = |p: PathBuf| {
            std::fs::write(&p, "x").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            p
        };
        let bare_early = make(early.join("gh"));
        let bare_late = make(late.join("gh"));
        let cmd_late = make(late.join("gh.cmd"));
        // Lowercase so the joined candidate names match on a case-sensitive
        // filesystem too; Windows matches either case.
        let exts: Vec<String> = [".com", ".exe", ".bat", ".cmd"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let dirs = || vec![early.clone(), late.clone()];

        assert_eq!(
            resolve_in_dirs("gh", dirs(), Some(&exts)),
            Some(cmd_late.clone()),
            "Windows: the bare `gh` files must be skipped for `gh.cmd`"
        );
        assert_ne!(
            resolve_in_dirs("gh", dirs(), Some(&exts)),
            Some(bare_early.clone())
        );
        assert_ne!(resolve_in_dirs("gh", dirs(), Some(&exts)), Some(bare_late));
        assert_eq!(
            resolve_in_dirs("gh.cmd", dirs(), Some(&exts)),
            Some(cmd_late.clone()),
            "a name with a PATHEXT extension resolves as given"
        );
        assert_eq!(
            resolve_in_dirs("aws", dirs(), Some(&exts)),
            None,
            "nothing spawnable is nothing"
        );
        assert_eq!(
            resolve_in_dirs("gh", dirs(), None),
            Some(bare_early),
            "Unix semantics: the first bare executable"
        );
    }

    /// W2: a probe that overruns its budget is killed TOGETHER WITH its
    /// grandchildren (a `.cmd` shim's real CLI), not just the direct child.
    #[test]
    fn cred_probe_overrun_kills_the_whole_process_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("grandchild.pid");
        #[cfg(windows)]
        let (shim, budget) = {
            let path = tmp.path().join("aws.cmd");
            std::fs::write(
                &path,
                format!(
                    "@echo off\r\n\
                     \"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoProfile -NonInteractive -Command \"Set-Content -LiteralPath '{}' -Value $PID; Start-Sleep -Seconds 120\"\r\n\
                     exit /b 0\r\n",
                    pid_file.display()
                ),
            )
            .unwrap();
            (path, Duration::from_secs(20))
        };
        #[cfg(not(windows))]
        let (shim, budget) = {
            let path = tmp.path().join("aws");
            write_executable_script(
                &path,
                &format!(
                    "#!/bin/sh\nsleep 120 &\necho $! >'{}'\nwait\n",
                    pid_file.display()
                ),
            );
            (path, Duration::from_secs(2))
        };

        let exit = command_exit_within(cred_probe_command(&shim, &AWS_STS_ARGS), budget);
        assert_eq!(exit, ProbeExit::TimedOut);
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("anti-vacuity: the grandchild must have recorded its pid before the kill")
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while crate::process_capture::health::pid_alive(pid) && !grandchild_is_zombie(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "grandchild pid {pid} survived the probe's overrun kill"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// A killed-but-unreaped process still answers `kill(pid, 0)`; on Linux
    /// read its state so a zombie awaiting its reaper counts as dead.
    fn grandchild_is_zombie(_pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string(format!("/proc/{_pid}/stat"))
                .ok()
                .and_then(|s| {
                    s.rsplit_once(')')
                        .map(|(_, rest)| rest.trim_start().starts_with('Z'))
                })
                .unwrap_or(false)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// M2: the gh probe scopes to the ACTIVE account.
    #[test]
    fn gh_probe_args_scope_to_the_active_account() {
        assert_eq!(
            GH_AUTH_STATUS_ARGS,
            ["auth", "status", "--active", "--hostname", "github.com"]
        );
        assert_eq!(
            GH_AUTH_STATUS_LEGACY_ARGS,
            ["auth", "status", "--hostname", "github.com"]
        );
        assert_eq!(
            GH_ACTIVE_FLAG_CHECK_ARGS,
            ["auth", "status", "--active", "--help"]
        );
    }

    /// A gh shim that appends `args=<argv>` to `log` per run, prints the fake
    /// secret, and exits 1 when handed `--active` unless `accepts_active` (an
    /// older gh rejecting the unknown flag); otherwise exits 0.
    fn write_gh_active_shim(
        dir: &std::path::Path,
        name: &str,
        accepts_active: bool,
        log: &std::path::Path,
    ) -> PathBuf {
        #[cfg(windows)]
        {
            let path = dir.join(format!("{name}.cmd"));
            let refuse = if accepts_active {
                String::new()
            } else {
                "for %%a in (%*) do if \"%%~a\"==\"--active\" exit /b 1\r\n".to_string()
            };
            let body = format!(
                "@echo off\r\n\
                 >>\"{log}\" echo args=%*\r\n\
                 echo {CRED_FAKE_SECRET}\r\n\
                 echo {CRED_FAKE_SECRET} 1>&2\r\n\
                 {refuse}\
                 exit /b 0\r\n",
                log = log.display(),
            );
            std::fs::write(&path, body).unwrap();
            path
        }
        #[cfg(not(windows))]
        {
            let path = dir.join(name);
            let refuse = if accepts_active {
                String::new()
            } else {
                "for a in \"$@\"; do [ \"$a\" = --active ] && exit 1; done\n".to_string()
            };
            let body = format!(
                "#!/bin/sh\n\
                 echo \"args=$*\" >>'{log}'\n\
                 echo {CRED_FAKE_SECRET}\n\
                 echo {CRED_FAKE_SECRET} >&2\n\
                 {refuse}\
                 exit 0\n",
                log = log.display(),
            );
            write_executable_script(&path, &body);
            path
        }
    }

    fn gh_shim_invocations(log: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .expect("anti-vacuity: the gh shim must have logged its invocations")
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    /// W-1: a gh that rejects `--active` is detected by the
    /// value-free capability check and probed with the LEGACY args: exit 0
    /// there reads Present, not the Unknown-forever an `--active` exit 1
    /// would give. The bit is memoized: a second probe skips the check.
    #[test]
    fn gh_without_active_flag_falls_back_to_legacy_args() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        plant_gh_hosts(tmp.path(), true);
        let log = tmp.path().join("gh-old.log");
        let mut env = hermetic_cred_env(tmp.path());
        env.gh = Some(write_gh_active_shim(&bin, "gh", false, &log));

        assert_eq!(probe_gh(&env), CredState::Present);
        assert_eq!(
            gh_shim_invocations(&log),
            vec![
                "args=auth status --active --help",
                "args=auth status --hostname github.com",
            ],
            "an old gh must be capability-checked, then probed WITHOUT `--active`"
        );

        assert_eq!(probe_gh(&env), CredState::Present);
        let calls = gh_shim_invocations(&log);
        assert_eq!(
            calls.len(),
            3,
            "the `--active` bit is cached for one HOST_PROBE_TTL: no second capability check, got {calls:?}"
        );
        assert_eq!(calls[2], "args=auth status --hostname github.com");
    }

    /// W-1: a gh that knows `--active` is probed with it.
    #[test]
    fn gh_with_active_flag_uses_active_args() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        plant_gh_hosts(tmp.path(), true);
        let log = tmp.path().join("gh-new.log");
        let mut env = hermetic_cred_env(tmp.path());
        env.gh = Some(write_gh_active_shim(&bin, "gh", true, &log));

        assert_eq!(probe_gh(&env), CredState::Present);
        assert_eq!(
            gh_shim_invocations(&log),
            vec![
                "args=auth status --active --help",
                "args=auth status --active --hostname github.com",
            ],
        );
    }

    /// S-2: `PATHEXT` set but yielding no extension falls back to the
    /// default list instead of making every tool read not-on-PATH.
    #[test]
    fn empty_pathext_falls_back_to_the_default_list() {
        let default: Vec<String> = [".COM", ".EXE", ".BAT", ".CMD"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(parse_pathext(None), default, "unset");
        assert_eq!(parse_pathext(Some("")), default, "set but empty");
        assert_eq!(parse_pathext(Some(";;")), default, "only separators");
        assert_eq!(parse_pathext(Some(" ; ")), default, "only whitespace");
        assert_eq!(
            parse_pathext(Some(".EXE;;.PS1")),
            vec![".EXE".to_string(), ".PS1".to_string()],
            "a real value is kept, empties dropped"
        );

        // End to end: the fallback list still resolves a `.cmd` tool.
        let tmp = tempfile::tempdir().unwrap();
        let tool = tmp.path().join("gh.cmd");
        std::fs::write(&tool, "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let exts: Vec<String> = parse_pathext(Some(""))
            .into_iter()
            .map(|e| e.to_ascii_lowercase())
            .collect();
        assert_eq!(
            resolve_in_dirs("gh", vec![tmp.path().to_path_buf()], Some(&exts)),
            Some(tool)
        );
    }

    // ---- auto-fresh: refusing to call nothing a build ----

    /// A `pull_build` app carrying the given commands. Only the fields
    /// `execute_build_and_restart` reads are meaningful.
    fn build_app(build: Option<&str>, start: Option<&str>) -> qontinui_types::apps::App {
        qontinui_types::apps::App {
            app_id: "test-app".into(),
            repo_root: std::env::temp_dir().to_string_lossy().to_string(),
            ui_bridge_url: "http://localhost:3001".into(),
            display_name: "Test App".into(),
            created_at_ms: 0,
            last_seen_at_ms: 0,
            auth_required: false,
            red_threshold: 0.5,
            yellow_threshold: 0.8,
            update_strategy: "pull_build".into(),
            build_command: build.map(str::to_string),
            start_command: start.map(str::to_string),
        }
    }

    #[test]
    fn execute_build_refuses_when_no_command_is_configured() {
        // The false-fresh state reached WITHOUT any empty string: both columns
        // NULL. This used to return Ok(()), which `process_auto_fresh_app`
        // writes as freshness="fresh" at the freshly-pulled SHA — a host
        // advertising itself to the `fresh_only` dispatcher as running the
        // latest code while it still serves the previous artifact.
        let err = execute_build_and_restart(&build_app(None, None), "test-app")
            .expect_err("a pull_build app with no command must not report success");
        assert!(
            err.contains("no build_command or start_command"),
            "the error must name the misconfiguration; got: {err}"
        );
    }

    #[test]
    fn execute_build_refuses_a_blank_command() {
        // The other route in: a STORED blank. `cmd /C ""` and `sh -c '   '`
        // both exit 0, so the exit-status check alone passed it as a build.
        // `normalize_command` now keeps blanks out of the table, but rows that
        // predate it exist and qontinui-web writes this table directly.
        for (build, start) in [
            (Some(""), None),
            (Some("   "), None),
            (None, Some("")),
            (Some("  "), Some("\t")),
        ] {
            let err = execute_build_and_restart(&build_app(build, start), "test-app")
                .expect_err("a blank command must not report success");
            assert!(
                err.contains("no build_command or start_command"),
                "blank ({build:?}, {start:?}) must be treated as absent; got: {err}"
            );
        }
    }

    #[test]
    fn execute_build_proceeds_when_a_real_command_exists() {
        // Sanity in the other direction: a genuine command is NOT refused. It
        // runs (in temp_dir) and its own exit status decides the outcome — the
        // point here is only that it gets past the refusal.
        let app = build_app(Some("echo auto-fresh-ok"), None);
        assert!(
            execute_build_and_restart(&app, "test-app").is_ok(),
            "a real command must not be refused"
        );
    }

    // =========================================================================
    // Fleet-skill bundle parity backstop
    //
    // These tests exist to prove the check can FAIL, not that it can pass. A
    // backstop nobody has watched go red is indistinguishable from one that is
    // wired to nothing, which is the vacuous-assertion class the plan behind
    // this code is about. So the three verdicts are pinned explicitly — a
    // drifted pair reddens, a matched pair goes green, and a MISSING tree comes
    // back UNKNOWN rather than green — and every partial-read state that could
    // silently degrade into a pass has its own test.
    // =========================================================================

    /// Build a skill tree on disk under `root`: `(relative path, contents)`.
    fn write_skill_tree(root: &std::path::Path, files: &[(&str, &str)]) {
        for (rel, body) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().expect("a skill file has a parent"))
                .expect("create_dir_all");
            std::fs::write(&path, body).expect("write");
        }
    }

    fn tree_of(files: &[(&str, &str)]) -> std::collections::BTreeMap<String, Vec<u8>> {
        files
            .iter()
            .map(|(rel, body)| (rel.to_string(), body.as_bytes().to_vec()))
            .collect()
    }

    /// The absolute path a remedy will name, built the way `remedy_for` builds
    /// it — by pushing components — so the EXPECTATION carries the host's own
    /// separator instead of a hard-coded `/`.
    ///
    /// Four of these tests were written with `/` baked into the expected string.
    /// They passed on Linux and failed on windows-latest with
    /// `left: "cp -f '/ws/src\a skill\SKILL.md'"` against
    /// `right: "cp -f '/ws/src/a skill/SKILL.md'"` — the production code was
    /// right and the test was wrong, on the exact platform the separator
    /// handling exists for. A test that can only pass on the author's OS is not
    /// evidence about the other one.
    fn expected_path(root: &str, rel: &str) -> String {
        let mut p = std::path::PathBuf::from(root);
        for part in rel.split('/') {
            p.push(part);
        }
        p.display().to_string()
    }

    fn skill_tree_of(files: &[(&str, &str)]) -> SkillTree {
        SkillTree {
            files: tree_of(files),
            unwalked: Vec::new(),
        }
    }

    /// The shape measured live on 2026-09-07 (coord dossier `aacecc15`): 15
    /// config-side files across 10 skills, 14 bundled across 9, with three
    /// shared files differing and one whole skill unbundled.
    const LIVE_SOURCE: &[(&str, &str)] = &[
        ("coord-revive/SKILL.md", "L5 /agents/credential is LIVE\n"),
        (
            "coord-revive/coord-revive.sh",
            "#!/usr/bin/env bash\nl5_live\n",
        ),
        ("pr-status/pr-status.sh", "#!/usr/bin/env bash\nfresh\n"),
        ("pr-status/SKILL.md", "unchanged\n"),
        ("adopt-wip/SKILL.md", "a skill the runner does not bundle\n"),
    ];
    const LIVE_BUNDLE: &[(&str, &str)] = &[
        (
            "coord-revive/SKILL.md",
            "L5 /agents/credential is ROUTE_ABSENT\n",
        ),
        (
            "coord-revive/coord-revive.sh",
            "#!/usr/bin/env bash\nl5_absent\n",
        ),
        ("pr-status/pr-status.sh", "#!/usr/bin/env bash\nstale\n"),
        ("pr-status/SKILL.md", "unchanged\n"),
    ];

    /// RED. The live 2026-09-07 drift shape must be reported as drift, with one
    /// violation per differing file and no more.
    #[test]
    fn skill_parity_reddens_on_the_measured_live_drift() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        let bundle = dir.path().join("bundle");
        write_skill_tree(&source, LIVE_SOURCE);
        write_skill_tree(&bundle, LIVE_BUNDLE);

        let verdict = skill_parity_verdict(read_skill_tree(&source), read_skill_tree(&bundle));
        match &verdict {
            SkillParityVerdict::Drifted {
                violations,
                compared,
                notes,
            } => {
                let named: Vec<&str> = violations.iter().map(|v| v.rel.as_str()).collect();
                assert_eq!(
                    named,
                    vec![
                        "coord-revive/SKILL.md",
                        "coord-revive/coord-revive.sh",
                        "pr-status/pr-status.sh",
                    ],
                    "exactly the differing files, and no identical one"
                );
                assert!(
                    violations
                        .iter()
                        .all(|v| v.kind == SkillParityViolationKind::Drifted),
                    "all three have a source file; none is NoSource: {violations:#?}"
                );
                assert_eq!(*compared, 4, "four files are bundled");
                // The unbundled skill is a NOTE, not a violation — not bundling
                // a skill is a choice. Pinned in both directions so a later
                // change cannot quietly promote or drop it.
                assert_eq!(notes.unbundled, vec!["adopt-wip".to_string()]);
                assert!(
                    notes.unreachable.is_empty(),
                    "every bundled skill's source files are all bundled here: {notes:#?}"
                );
            }
            other => panic!("expected Drifted, got {other:#?}"),
        }
        assert_eq!(verdict.doctor_state(), "DEGRADED");
        assert!(
            verdict.reason().contains("pr-status/pr-status.sh"),
            "the doctor's one-line reason must name the finding: {}",
            verdict.reason()
        );
    }

    /// GREEN. The same trees, reconciled, must go quiet — and the note must
    /// survive, because an unbundled skill is not a reason to withhold a pass.
    #[test]
    fn skill_parity_greens_on_a_matched_pair() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        let bundle = dir.path().join("bundle");
        write_skill_tree(&source, LIVE_SOURCE);
        // Copy the source forward — the ONLY direction this check ever sanctions.
        let reconciled: Vec<(&str, &str)> = LIVE_SOURCE
            .iter()
            .filter(|(rel, _)| LIVE_BUNDLE.iter().any(|(b, _)| b == rel))
            .copied()
            .collect();
        write_skill_tree(&bundle, &reconciled);

        let verdict = skill_parity_verdict(read_skill_tree(&source), read_skill_tree(&bundle));
        match &verdict {
            SkillParityVerdict::InSync { compared, notes } => {
                assert_eq!(*compared, 4);
                assert_eq!(notes.unbundled, vec!["adopt-wip".to_string()]);
            }
            other => panic!("expected InSync, got {other:#?}"),
        }
        assert_eq!(verdict.doctor_state(), "OPERATIVE");
    }

    /// UNKNOWN, and this is the arm the whole design turns on: a MISSING tree
    /// must not read as a pass. Both sides, because a check that got one right
    /// and the other wrong would pass on exactly the box that has no config
    /// checkout.
    #[test]
    fn skill_parity_is_unknown_when_a_tree_is_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        let bundle = dir.path().join("bundle");
        write_skill_tree(&bundle, LIVE_BUNDLE);
        let absent = dir.path().join("no-such-tree");

        let missing_source =
            skill_parity_verdict(read_skill_tree(&absent), read_skill_tree(&bundle));
        match &missing_source {
            SkillParityVerdict::Unknown { reason } => {
                assert!(reason.contains("SOURCE"), "must name the side: {reason}");
                assert!(
                    reason.contains("no-such-tree"),
                    "must name the path: {reason}"
                );
            }
            other => panic!("a missing SOURCE tree must be Unknown, got {other:#?}"),
        }

        write_skill_tree(&source, LIVE_SOURCE);
        let missing_bundle =
            skill_parity_verdict(read_skill_tree(&source), read_skill_tree(&absent));
        match &missing_bundle {
            SkillParityVerdict::Unknown { reason } => {
                assert!(reason.contains("BUNDLE"), "must name the side: {reason}");
            }
            other => panic!("a missing BUNDLE tree must be Unknown, got {other:#?}"),
        }

        // The property behind both, stated as itself: Unknown is never InSync,
        // and it reaches the doctor as UNKNOWN rather than as health.
        for v in [&missing_source, &missing_bundle] {
            assert_eq!(v.tag(), "unknown");
            assert_eq!(v.doctor_state(), "UNKNOWN");
            assert!(!matches!(v, SkillParityVerdict::InSync { .. }));
        }
    }

    /// A bundled file with no source counterpart is a VIOLATION — the fleet is
    /// executing a runbook the source of truth does not track — while the
    /// reverse (a source file the bundle omits) is not.
    #[test]
    fn skill_parity_direction_of_authority_is_one_way() {
        let orphan = skill_parity_violations(
            &tree_of(&[("a/SKILL.md", "x")]),
            &tree_of(&[("a/SKILL.md", "x"), ("a/gone.sh", "y")]),
        );
        assert_eq!(orphan.len(), 1, "{orphan:#?}");
        assert_eq!(orphan[0].rel, "a/gone.sh");
        assert_eq!(orphan[0].kind, SkillParityViolationKind::NoSource);
        assert!(
            orphan[0].describe().contains("does not track"),
            "the message must say which side is authoritative: {orphan:#?}"
        );

        let extra_source = skill_parity_violations(
            &tree_of(&[("a/SKILL.md", "x"), ("a/extra.sh", "y")]),
            &tree_of(&[("a/SKILL.md", "x")]),
        );
        assert!(
            extra_source.is_empty(),
            "a source file the bundle omits is not a violation: {extra_source:#?}"
        );
    }

    /// `NoSource` at the VERDICT level, not just in the pure comparator — the
    /// arm the `Drifted` report's three-way remedy note depends on.
    #[test]
    fn skill_parity_verdict_carries_a_no_source_violation() {
        let verdict = skill_parity_verdict(
            Ok(skill_tree_of(&[("a/SKILL.md", "x")])),
            Ok(skill_tree_of(&[("a/SKILL.md", "x"), ("a/gone.sh", "y")])),
        );
        match &verdict {
            SkillParityVerdict::Drifted { violations, .. } => {
                assert_eq!(violations.len(), 1);
                assert_eq!(violations[0].kind, SkillParityViolationKind::NoSource);
            }
            other => panic!("expected Drifted, got {other:#?}"),
        }
    }

    /// The two note sets are DISJOINT and neither gates. `unbundled` is a whole
    /// skill the bundle does not carry; `unreachable` is a sidecar inside a
    /// skill it does carry — the one that makes a shipped runbook unable to run
    /// itself. An earlier cut reported only the first and lost the second
    /// entirely.
    #[test]
    fn skill_parity_notes_cover_both_kinds_of_unbundled_file() {
        let source = tree_of(&[
            ("kept/SKILL.md", "x"),
            ("kept/helper.sh", "cannot be reached from the bundle"),
            ("absent/SKILL.md", "a whole skill the bundle does not carry"),
        ]);
        let bundled = tree_of(&[("kept/SKILL.md", "x")]);

        assert_eq!(
            unbundled_source_skills(&source, &bundled),
            vec!["absent".to_string()]
        );
        assert_eq!(
            unreachable_bundled_siblings(&source, &bundled),
            vec!["kept/helper.sh".to_string()],
            "a sidecar of a BUNDLED skill; the whole unbundled skill must not \
             appear here"
        );

        let verdict = skill_parity_verdict(
            Ok(SkillTree {
                files: source,
                unwalked: Vec::new(),
            }),
            Ok(SkillTree {
                files: bundled,
                unwalked: Vec::new(),
            }),
        );
        match &verdict {
            SkillParityVerdict::InSync { notes, .. } => {
                assert_eq!(notes.unbundled, vec!["absent".to_string()]);
                assert_eq!(notes.unreachable, vec!["kept/helper.sh".to_string()]);
                let text = notes.describe();
                assert!(text.contains("NOT counted as violations"), "{text}");
                assert!(text.contains("cannot reach them"), "{text}");
            }
            other => panic!("neither note is a violation, so this is InSync: {other:#?}"),
        }
    }

    /// CRLF/LF is the one equivalence bought, and nothing else is. A trailing
    /// newline dropped, or a lone CR, still reports as the drift it is —
    /// otherwise this comparator would disagree with the ccfg-side lint over
    /// the same two trees.
    #[test]
    fn skill_parity_normalises_crlf_and_nothing_else() {
        assert!(skill_parity_violations(
            &tree_of(&[("a/SKILL.md", "one\r\ntwo\r\n")]),
            &tree_of(&[("a/SKILL.md", "one\ntwo\n")]),
        )
        .is_empty());

        // The overlap case the two implementations could plausibly disagree on:
        // both must fold `\r\r\n` to `\r\n`, leaving the lone CR in place.
        assert_eq!(normalize_skill_eol(b"a\r\r\nb"), b"a\r\nb".to_vec());

        assert_eq!(
            skill_parity_violations(
                &tree_of(&[("a/SKILL.md", "one\ntwo\n")]),
                &tree_of(&[("a/SKILL.md", "one\ntwo")]),
            )
            .len(),
            1,
            "a dropped trailing newline is drift"
        );
        assert_eq!(
            skill_parity_violations(
                &tree_of(&[("a/SKILL.md", "one\ntwo\n")]),
                &tree_of(&[("a/SKILL.md", "one\rtwo\r")]),
            )
            .len(),
            1,
            "a lone CR is drift"
        );
    }

    /// An EMPTY tree is UNKNOWN, not a clean pass, on either side. A populated
    /// bundle against an empty source would otherwise render as "every bundled
    /// file is orphaned" — violations naming the wrong cause — and an empty
    /// bundle against a populated source would render as a perfect pass over
    /// nothing at all.
    #[test]
    fn skill_parity_is_unknown_over_an_empty_tree() {
        let populated = || Ok(skill_tree_of(&[("a/SKILL.md", "x")]));
        let empty = || Ok(SkillTree::default());

        assert_eq!(
            skill_parity_verdict(populated(), empty()).tag(),
            "unknown",
            "an empty BUNDLE holds no evidence to gate on"
        );
        assert_eq!(
            skill_parity_verdict(empty(), populated()).tag(),
            "unknown",
            "an empty SOURCE holds nothing to compare against"
        );
        assert_eq!(skill_parity_verdict(empty(), empty()).tag(), "unknown");
    }

    /// A PARTIALLY walked tree is UNKNOWN even though every file it did open
    /// matches. This is the subtle one: the maps agree, so the comparison
    /// itself is clean, and reporting that as a pass would be a green over a
    /// tree the walk had just said it did not finish reading.
    #[test]
    fn skill_parity_is_unknown_when_the_walk_was_incomplete() {
        let complete = skill_tree_of(&[("a/SKILL.md", "x")]);
        let partial = SkillTree {
            files: tree_of(&[("a/SKILL.md", "x")]),
            unwalked: vec!["b".to_string()],
        };
        assert_eq!(
            skill_parity_verdict(Ok(complete.clone()), Ok(complete.clone())).tag(),
            "in_sync",
            "the control: identical, fully-walked trees pass"
        );
        for (source, bundle, side) in [
            (partial.clone(), complete.clone(), "SOURCE"),
            (complete, partial, "BUNDLE"),
        ] {
            match skill_parity_verdict(Ok(source), Ok(bundle)) {
                SkillParityVerdict::Unknown { reason } => {
                    assert!(
                        reason.contains("NOT COMPARED") && reason.contains(side),
                        "the reason must name the unwalked side ({side}): {reason}"
                    );
                }
                other => panic!("a partial walk must be Unknown, got {other:#?}"),
            }
        }
    }

    /// A symlinked skill directory is recorded as unwalked rather than followed
    /// — which, via the test above, makes the whole pass UNKNOWN. Unix-only:
    /// creating a symlink on Windows needs a privilege CI does not grant.
    #[cfg(unix)]
    #[test]
    fn skill_parity_records_a_symlinked_skill_as_unwalked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("elsewhere");
        write_skill_tree(&real, &[("SKILL.md", "outside the tree\n")]);
        let root = dir.path().join("skills");
        write_skill_tree(&root, &[("kept/SKILL.md", "inside\n")]);
        std::os::unix::fs::symlink(&real, root.join("linked")).expect("symlink");

        let tree = read_skill_tree(&root).expect("the root itself is readable");
        assert_eq!(
            tree.unwalked,
            vec!["linked".to_string()],
            "the link must be recorded, not followed"
        );
        assert!(
            !tree.files.contains_key("linked/SKILL.md"),
            "following the link would compare a file from outside the tree"
        );
    }

    /// A symlinked tree ROOT is refused by NAME. Without the explicit check it
    /// is still caught — walkdir does not descend it, so the tree reads empty
    /// and the empty-tree arm fires — but under the wrong cause: "resolved but
    /// holds no file", said about a directory that is full.
    #[cfg(unix)]
    #[test]
    fn skill_parity_refuses_a_symlinked_tree_root_by_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        write_skill_tree(&real, &[("a/SKILL.md", "x\n")]);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let err = read_skill_tree(&link).expect_err("a symlinked root is refused");
        assert!(err.contains("is a symlink"), "{err}");
        assert!(
            !err.contains("holds no file"),
            "must not name the empty-tree cause about a full directory: {err}"
        );
        assert_eq!(
            skill_parity_verdict(
                read_skill_tree(&link),
                Ok(skill_tree_of(&[("a/SKILL.md", "x\n")]))
            )
            .tag(),
            "unknown"
        );
    }

    /// A path that is not valid UTF-8 is an ERROR, not a silently skipped file.
    /// Lossy conversion could make two different paths compare equal, which is
    /// a wrong answer rather than a missing one.
    #[cfg(unix)]
    #[test]
    fn skill_parity_refuses_a_non_utf8_path() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("skills");
        write_skill_tree(&root, &[("a/SKILL.md", "x\n")]);
        let bad = root
            .join("a")
            .join(std::ffi::OsStr::from_bytes(b"bad\xff.md"));
        std::fs::write(&bad, "y").expect("write a non-UTF-8 filename");

        let err = read_skill_tree(&root).expect_err("a non-UTF-8 path is refused");
        assert!(err.contains("not valid UTF-8"), "{err}");
        assert_eq!(
            skill_parity_verdict(
                Ok(skill_tree_of(&[("a/SKILL.md", "x\n")])),
                read_skill_tree(&root)
            )
            .tag(),
            "unknown",
            "and it reaches the verdict as UNKNOWN, never as a pass"
        );
    }

    /// A backslash is a legal filename byte on Unix, so a rel built by
    /// rewriting separators in a STRING would fold `a\b.md` onto `a/b.md` and
    /// one of the two would vanish from the compared set with no error at all.
    /// Building the rel from path components keeps them distinct.
    #[cfg(unix)]
    #[test]
    fn skill_parity_keeps_a_backslash_filename_distinct() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("skills");
        write_skill_tree(&root, &[("a/b.md", "the real one\n")]);
        std::fs::write(root.join("a").join(r"b\c.md"), "a different file\n")
            .expect("write a name containing a backslash");

        let tree = read_skill_tree(&root).expect("readable");
        assert_eq!(
            tree.files.len(),
            2,
            "both files must survive the read: {:?}",
            tree.files.keys().collect::<Vec<_>>()
        );
        assert!(tree.files.contains_key("a/b.md"));
        assert!(
            tree.files.contains_key(r"a/b\c.md"),
            "the backslash is part of the NAME, not a separator: {:?}",
            tree.files.keys().collect::<Vec<_>>()
        );
    }

    /// An unreadable subdirectory is an ERROR, not a shorter clean comparison.
    /// Skipped when the test runs as root, where mode bits do not deny.
    #[cfg(unix)]
    #[test]
    fn skill_parity_refuses_an_unreadable_subdirectory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("skills");
        write_skill_tree(
            &root,
            &[("open/SKILL.md", "x\n"), ("closed/SKILL.md", "y\n")],
        );
        let closed = root.join("closed");
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");

        // Probe the deny FIRST. Under root — the shape of a good many CI
        // containers — 0o000 denies nothing, and an assertion made there would
        // be a green that measured nothing: it passes with the walk's error
        // propagation deleted. Skip explicitly instead, so the "passed" count
        // never includes a case this machine could not construct.
        let denied = std::fs::read_dir(&closed).is_err();
        if !denied {
            let _ = std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755));
            eprintln!(
                "skill_parity_refuses_an_unreadable_subdirectory: SKIPPED — 0o000 \
                 does not deny on this machine (running as root?), so the state \
                 under test cannot be created here"
            );
            return;
        }

        let result = read_skill_tree(&root);
        // Restore before asserting so the tempdir can always be cleaned up.
        let _ = std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755));
        let e =
            result.expect_err("an unreadable subdirectory must not read as a shorter clean tree");
        assert!(
            e.contains("walking") || e.contains("reading"),
            "the error must name the read that failed: {e}"
        );
        assert_eq!(
            skill_parity_verdict(Ok(skill_tree_of(&[("open/SKILL.md", "x\n")])), Err(e)).tag(),
            "unknown",
            "and it reaches the verdict as UNKNOWN, never as a shorter pass"
        );
    }

    /// The `Drifted` report must carry a runnable copy command per drifted
    /// file, pointing config -> runner, between the two trees this pass
    /// ACTUALLY compared. A red that does not say what to do is how the
    /// previous thirteen re-syncs were dispatched by hand.
    #[test]
    fn skill_parity_remedy_copies_between_the_trees_that_were_compared() {
        let source_root = std::path::Path::new("/ws/qontinui-claude-config/.claude/skills");
        let bundle_root = std::path::Path::new("/ws/qontinui-runner/src-tauri/src/fleet_skills");
        let drifted = skill_parity_violations(
            &tree_of(&[("coord-revive/SKILL.md", "new")]),
            &tree_of(&[("coord-revive/SKILL.md", "old")]),
        );
        assert_eq!(drifted.len(), 1);
        let remedy = drifted[0]
            .remedy_for(source_root, bundle_root, CopyCommandStyle::Posix)
            .expect("a drifted file can be copied forward");
        assert_eq!(
            remedy,
            format!(
                "cp -f '{}' '{}'",
                expected_path(
                    "/ws/qontinui-claude-config/.claude/skills",
                    "coord-revive/SKILL.md"
                ),
                expected_path(
                    "/ws/qontinui-runner/src-tauri/src/fleet_skills",
                    "coord-revive/SKILL.md"
                ),
            )
        );
        // Direction of authority, pinned as an ordering inside the one string a
        // human will paste: config is read, runner is written, never the reverse.
        assert!(
            remedy.find("qontinui-claude-config").expect("reads config")
                < remedy.find("qontinui-runner").expect("writes runner"),
            "the remedy must copy config -> runner: {remedy}"
        );

        let orphan = skill_parity_violations(
            &tree_of(&[("kept/SKILL.md", "x")]),
            &tree_of(&[("kept/SKILL.md", "x"), ("gone/SKILL.md", "y")]),
        );
        assert_eq!(orphan.len(), 1);
        assert_eq!(
            orphan[0].remedy_for(source_root, bundle_root, CopyCommandStyle::Posix),
            None,
            "there is no source file to copy forward"
        );
    }

    /// The Windows spelling, exercised from any host — the platform this
    /// backstop matters most on is the one a Linux test run can never construct,
    /// so a cfg-only remedy would ship untested to exactly the machines that
    /// need it. `cp -f` is not usable there at all: PowerShell aliases `cp` to
    /// `Copy-Item`, where `-f` is an ambiguous prefix of
    /// `-Force`/`-Filter`/`-FromSession` and errors rather than copying.
    #[test]
    fn skill_parity_remedy_is_runnable_in_powershell() {
        let v = SkillParityViolation {
            rel: "coord-revive/SKILL.md".to_string(),
            kind: SkillParityViolationKind::Drifted,
        };
        let remedy = v
            .remedy_for(
                std::path::Path::new("/ws/src"),
                std::path::Path::new("/ws/dst"),
                CopyCommandStyle::PowerShell,
            )
            .expect("drifted files carry a remedy");
        assert!(
            remedy.starts_with("Copy-Item -Force -LiteralPath "),
            "{remedy}"
        );
        assert!(!remedy.contains("cp -f"), "{remedy}");
        assert!(remedy.contains("-Destination "), "{remedy}");
        // The separator is the HOST's on both sides, because the path is built
        // by pushing components rather than by concatenating over `/`. That is
        // the property under test: a concatenated
        // `D:\...\skills/coord-revive/SKILL.md` mixes the two, which is what
        // PowerShell and Git Bash each mis-read.
        assert_eq!(
            remedy,
            format!(
                "Copy-Item -Force -LiteralPath '{}' -Destination '{}'",
                expected_path("/ws/src", "coord-revive/SKILL.md"),
                expected_path("/ws/dst", "coord-revive/SKILL.md"),
            )
        );
    }

    /// A path containing a space must be quoted, or the printed command runs
    /// and copies to the WRONG file — a runnable command that does the wrong
    /// thing, which is the one outcome worse than printing no command at all.
    /// An embedded quote is covered too, because that is the only branch of
    /// either quoter with any logic in it.
    #[test]
    fn skill_parity_remedy_quotes_paths_with_spaces_and_quotes() {
        let v = SkillParityViolation {
            rel: "a skill/SKILL.md".to_string(),
            kind: SkillParityViolationKind::Drifted,
        };
        let remedy = v
            .remedy_for(
                std::path::Path::new("/ws/src"),
                std::path::Path::new("/ws/dst"),
                CopyCommandStyle::Posix,
            )
            .expect("drifted files carry a remedy");
        assert_eq!(
            remedy,
            format!(
                "cp -f '{}' '{}'",
                expected_path("/ws/src", "a skill/SKILL.md"),
                expected_path("/ws/dst", "a skill/SKILL.md"),
            )
        );

        // The escaping itself, in both dialects. Without these the two
        // `replace` calls could be deleted and every other test would pass.
        assert_eq!(sh_quote("a'b"), r"'a'\''b'");
        assert_eq!(ps_quote("a'b"), "'a''b'");
        assert_eq!(sh_quote("plain"), "'plain'");
        assert_eq!(ps_quote("plain"), "'plain'");
    }

    /// The `Drifted` body's remedy note is THREE-way. The all-`NoSource` case
    /// is the one an earlier two-way form got wrong: it took the "…and the rest
    /// are copy-forwards:" branch and then listed nothing, naming a category
    /// with no members.
    ///
    /// Driven with an EXPLICIT shell, and asserted for both, so it says the same
    /// thing whichever host runs it. Reading the native style here is what made
    /// the earlier cut assert `cp -f` on a Windows runner that had correctly
    /// emitted `Copy-Item`.
    #[test]
    fn skill_parity_drift_report_never_names_an_empty_remedy_category() {
        let src = std::path::Path::new("/ws/src");
        let dst = std::path::Path::new("/ws/dst");
        let notes = SkillParityNotes::default();
        let drifted = SkillParityViolation {
            rel: "a/SKILL.md".to_string(),
            kind: SkillParityViolationKind::Drifted,
        };
        let orphan = SkillParityViolation {
            rel: "b/SKILL.md".to_string(),
            kind: SkillParityViolationKind::NoSource,
        };

        for style in [CopyCommandStyle::Posix, CopyCommandStyle::PowerShell] {
            let copies_a = copy_command(
                style,
                std::path::Path::new(&expected_path("/ws/src", "a/SKILL.md")),
                std::path::Path::new(&expected_path("/ws/dst", "a/SKILL.md")),
            );
            let copies_b = copy_command(
                style,
                std::path::Path::new(&expected_path("/ws/src", "b/SKILL.md")),
                std::path::Path::new(&expected_path("/ws/dst", "b/SKILL.md")),
            );

            let all_orphan =
                drift_report(std::slice::from_ref(&orphan), 1, &notes, src, dst, style);
            assert!(
                all_orphan.contains("None of these has a source file to copy"),
                "{all_orphan}"
            );
            assert!(
                !all_orphan.contains(&copies_b),
                "there is nothing to copy, so no command may be printed: {all_orphan}"
            );

            let all_drifted =
                drift_report(std::slice::from_ref(&drifted), 1, &notes, src, dst, style);
            assert!(
                all_drifted.contains("Fix by copying each path forward"),
                "{all_drifted}"
            );
            assert!(all_drifted.contains(&copies_a), "{all_drifted}");

            let mixed = drift_report(
                &[drifted.clone(), orphan.clone()],
                2,
                &notes,
                src,
                dst,
                style,
            );
            assert!(mixed.contains("1 of these has no source file"), "{mixed}");
            assert!(mixed.contains(&copies_a), "{mixed}");
            assert!(
                !mixed.contains(&copies_b),
                "the orphan must not get a command: {mixed}"
            );

            // The direction of authority lives in this string and nowhere else
            // at runtime, so pin it here rather than trusting a reviewer's
            // memory — and pin it for BOTH shells.
            for body in [&all_drifted, &mixed] {
                assert!(
                    body.contains("the copy only ever goes source -> bundle"),
                    "{body}"
                );
            }
        }
    }

    /// The persisted record must be in the shape `capability-doctor.sh` reads —
    /// `mechanism`, `state`, `reason`, `written_at` — for all three verdicts.
    /// Without `state` that script renders this record as `?` no matter what
    /// the file says, which is a verdict present in the file and invisible in
    /// the report.
    #[test]
    fn skill_parity_record_is_in_the_capability_doctor_shape() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = std::path::Path::new("/ws/src");
        let dst = std::path::Path::new("/ws/dst");
        let cases = [
            (
                SkillParityVerdict::InSync {
                    compared: 4,
                    notes: SkillParityNotes::default(),
                },
                "in_sync",
                "OPERATIVE",
            ),
            (
                SkillParityVerdict::Drifted {
                    violations: vec![SkillParityViolation {
                        rel: "a/SKILL.md".to_string(),
                        kind: SkillParityViolationKind::Drifted,
                    }],
                    compared: 4,
                    notes: SkillParityNotes::default(),
                },
                "drifted",
                "DEGRADED",
            ),
            (
                SkillParityVerdict::Unknown {
                    reason: "the SOURCE tree could not be read".to_string(),
                },
                "unknown",
                "UNKNOWN",
            ),
        ];
        for (verdict, tag, state) in cases {
            let body = skill_parity_record_json(&verdict, src, dst);
            assert_eq!(body["mechanism"], "fleet-skill-bundle-parity");
            assert_eq!(body["state"], state, "doctor state for {tag}");
            assert_eq!(body["verdict"], tag);
            assert!(
                body["written_at"].as_str().is_some_and(|s| s.contains('T')),
                "the doctor ages this record by written_at: {body}"
            );
            assert!(
                body["reason"].as_str().is_some_and(|s| !s.is_empty()),
                "a state with a blank reason renders as a shrug: {body}"
            );

            let path = dir.path().join(format!("{tag}.json"));
            persist_skill_parity_to(&path, &body).expect("persist");
            let round_trip: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).expect("read back"))
                    .expect("valid JSON");
            assert_eq!(round_trip, body);
            // The temp name carries the PID, so a peer process writing the
            // same directory cannot rename our half-written bytes into place.
            let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
            assert!(
                tmp.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(&format!(".json.tmp.{}", std::process::id()))),
                "the temp name must be per-process: {tmp:?}"
            );
            assert!(
                !tmp.exists(),
                "the atomic write must leave no temp file behind"
            );
        }
    }

    #[test]
    fn a_standing_drift_is_logged_once() {
        let of = |rel: &str| {
            vec![SkillParityViolation {
                rel: rel.to_string(),
                kind: SkillParityViolationKind::Drifted,
            }]
        };
        let last = std::sync::Mutex::new(Vec::new());
        assert!(drift_is_news(&last, &of("a")));
        assert!(!drift_is_news(&last, &of("a")));
        assert!(drift_is_news(&last, &of("b")));
        // After a pass in step, the same drift is news again.
        drift_is_news(&last, &[]);
        assert!(drift_is_news(&last, &of("b")));
    }

    /// The throttle's FLOOR, tested on the pure parser rather than through the
    /// process environment. The env-reading wrapper cannot be tested here
    /// without mutating state other tests in this binary read, and an assertion
    /// on the default alone passes with `.max(60)` deleted — which is the only
    /// branch in this function with any logic in it.
    #[test]
    fn skill_parity_interval_is_floored() {
        assert_eq!(parse_skill_parity_interval(None), Duration::from_secs(900));
        assert_eq!(
            parse_skill_parity_interval(Some("0")),
            Duration::from_secs(60),
            "zero must not become a per-tick tree walk"
        );
        assert_eq!(
            parse_skill_parity_interval(Some("30")),
            Duration::from_secs(60)
        );
        assert_eq!(
            parse_skill_parity_interval(Some("not-a-number")),
            Duration::from_secs(900),
            "an unparseable value falls back to the default (and warns)"
        );
        assert_eq!(
            parse_skill_parity_interval(Some("1800")),
            Duration::from_secs(1800),
            "a value above the floor is honoured, so the floor is not a constant"
        );
    }

    /// The interval gate, all three states: the first pass in a process runs, a
    /// second in the same tick does not, and one a full interval later does
    /// again. The reopen half is the one that matters — a gate that closed and
    /// never reopened would silence the backstop for the life of the process
    /// while looking exactly like a healthy throttle.
    ///
    /// NOTE for whoever adds the next test: `skill_parity_due_at` keys on
    /// nothing but a process-global `Option<Instant>` (unlike `fetch_due`, which
    /// keys per repo path), so this test is the sole caller by construction. A
    /// second caller anywhere in this binary makes this red for an unrelated
    /// reason.
    #[test]
    fn skill_parity_gate_opens_throttles_then_reopens() {
        let interval = Duration::from_secs(900);
        let t0 = std::time::Instant::now();
        assert!(
            skill_parity_due_at(t0, interval),
            "the first pass in a process is due"
        );
        assert!(
            !skill_parity_due_at(t0, interval),
            "a second pass in the same tick must be throttled"
        );
        assert!(
            !skill_parity_due_at(t0 + interval - Duration::from_secs(1), interval),
            "one second short of the interval is still throttled"
        );
        assert!(
            skill_parity_due_at(t0 + interval, interval),
            "a full interval later the gate reopens"
        );
        assert!(
            !skill_parity_due_at(t0 + interval, interval),
            "and closes again immediately, from the NEW stamp"
        );
    }

    /// T1: the two states that reach no comparison at all — an unresolved
    /// workspace root and a panicking walk — are UNKNOWN, and reach the record
    /// as UNKNOWN. These are the paths a previous review round created, and
    /// they were the only new code with no test; that is exactly how the panic
    /// hole in the first version of the async body survived.
    #[test]
    fn skill_parity_unreached_states_are_unknown() {
        for reason in [
            "the workspace root did not resolve",
            "the parity pass panicked: task panicked",
        ] {
            let v = skill_parity_unreached_verdict(reason.to_string());
            assert_eq!(v.tag(), "unknown");
            assert_eq!(v.doctor_state(), "UNKNOWN");
            assert!(!matches!(v, SkillParityVerdict::InSync { .. }));
            assert_eq!(v.reason(), reason, "the cause must survive into the record");

            let body = skill_parity_record_json(
                &v,
                std::path::Path::new("<not resolved>"),
                std::path::Path::new("<not resolved>"),
            );
            assert_eq!(body["state"], "UNKNOWN");
            assert_eq!(body["verdict"], "unknown");
            assert_eq!(body["compared"], serde_json::Value::Null);
        }
    }

    /// T1, the other half: a pass whose body PANICS ends with an UNKNOWN
    /// record on disk, not with the previous — possibly green — one left
    /// reading fresh. Drives the same `spawn_blocking_tracked` + `JoinError`
    /// shape `spawn_skill_parity_pass_if_due` uses.
    #[tokio::test]
    async fn skill_parity_persists_unknown_when_the_pass_panics() {
        let dir = tempfile::tempdir().expect("tempdir");
        let record = dir.path().join("fleet-skill-bundle-parity.json");
        // Seed a GREEN record, so a failure to overwrite is visible rather than
        // indistinguishable from an empty directory.
        persist_skill_parity_to(
            &record,
            &skill_parity_record_json(
                &SkillParityVerdict::InSync {
                    compared: 14,
                    notes: SkillParityNotes::default(),
                },
                std::path::Path::new("/ws/src"),
                std::path::Path::new("/ws/dst"),
            ),
        )
        .expect("seed");

        let joined = spawn_blocking_tracked(|| panic!("the walk died")).await;
        let err = joined.expect_err("the closure panicked, so the join fails");
        let verdict = skill_parity_unreached_verdict(format!("the parity pass panicked: {err}"));
        persist_skill_parity_to(
            &record,
            &skill_parity_record_json(
                &verdict,
                std::path::Path::new("<not resolved>"),
                std::path::Path::new("<not resolved>"),
            ),
        )
        .expect("persist");

        let body: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).expect("read back")).expect("json");
        assert_eq!(
            body["state"], "UNKNOWN",
            "a panicking pass must not leave the previous green reading fresh"
        );
        assert!(
            body["reason"]
                .as_str()
                .is_some_and(|r| r.contains("panicked")),
            "the record must name the cause: {body}"
        );
    }

    /// T2: the record path's precedence. `$QONTINUI_CAPABILITY_STATE_DIR` is
    /// the variable `capability-doctor.sh` READS, so a writer that only ever
    /// wrote to `$HOME` would put the record where the doctor is not looking —
    /// the writer/reader divergence that script's own header records as having
    /// survived undetected once already.
    #[test]
    fn skill_parity_record_path_prefers_the_state_dir_the_doctor_reads() {
        // The `<home>/.qontinui` shape is the seam's contract, pinned in
        // `ambient`; this test injects it through the seam's pure twin.
        let qdir = qontinui_runner_lib::ambient::qontinui_dir_from(None, Some("/home/u".into()))
            .expect("a home yields a ~/.qontinui");
        let qdir = qdir.as_path();
        assert_eq!(
            skill_parity_record_path_from(Some("/state"), Some(qdir)),
            Some(std::path::PathBuf::from(
                "/state/fleet-skill-bundle-parity.json"
            ))
        );
        assert_eq!(
            skill_parity_record_path_from(None, Some(qdir)),
            Some(qdir.join("capability/fleet-skill-bundle-parity.json"))
        );
        // A blank or whitespace value is NOT a directory named "" — it falls
        // through to `~/.qontinui` rather than writing to the process cwd.
        for blank in ["", "   "] {
            assert_eq!(
                skill_parity_record_path_from(Some(blank), Some(qdir)),
                Some(qdir.join("capability/fleet-skill-bundle-parity.json")),
                "a blank state dir must fall through, not resolve to cwd"
            );
        }
        assert_eq!(
            skill_parity_record_path_from(None, None),
            None,
            "no state dir and no ~/.qontinui is None, which the caller warns about"
        );
    }

    // ── renderer-memory heartbeat seam (plan
    //    2026-06-09-runner-renderer-memory-watchdog-and-twin-slo, Phase 3.1) ──

    use crate::renderer_watchdog::{ProcessSample, WebViewProcessKind};

    fn renderer_handles(
        bytes: u64,
        reloads: u64,
        storming: bool,
        processes: Vec<ProcessSample>,
    ) -> RendererMemoryHandles {
        RendererMemoryHandles {
            latest_ws_bytes: Arc::new(std::sync::atomic::AtomicU64::new(bytes)),
            reload_total: Arc::new(std::sync::atomic::AtomicU64::new(reloads)),
            storming: Arc::new(std::sync::atomic::AtomicBool::new(storming)),
            processes: Arc::new(Mutex::new(processes)),
            sampled_at_unix_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            own_process_bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            unreadable_processes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// One heartbeat payload, serialized — because the wire is what both the
    /// coord columns and the privacy posture are actually about.
    fn renderer_payload(
        bytes: u64,
        reloads: u64,
        storming: bool,
        processes: Vec<ProcessSample>,
    ) -> serde_json::Value {
        let payload = HeartbeatPayload {
            hostname: "test-box".to_string(),
            renderer_memory_bytes: bytes,
            renderer_reload_total: reloads,
            renderer_reload_storming: storming,
            renderer_processes: processes,
            ..Default::default()
        };
        serde_json::to_value(&payload).expect("the heartbeat payload serializes")
    }

    #[test]
    fn the_heartbeat_payload_carries_the_three_renderer_columns() {
        // These three are the three columns qontinui-web #786 shipped on
        // `coord.devices`. Two shipped columns with no writer is a worse end
        // state than none, which is why the plan threads all three rather than
        // the single memory field its §3 prose originally named.
        let json = renderer_payload(788 * 1024 * 1024, 3, true, vec![]);
        assert_eq!(json["renderer_memory_bytes"], 788u64 * 1024 * 1024);
        assert_eq!(json["renderer_reload_total"], 3);
        assert_eq!(json["renderer_reload_storming"], true);
    }

    #[test]
    fn the_renderer_fields_are_sent_even_at_their_zero_baseline() {
        // coord upserts these with COALESCE, so an OMITTED field PRESERVES the
        // stored value. A storm flag that could only ever be set would leave a
        // device alarming forever after one bad hour, and an omitted zero would
        // freeze a stale byte count on a runner whose watchdog is off.
        let json = renderer_payload(0, 0, false, vec![]);
        let obj = json.as_object().expect("an object");
        assert!(obj.contains_key("renderer_memory_bytes"));
        assert!(obj.contains_key("renderer_reload_total"));
        assert!(obj.contains_key("renderer_reload_storming"));
        assert_eq!(json["renderer_memory_bytes"], 0);
        assert_eq!(json["renderer_reload_storming"], false);
        // The breakdown, by contrast, has no column and is omitted when empty.
        assert!(!obj.contains_key("renderer_processes"));
    }

    #[test]
    fn renderer_memory_reads_an_honest_zero_before_the_first_sample() {
        // Before `ApiState` publishes the handles — and equally before the
        // watchdog's first sample lands — the heartbeat reports a BASELINE, not
        // a measurement. It must not invent a value and must not panic.
        let s = renderer_memory_snapshot_from(None);
        assert_eq!(s.total_ws_bytes, 0);
        assert_eq!(s.reload_total, 0);
        assert!(!s.storming);
        assert!(s.processes.is_empty());
        assert_eq!(s.own_process_bytes, 0);
        assert_eq!(
            s.sampled_at_unix_ms, None,
            "never sampled is an ABSENCE, not an epoch — a 0 here would serialize \
             as a measurement taken in 1970"
        );
    }

    #[test]
    fn the_sample_stamp_is_what_separates_unknown_from_a_healthy_plateau() {
        // Three bare numbers with no age cannot distinguish a watchdog that died
        // an hour ago from a live one reading a flat, healthy renderer — and
        // coord COALESCEs these columns, so the last reported value persists on
        // the device row indefinitely.
        let handles = renderer_handles(1_560_551_424, 0, false, vec![]);
        assert_eq!(
            renderer_memory_snapshot_from(Some(&handles)).sampled_at_unix_ms,
            None,
            "handles published but nothing sampled yet is still UNKNOWN"
        );
        handles
            .sampled_at_unix_ms
            .store(1_758_000_000_000, std::sync::atomic::Ordering::Relaxed);
        handles
            .own_process_bytes
            .store(548_798_464, std::sync::atomic::Ordering::Relaxed);
        let s = renderer_memory_snapshot_from(Some(&handles));
        assert_eq!(s.sampled_at_unix_ms, Some(1_758_000_000_000));
        assert_eq!(s.own_process_bytes, 548_798_464);
        // And the two are DIFFERENT quantities: the runner's own working set is
        // not inside the WebView2 total.
        assert_eq!(s.total_ws_bytes, 1_560_551_424);
    }

    #[test]
    fn the_own_process_working_set_rides_beside_the_total_and_not_inside_it() {
        // Measured on the operator box 2026-09-25: own 523 MiB, WebView2 subtree
        // 1 488 MiB. The old detector summed them into 2 012 MiB and checked
        // THAT against a 1.5 GB ceiling, so a third of the budget went to memory
        // no reload can reclaim. Both numbers are reported; only the subtree is
        // the total.
        let payload = HeartbeatPayload {
            hostname: "test-box".to_string(),
            renderer_memory_bytes: 1_560_551_424,
            renderer_own_process_bytes: 548_798_464,
            renderer_sampled_at_unix_ms: Some(1_758_000_000_000),
            ..Default::default()
        };
        let json = serde_json::to_value(&payload).expect("serializes");
        assert_eq!(json["renderer_memory_bytes"], 1_560_551_424u64);
        assert_eq!(json["renderer_own_process_bytes"], 548_798_464u64);
        assert_eq!(json["renderer_sampled_at_unix_ms"], 1_758_000_000_000u64);
        // Both diagnostics are omitted at their never-sampled value rather than
        // sent as a zero that reads like a measurement.
        let bare = serde_json::to_value(HeartbeatPayload {
            hostname: "test-box".to_string(),
            ..Default::default()
        })
        .expect("serializes");
        let obj = bare.as_object().expect("an object");
        assert!(!obj.contains_key("renderer_own_process_bytes"));
        assert!(!obj.contains_key("renderer_sampled_at_unix_ms"));
        assert!(
            !obj.contains_key("renderer_unreadable_processes"),
            "a complete sample says nothing, so the field's PRESENCE is the signal"
        );
    }

    #[test]
    fn a_partial_sample_says_so_on_the_wire() {
        // A per-descendant read failure used to be silently `continue`d, so a
        // partial sample reported as a full one — and a refused `OpenProcess` on
        // the renderer UNDERSTATES memory, which is a missed detection rather
        // than a false alarm. Phase 4's twin alarms on `renderer_memory_bytes`,
        // so the partiality has to travel with it.
        let handles = renderer_handles(200 * 1024 * 1024, 0, false, vec![]);
        handles
            .unreadable_processes
            .store(2, std::sync::atomic::Ordering::Relaxed);
        let s = renderer_memory_snapshot_from(Some(&handles));
        assert_eq!(s.unreadable_processes, 2);

        let json = serde_json::to_value(HeartbeatPayload {
            hostname: "test-box".to_string(),
            renderer_memory_bytes: s.total_ws_bytes,
            renderer_unreadable_processes: s.unreadable_processes,
            ..Default::default()
        })
        .expect("serializes");
        assert_eq!(json["renderer_unreadable_processes"], 2);
    }

    #[test]
    fn renderer_memory_reads_through_the_published_handles() {
        // The point of sharing `Arc`s rather than values: the snapshot sees
        // what the watchdog stored AFTER publication, not a copy frozen at it.
        let handles = renderer_handles(1_000, 2, true, vec![]);
        let s = renderer_memory_snapshot_from(Some(&handles));
        assert_eq!(
            (s.total_ws_bytes, s.reload_total, s.storming),
            (1_000, 2, true)
        );
        assert!(s.processes.is_empty());

        handles
            .latest_ws_bytes
            .store(2_000, std::sync::atomic::Ordering::Relaxed);
        handles
            .storming
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let s = renderer_memory_snapshot_from(Some(&handles));
        assert_eq!((s.total_ws_bytes, s.storming), (2_000, false));
    }

    #[test]
    fn the_renderer_breakdown_round_trips_without_content() {
        // Plan §6 Q6: pids, a coarse kind, byte counts and a first-seen stamp
        // ride the wire — no path, no command line, no window title, no URL.
        // Pinned on the PAYLOAD and not only on `ProcessSample`, because the
        // wire is what the privacy posture is about.
        let sample = ProcessSample {
            pid: 19492,
            kind: WebViewProcessKind::Renderer,
            working_set_bytes: 382 * 1024 * 1024,
            first_seen_unix_ms: 1_758_000_000_000,
        };
        let handles = renderer_handles(788 * 1024 * 1024, 0, false, vec![sample.clone()]);
        let s = renderer_memory_snapshot_from(Some(&handles));
        assert_eq!(s.processes, vec![sample.clone()]);

        let json = renderer_payload(s.total_ws_bytes, 0, false, s.processes);
        let arr = json["renderer_processes"]
            .as_array()
            .expect("the breakdown is an array");
        assert_eq!(arr.len(), 1);
        let mut keys: Vec<&str> = arr[0]
            .as_object()
            .expect("each entry is an object")
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["firstSeenUnixMs", "kind", "pid", "workingSetBytes"]);
        assert_eq!(arr[0]["kind"], "renderer");
        assert_eq!(arr[0]["pid"], 19492);
        // The total stays SEPARATE from the breakdown: three scalar columns,
        // and the split as diagnostic JSON beside them.
        assert_eq!(json["renderer_memory_bytes"], 788u64 * 1024 * 1024);
    }
}

/// Plan `2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential`,
/// review finding 1: with `paired_user.json` gone AND the legacy slot dead,
/// the heartbeat must still resolve a binding set — from the per-tenant slots
/// — and present that slot's credential, so it keeps re-stamping
/// `coord_bound_tenants.json` and the heal's Guard 1 never locks out.
#[cfg(test)]
mod binding_set_resolution_tests {
    use super::*;

    fn t(n: u8) -> uuid::Uuid {
        uuid::Uuid::from_bytes([n; 16])
    }

    #[test]
    fn the_file_wins_and_presents_the_default_slot() {
        let set = choose_binding_set(
            || Some((t(1), vec![t(2)])),
            || panic!("the legacy slot is not read when the file answers"),
            || panic!("the per-tenant slots are not read when the file answers"),
        )
        .expect("file");
        assert_eq!(set.default_tenant, t(1));
        assert_eq!(set.tenant_ids, vec![t(1), t(2)]);
        assert_eq!(set.source, BindingSource::PairedUserFile);
        assert_eq!(set.bearer_scope(), crate::auth::TenantScope::Device);
    }

    #[test]
    fn a_usable_legacy_slot_answers_before_the_per_tenant_slots() {
        let set = choose_binding_set(
            || None,
            || Some((t(3), true)),
            || panic!("slots are not read when a usable legacy JWT answers"),
        )
        .expect("legacy");
        assert_eq!(set.tenant_ids, vec![t(3)]);
        assert_eq!(set.bearer_scope(), crate::auth::TenantScope::Device);
    }

    /// THE lockout shape: no file, legacy slot empty or dead, a usable
    /// per-tenant slot. The heartbeat is sent, under that slot's credential.
    #[test]
    fn no_file_and_a_dead_or_empty_legacy_slot_fall_back_to_the_per_tenant_slots() {
        for legacy in [None, Some((t(9), false))] {
            let set = choose_binding_set(|| None, || legacy, || Some((t(5), vec![t(4), t(5)])))
                .expect("the heartbeat must still resolve a binding set");
            assert_eq!(set.default_tenant, t(5));
            assert_eq!(set.tenant_ids, vec![t(4), t(5)]);
            assert_eq!(set.source, BindingSource::TenantSlotClaims);
            // Device would present the dead/empty legacy slot, i.e. nothing.
            assert_eq!(
                set.bearer_scope(),
                crate::auth::TenantScope::Owned(t(5)),
                "{legacy:?}"
            );
        }
    }

    /// Injected sources: `file` and `legacy` as given; the three heartbeat
    /// sources PANIC, so any resolver that reads them fails the test.
    fn sources_without_slots<'a>(
        file: &'a dyn Fn() -> Option<(uuid::Uuid, Vec<uuid::Uuid>)>,
        legacy: &'a dyn Fn() -> Option<(uuid::Uuid, bool)>,
    ) -> BindingSources<'a> {
        BindingSources {
            file,
            legacy,
            slots: &|| panic!("the per-tenant slots must not be read"),
            bound: &|| panic!("coord's bound set must not be read"),
            active: &|| panic!("machine.json's active tenant must not be read"),
        }
    }

    /// Review round 2, MEDIUM 2 + round 3: the per-tenant-slot fallback is
    /// the heartbeat's ALONE, pinned through `resolve_binding_set`'s own
    /// wiring (`resolve_binding_set_with`, which `resolve_binding_set` calls
    /// with the real sources) rather than through `choose_binding_set` with a
    /// hand-written `|| None` — so re-adding the slot fallback there fails
    /// this test. It is handed panicking slot / bound / active sources: with
    /// no file and an empty legacy slot it answers `None` without touching
    /// them, and a dead legacy slot still yields its claim (the historical
    /// behaviour).
    #[test]
    fn the_non_heartbeat_path_never_falls_back_to_the_per_tenant_slots() {
        assert!(resolve_binding_set_with(&sources_without_slots(&|| None, &|| None)).is_none());
        let dead =
            resolve_binding_set_with(&sources_without_slots(&|| None, &|| Some((t(7), false))))
                .expect("a dead legacy claim still names its tenant");
        assert_eq!(dead.default_tenant, t(7));
        assert_eq!(dead.source, BindingSource::LegacySlotClaim);
        // Given the SAME no-file / no-legacy shape and usable slots, the
        // heartbeat resolver does read them — the counter proves the source
        // is wired there and only there.
        let slot_reads = std::cell::Cell::new(0u32);
        let slots = || {
            slot_reads.set(slot_reads.get() + 1);
            Some(vec![t(4), t(5)])
        };
        let src = BindingSources {
            file: &|| None,
            legacy: &|| None,
            slots: &slots,
            bound: &|| qontinui_runner_lib::pair::CoordBoundTenantsRead::Unknown("never recorded"),
            active: &|| None,
        };
        assert!(resolve_binding_set_with(&src).is_none());
        assert_eq!(
            slot_reads.get(),
            0,
            "resolve_binding_set_with read the slots"
        );
        let hb = resolve_heartbeat_binding_set_with(&src)
            .expect("the heartbeat resolves from the slots");
        assert_eq!(slot_reads.get(), 1);
        assert_eq!(hb.default_tenant, t(5));
        assert_eq!(hb.source, BindingSource::TenantSlotClaims);
        assert_eq!(hb.bearer_scope(), crate::auth::TenantScope::Owned(t(5)));
    }

    /// Review round 3: `resolve_heartbeat_binding_set_with` feeds the bound
    /// set and the active tenant into the slot fallback — a Known set
    /// excludes an unbound slot tenant (even the greatest id, even the
    /// active one), the active tenant is preferred when it survives, and the
    /// file or a usable legacy claim still answers first without any
    /// heartbeat source being read.
    #[test]
    fn the_heartbeat_resolver_feeds_bound_and_active_into_the_slot_fallback() {
        use qontinui_runner_lib::pair::CoordBoundTenantsRead as B;
        let resolve = |bound: Vec<uuid::Uuid>, active: Option<uuid::Uuid>| {
            let bound_fn = move || B::Known(bound.clone());
            let active_fn = move || active;
            resolve_heartbeat_binding_set_with(&BindingSources {
                file: &|| None,
                legacy: &|| Some((t(9), false)),
                slots: &|| Some(vec![t(4), t(5), t(6)]),
                bound: &bound_fn,
                active: &active_fn,
            })
        };
        // Unbound 6 (the greatest id) is excluded; greatest bound wins.
        let set = resolve(vec![t(4), t(5)], None).expect("slot-backed");
        assert_eq!(set.default_tenant, t(5));
        assert_eq!(set.tenant_ids, vec![t(4), t(5)]);
        assert_eq!(set.source, BindingSource::TenantSlotClaims);
        // The active tenant is preferred over the greatest id…
        let set = resolve(vec![t(4), t(5)], Some(t(4))).expect("slot-backed");
        assert_eq!(set.default_tenant, t(4));
        assert_eq!(set.bearer_scope(), crate::auth::TenantScope::Owned(t(4)));
        // …but never when coord does not list it as bound.
        let set = resolve(vec![t(4), t(5)], Some(t(6))).expect("slot-backed");
        assert_eq!(set.default_tenant, t(5));
        // A Known set listing none of the slots: the dead legacy claim.
        let set = resolve(vec![t(1)], None).expect("legacy claim");
        assert_eq!(set.default_tenant, t(9));
        assert_eq!(set.source, BindingSource::LegacySlotClaim);
        // The file answers first; the heartbeat sources are never read.
        let set = resolve_heartbeat_binding_set_with(&sources_without_slots(
            &|| Some((t(1), vec![t(1)])),
            &|| panic!("the legacy slot is not read when the file answers"),
        ))
        .expect("file");
        assert_eq!(set.source, BindingSource::PairedUserFile);
        // So does a usable legacy claim.
        let set = resolve_heartbeat_binding_set_with(&sources_without_slots(&|| None, &|| {
            Some((t(3), true))
        }))
        .expect("legacy");
        assert_eq!(set.source, BindingSource::LegacySlotClaim);
    }

    /// The heartbeat's slot fallback drops tenants coord's KNOWN set does not
    /// list; an UNKNOWN set allows every candidate (the heartbeat is what
    /// re-stamps it — filtering there would rebuild the lockout); a Known set
    /// that lists none of them yields `None`.
    #[test]
    fn the_heartbeat_slot_fallback_is_filtered_by_a_known_bound_set() {
        use qontinui_runner_lib::pair::CoordBoundTenantsRead as B;
        assert_eq!(
            heartbeat_slot_fallback(vec![t(4), t(5), t(6)], &B::Known(vec![t(4)]), None),
            Some((t(4), vec![t(4)])),
            "unbound 5 and 6 (greater ids) must not be chosen"
        );
        assert_eq!(
            heartbeat_slot_fallback(vec![t(6), t(4)], &B::Unknown("stale"), None),
            Some((t(6), vec![t(4), t(6)]))
        );
        assert_eq!(
            heartbeat_slot_fallback(vec![t(5)], &B::Known(vec![t(4)]), None),
            None
        );
    }

    /// `machine.json`'s `active_tenant_id` is the default when it survives
    /// the filter; otherwise the greatest id — never an active tenant that
    /// holds no usable slot or that coord unbound.
    #[test]
    fn the_heartbeat_slot_fallback_prefers_the_active_tenant() {
        use qontinui_runner_lib::pair::CoordBoundTenantsRead as B;
        assert_eq!(
            heartbeat_slot_fallback(vec![t(4), t(5)], &B::Unknown("stale"), Some(t(4))),
            Some((t(4), vec![t(4), t(5)]))
        );
        // Active tenant holds no usable slot: greatest id.
        assert_eq!(
            heartbeat_slot_fallback(vec![t(4), t(5)], &B::Unknown("stale"), Some(t(9))),
            Some((t(5), vec![t(4), t(5)]))
        );
        // Active tenant is outside coord's known set: filtered, not chosen.
        assert_eq!(
            heartbeat_slot_fallback(vec![t(4), t(5)], &B::Known(vec![t(5)]), Some(t(4))),
            Some((t(5), vec![t(5)]))
        );
        // The bearer scope follows the chosen default.
        let set = choose_binding_set(
            || None,
            || Some((t(9), false)),
            || heartbeat_slot_fallback(vec![t(4), t(5)], &B::Unknown("stale"), Some(t(4))),
        )
        .expect("slot-backed");
        assert_eq!(set.default_tenant, t(4));
        assert_eq!(set.bearer_scope(), crate::auth::TenantScope::Owned(t(4)));
    }

    #[test]
    fn a_dead_legacy_claim_is_the_last_resort_and_nothing_is_none() {
        let set =
            choose_binding_set(|| None, || Some((t(7), false)), || None).expect("dead legacy");
        assert_eq!(set.tenant_ids, vec![t(7)]);
        assert_eq!(set.source, BindingSource::LegacySlotClaim);
        assert!(choose_binding_set(|| None, || None, || None).is_none());
    }

    /// End to end over a real store: the slot-backed scope resolves to the
    /// slot's own JWT, so the register is authenticated rather than anonymous.
    #[test]
    fn the_slot_backed_scope_presents_the_slots_jwt_while_device_presents_nothing() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::secure_storage::SecureStorage::with_path(dir.path().join("t.enc"))
            .expect("storage");
        let am = crate::auth::AuthManager::with_storage_no_keychain(storage);
        let tenant = uuid::Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
        let enc = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let payload = format!(
            r#"{{"sub":"device:d","tenant_id":"{tenant}","user_id":"22222222-2222-4222-8222-222222222222","exp":{}}}"#,
            chrono::Utc::now().timestamp() + 3600
        );
        let jwt = format!(
            "{}.{}.sig",
            enc(br#"{"alg":"none"}"#),
            enc(payload.as_bytes())
        );
        am.store_tenant_device_jwt(&tenant, &jwt).expect("slot");
        let set = choose_binding_set(|| None, || None, || Some((tenant, vec![tenant])))
            .expect("slot-backed set");
        assert_eq!(
            crate::auth::select_scoped_bearer(&am, set.bearer_scope(), None, 1).as_deref(),
            Some(jwt.as_str())
        );
        assert_eq!(
            crate::auth::select_scoped_bearer(&am, crate::auth::TenantScope::Device, None, 1),
            None,
            "the legacy slot is empty: Device would send the heartbeat anonymously"
        );
    }
}

#[cfg(test)]
mod checkout_root_tests {
    #[test]
    fn is_checkout_root_requires_the_directorys_own_dot_git() {
        let base = tempfile::tempdir().expect("tempdir");
        // Pins the predicate only (not the walk's ordering): an ancestor's .git
        // must NOT make a child directory a checkout root.
        std::fs::create_dir(base.path().join(".git")).unwrap();
        let folder = base.path().join("qontinui-worktrees");
        std::fs::create_dir(&folder).unwrap();
        assert!(
            !super::is_checkout_root(&folder),
            "a folder inside a repo is not a checkout root"
        );
        assert!(super::capture_tree(&folder).is_none());

        let primary = base.path().join("qontinui-primary");
        std::fs::create_dir_all(primary.join(".git")).unwrap();
        assert!(
            super::is_checkout_root(&primary),
            "a .git directory marks a primary"
        );

        let linked = base.path().join("qontinui-linked");
        std::fs::create_dir(&linked).unwrap();
        std::fs::write(linked.join(".git"), "gitdir: ../.git/worktrees/x").unwrap();
        assert!(
            super::is_checkout_root(&linked),
            "a .git file marks a linked worktree"
        );
    }
}

#[cfg(test)]
mod acp_agent_capability_tests {
    use super::*;
    use crate::settings::AcpAgentSettings;
    use std::collections::BTreeMap;

    fn agent(program: &str) -> AcpAgentSettings {
        AcpAgentSettings {
            program: program.to_string(),
            args: vec!["--acp".to_string()],
            env_account_var: None,
        }
    }

    #[test]
    fn a_token_is_advertised_only_for_a_program_that_resolves() {
        let agents = BTreeMap::from([
            ("gemini".to_string(), agent("gemini")),
            ("opencode".to_string(), agent("opencode-not-installed")),
        ]);
        let caps = acp_agent_capabilities(&agents, |p| p == "gemini");
        assert_eq!(caps, vec!["acp:gemini".to_string()]);
        // Anti-vacuity: with everything resolvable, both appear.
        let all = acp_agent_capabilities(&agents, |_| true);
        assert_eq!(
            all,
            vec!["acp:gemini".to_string(), "acp:opencode".to_string()]
        );
    }

    #[test]
    fn no_acp_agents_advertises_nothing() {
        assert!(acp_agent_capabilities(&BTreeMap::new(), |_| true).is_empty());
    }

    #[test]
    fn an_id_that_cannot_be_a_capability_token_is_never_advertised() {
        let agents = BTreeMap::from([
            ("has space".to_string(), agent("x")),
            ("has:colon".to_string(), agent("x")),
            ("a,b".to_string(), agent("x")),
            (String::new(), agent("x")),
            ("fine-1.0_x".to_string(), agent("x")),
        ]);
        assert_eq!(
            acp_agent_capabilities(&agents, |_| true),
            vec!["acp:fine-1.0_x".to_string()]
        );
    }

    #[test]
    fn the_prefix_spelling_is_frozen() {
        // Coord derives `required_capabilities` from the continuation's
        // `harness` using this exact prefix.
        assert_eq!(ACP_AGENT_CAPABILITY_PREFIX, "acp:");
    }
}

#[cfg(test)]
mod dead_credential_helper_repair_tests {
    //! Plan 2026-11-26-runner-credential-helper-written-to-the-shared-repo-config-clobbers-parallel-worktree-sessions
    //! D2: the tree publisher repairs dead qontinui helpers in a managed
    //! checkout's SHARED config. Every test enters through
    //! [`super::repair_dead_credential_helpers`], the function the publish
    //! cycle calls before its fetch.

    use std::path::{Path, PathBuf};

    fn git(dir: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git")
    }

    fn shared_values(repo: &Path, key: &str) -> Vec<String> {
        let out = git(repo, &["config", "--local", "--get-all", key]);
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn add_shared(repo: &Path, key: &str, value: &str) {
        assert!(git(repo, &["config", "--local", "--add", key, value])
            .status
            .success());
    }

    fn value(binary: &Path, token: &Path) -> String {
        format!(
            "{} --config {}",
            binary.to_string_lossy().replace('\\', "/"),
            token.to_string_lossy().replace('\\', "/")
        )
    }

    /// A primary checkout plus a dir holding a LIVE helper binary and token.
    fn fixture() -> (tempfile::TempDir, tempfile::TempDir, PathBuf, PathBuf) {
        let repo = tempfile::tempdir().unwrap();
        assert!(git(repo.path(), &["init", "-q"]).status.success());
        let files = tempfile::tempdir().unwrap();
        let binary = files.path().join("qontinui-git-credential");
        std::fs::write(&binary, "").unwrap();
        let token = files.path().join("qontinui-git-cred-live.json");
        std::fs::write(&token, "{}").unwrap();
        (repo, files, binary, token)
    }

    #[test]
    fn publish_cycle_repair_removes_dead_binary_and_dead_token_helpers_and_keeps_a_live_one() {
        let (repo, files, live_binary, live_token) = fixture();
        let gone = files.path().join("stopped-temp-runner");
        let dead_binary = value(
            &gone.join("qontinui-git-credential"),
            &files.path().join("qontinui-git-cred-dead-binary.json"),
        );
        std::fs::write(
            files.path().join("qontinui-git-cred-dead-binary.json"),
            "{}",
        )
        .unwrap();
        let dead_token = value(
            &live_binary,
            &files.path().join("qontinui-git-cred-dead-token.json"),
        );
        let dead_scoped = value(
            &gone.join("qontinui-git-credential"),
            &files.path().join("qontinui-git-cred-dead-scoped.json"),
        );
        let live = value(&live_binary, &live_token);
        add_shared(repo.path(), "credential.helper", &dead_binary);
        add_shared(repo.path(), "credential.helper", &dead_token);
        add_shared(repo.path(), "credential.helper", &live);
        add_shared(repo.path(), "credential.useHttpPath", "true");
        let scoped = "credential.https://coord.example.helper";
        add_shared(repo.path(), scoped, &dead_scoped);
        add_shared(
            repo.path(),
            "credential.https://coord.example.useHttpPath",
            "true",
        );

        let repaired = super::repair_dead_credential_helpers(repo.path());

        assert_eq!(
            repaired, 3,
            "dead binary, dead token and dead scoped helper"
        );
        assert_eq!(shared_values(repo.path(), "credential.helper"), vec![live]);
        assert_eq!(
            shared_values(repo.path(), "credential.useHttpPath"),
            vec!["true".to_string()],
            "the live helper still needs useHttpPath"
        );
        assert!(shared_values(repo.path(), scoped).is_empty());
        assert!(
            shared_values(repo.path(), "credential.https://coord.example.useHttpPath").is_empty(),
            "no qontinui helper is left under the scope, so its useHttpPath goes too"
        );
        // Steady state: nothing left to repair.
        assert_eq!(super::repair_dead_credential_helpers(repo.path()), 0);
    }

    #[test]
    fn publish_cycle_repair_clears_use_http_path_once_no_qontinui_helper_is_left() {
        let (repo, files, _live_binary, _live_token) = fixture();
        let dead = value(
            &files.path().join("gone").join("qontinui-git-credential"),
            &files.path().join("qontinui-git-cred-gone.json"),
        );
        add_shared(repo.path(), "credential.helper", "manager");
        add_shared(repo.path(), "credential.helper", &dead);
        add_shared(repo.path(), "credential.useHttpPath", "true");

        assert_eq!(super::repair_dead_credential_helpers(repo.path()), 1);

        assert_eq!(
            shared_values(repo.path(), "credential.helper"),
            vec!["manager".to_string()],
            "a helper that is not ours is never touched"
        );
        assert!(shared_values(repo.path(), "credential.useHttpPath").is_empty());
    }

    /// Only an ABSOLUTE binary path that does not exist is dead. A quoted live
    /// path, a bare (PATH-resolved) name and a `!` shell form cannot be judged
    /// as dead and are kept; a quoted absolute path that is gone is removed.
    #[test]
    fn publish_cycle_repair_keeps_helpers_it_cannot_judge_and_unquotes_paths() {
        let (repo, files, live_binary, live_token) = fixture();
        let token = |name: &str| {
            let p = files.path().join(name);
            std::fs::write(&p, "{}").unwrap();
            p.to_string_lossy().replace('\\', "/")
        };
        let quoted_live = format!(
            "\"{}\" --config {}",
            live_binary.to_string_lossy().replace('\\', "/"),
            live_token.to_string_lossy().replace('\\', "/")
        );
        let bare = format!(
            "qontinui-git-credential --config {}",
            token("qontinui-git-cred-bare.json")
        );
        let bang = "!/nonexistent-qontinui-bang/qontinui-git-credential --config \
                    /nonexistent-qontinui-bang/qontinui-git-cred-bang.json"
            .to_string();
        let quoted_dead = format!(
            "\"{}\" --config {}",
            files
                .path()
                .join("gone dir")
                .join("qontinui-git-credential")
                .to_string_lossy()
                .replace('\\', "/"),
            token("qontinui-git-cred-quoted-dead.json")
        );
        for v in [&quoted_live, &bare, &bang, &quoted_dead] {
            add_shared(repo.path(), "credential.helper", v);
        }

        assert_eq!(super::repair_dead_credential_helpers(repo.path()), 1);

        assert_eq!(
            shared_values(repo.path(), "credential.helper"),
            vec![quoted_live, bare, bang],
            "only the quoted absolute path that is gone may be removed"
        );
    }

    #[test]
    fn publish_cycle_repair_is_a_no_op_without_a_qontinui_helper_or_a_repo() {
        let (repo, _files, _b, _t) = fixture();
        add_shared(repo.path(), "credential.helper", "manager");
        let before = std::fs::read(repo.path().join(".git").join("config")).unwrap();

        assert_eq!(super::repair_dead_credential_helpers(repo.path()), 0);
        assert_eq!(
            std::fs::read(repo.path().join(".git").join("config")).unwrap(),
            before
        );

        let not_a_repo = tempfile::tempdir().unwrap();
        assert_eq!(super::repair_dead_credential_helpers(not_a_repo.path()), 0);
    }
}
